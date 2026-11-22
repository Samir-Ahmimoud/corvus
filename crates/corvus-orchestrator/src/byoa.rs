//! Adaptadores BYOA (*Bring Your Own Agent*) ejecutados sobre PTY + sandbox `bwrap`.

use std::collections::HashMap;
use std::os::unix::fs::PermissionsExt;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use corvus_core::{
    AgentBackend, AgentRunRequest, AgentRunResult, ByoaPreset, ByoaPresetInfo, ByoaRunResult,
    CorvusError, ResourceLimits, Result, SandboxExecRequest,
};
use corvus_git::WorktreeManager;
use corvus_sandbox::{EgressProxy, SecretVault, build_bwrap_argv, resolve_bwrap_binary_path};
use portable_pty::{CommandBuilder, PtySize};
use serde_json::json;
use tokio::sync::RwLock;

/// Tiempo máximo por defecto para ejecuciones de agentes BYOA (5 minutos).
const DEFAULT_BYOA_TIMEOUT_SECS: u64 = 300;
/// Límite máximo de captura de salida PTY (256 KiB).
const DEFAULT_MAX_OUTPUT_BYTES: usize = 256 * 1024;
/// Prefijos del sistema que `corvus-sandbox` ya monta en modo solo-lectura.
const BASE_RO_PATHS: &[&str] = &["/usr", "/bin", "/lib", "/lib64", "/etc/alternatives"];

/// Lista los presets BYOA estándar comprobando si sus binarios están disponibles en `PATH`.
#[must_use]
pub fn list_byoa_presets() -> Vec<ByoaPresetInfo> {
    let presets = [
        (
            "claude",
            "Claude Code",
            "claude",
            "Agente CLI oficial de Anthropic ejecutado en modo --print dentro de PTY + bwrap.",
        ),
        (
            "codex",
            "OpenAI Codex CLI",
            "codex",
            "Agente CLI Codex ejecutado en modo exec dentro de PTY + bwrap.",
        ),
        (
            "gemini",
            "Gemini CLI",
            "gemini",
            "Agente CLI de Google Gemini ejecutado con flag -p dentro de PTY + bwrap.",
        ),
        (
            "opencode",
            "OpenCode",
            "opencode",
            "Agente CLI OpenCode ejecutado en modo run dentro de PTY + bwrap.",
        ),
    ];

    presets
        .into_iter()
        .map(|(id, display_name, binary, description)| ByoaPresetInfo {
            id: id.to_string(),
            display_name: display_name.to_string(),
            binary: binary.to_string(),
            available_on_host: resolve_binary_in_path(binary).is_some(),
            description: description.to_string(),
        })
        .collect()
}

/// Backend de ejecución para agentes externos (BYOA) confinados en PTY + `bwrap`.
#[derive(Debug, Clone)]
pub struct ByoaAgentBackend {
    preset: ByoaPreset,
    vault: Option<Arc<RwLock<SecretVault>>>,
    timeout_secs: u64,
    mcp_socket_path: Option<PathBuf>,
    extra_ro_binds: Vec<PathBuf>,
}

impl ByoaAgentBackend {
    /// Crea un backend BYOA para el preset indicado con configuración por defecto.
    #[must_use]
    pub fn new(preset: ByoaPreset) -> Self {
        Self {
            preset,
            vault: None,
            timeout_secs: DEFAULT_BYOA_TIMEOUT_SECS,
            mcp_socket_path: None,
            extra_ro_binds: Vec::new(),
        }
    }

    /// Adjunta la bóveda *secretless* para inyectar únicamente placeholders en modo `Allowlist`.
    #[must_use]
    pub fn with_vault(mut self, vault: Arc<RwLock<SecretVault>>) -> Self {
        self.vault = Some(vault);
        self
    }

    /// Configura el tiempo límite de ejecución (en segundos) antes de matar el proceso PTY.
    #[must_use]
    pub fn with_timeout_secs(mut self, timeout_secs: u64) -> Self {
        self.timeout_secs = timeout_secs;
        self
    }

    /// Configura la ruta del socket MCP del daemon para exponer `.corvus-mcp.json` en `/workspace`.
    #[must_use]
    pub fn with_mcp_socket(mut self, socket_path: impl Into<PathBuf>) -> Self {
        self.mcp_socket_path = Some(socket_path.into());
        self
    }

    /// Añade rutas adicionales de solo lectura para montar en `bwrap` (sujetas a validación Zero-Trust).
    #[must_use]
    pub fn with_extra_ro_binds(mut self, binds: Vec<PathBuf>) -> Self {
        self.extra_ro_binds = binds;
        self
    }

    /// Devuelve el preset configurado en este backend.
    #[must_use]
    pub fn preset(&self) -> &ByoaPreset {
        &self.preset
    }

    /// Devuelve el tiempo límite configurado en segundos.
    #[must_use]
    pub fn timeout_secs(&self) -> u64 {
        self.timeout_secs
    }

    /// Ejecuta el agente BYOA dentro de una PTY real aislada con `bubblewrap` (`bwrap`).
    pub async fn run_byoa(&self, req: &AgentRunRequest) -> Result<ByoaRunResult> {
        let started = Instant::now();

        if !req.worktree_path.is_dir() {
            return Err(CorvusError::Sandbox(format!(
                "worktree_path no existe o no es un directorio: {}",
                req.worktree_path.display()
            )));
        }

        let bwrap_bin = resolve_bwrap_binary_path().ok_or_else(|| {
            CorvusError::Sandbox("bubblewrap (bwrap) no está disponible en el sistema".to_string())
        })?;

        let (raw_command, args) = map_preset_command(&self.preset, &req.prompt)?;
        let mut ro_binds = self.extra_ro_binds.clone();
        let exec_command = resolve_command_and_ro_binds(&raw_command, &mut ro_binds)?;

        let mut env = HashMap::new();
        env.insert("CORVUS_PROMPT".to_string(), req.prompt.clone());
        env.insert("TERM".to_string(), "xterm-256color".to_string());

        let mut mcp_guard = None;
        if let Some(socket_path) = &self.mcp_socket_path {
            mcp_guard = Some(McpConfigGuard::create_if_missing(&req.worktree_path).await?);
            env.insert(
                "CORVUS_MCP_CONFIG".to_string(),
                "/workspace/.corvus-mcp.json".to_string(),
            );
            let sock_str = socket_path.to_string_lossy();
            if !contains_sensitive_host_path(&sock_str) {
                env.insert("CORVUS_MCP_SOCKET".to_string(), sock_str.into_owned());
            }
        }

        let (proxy_handle, placeholders) = match &req.network {
            corvus_core::NetworkPolicy::DenyAll => (None, Vec::new()),
            corvus_core::NetworkPolicy::Allowlist(hosts) => {
                let vault = self
                    .vault
                    .as_ref()
                    .map(Arc::clone)
                    .unwrap_or_else(|| Arc::new(RwLock::new(SecretVault::new())));
                let handle = EgressProxy::start(hosts.clone(), Arc::clone(&vault)).await?;
                let pairs = vault.read().await.placeholders_for_hosts(hosts);
                (Some(handle), pairs)
            }
        };

        let proxy_url = proxy_handle.as_ref().map(|h| h.proxy_url());
        let sandbox_req = SandboxExecRequest {
            worktree_path: req.worktree_path.clone(),
            command: exec_command,
            args,
            env,
            network: req.network.clone(),
            limits: ResourceLimits {
                timeout_secs: self.timeout_secs,
                max_output_bytes: DEFAULT_MAX_OUTPUT_BYTES,
                ..ResourceLimits::default()
            },
        };

        let bwrap_argv =
            match build_bwrap_argv(&sandbox_req, proxy_url.as_deref(), &placeholders, &ro_binds) {
                Ok(argv) => argv,
                Err(err) => {
                    if let Some(handle) = proxy_handle {
                        handle.shutdown().await;
                    }
                    return Err(err);
                }
            };

        let pty_outcome =
            run_bwrap_in_pty(bwrap_bin.to_string(), bwrap_argv, self.timeout_secs).await;

        if let Some(handle) = proxy_handle {
            handle.shutdown().await;
        }
        if let Some(mut guard) = mcp_guard {
            guard.cleanup().await;
        }

        let (exit_code, output_bytes, timed_out) = pty_outcome?;
        let diff = WorktreeManager::diff_async(req.worktree_path.clone()).await?;
        let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);

        Ok(ByoaRunResult {
            preset: self.preset.to_string(),
            session_id: req.session_id,
            exit_code,
            output: String::from_utf8_lossy(&output_bytes).into_owned(),
            timed_out,
            duration_ms,
            diff,
        })
    }
}

#[async_trait]
impl AgentBackend for ByoaAgentBackend {
    async fn run(&self, req: AgentRunRequest) -> Result<AgentRunResult> {
        let res = self.run_byoa(&req).await?;
        if res.timed_out {
            return Ok(AgentRunResult {
                final_response: res.output,
                iterations: 1,
                total_tokens: 0,
                tripped_breaker: Some(format!(
                    "Timeout ejecutando agente BYOA '{}' tras {}s",
                    res.preset, self.timeout_secs
                )),
            });
        }
        if res.exit_code != 0 {
            return Err(CorvusError::Sandbox(format!(
                "Agente BYOA '{}' finalizó con código {}: {}",
                res.preset,
                res.exit_code,
                res.output.trim()
            )));
        }
        Ok(AgentRunResult {
            final_response: res.output,
            iterations: 1,
            total_tokens: 0,
            tripped_breaker: None,
        })
    }

    fn backend_name(&self) -> &'static str {
        "byoa-pty-bwrap"
    }
}

struct SpawnedPtyChild {
    child: Box<dyn portable_pty::Child + Send + Sync>,
    killer: Box<dyn portable_pty::ChildKiller + Send + Sync>,
    reader: Box<dyn std::io::Read + Send>,
}

async fn run_bwrap_in_pty(
    bwrap_bin: String,
    bwrap_argv: Vec<String>,
    timeout_secs: u64,
) -> Result<(i32, Vec<u8>, bool)> {
    let spawned = tokio::task::spawn_blocking(move || -> Result<SpawnedPtyChild> {
        let pty_system = portable_pty::native_pty_system();
        let pair = pty_system
            .openpty(PtySize {
                rows: 24,
                cols: 120,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|e| CorvusError::Sandbox(format!("Error abriendo PTY: {e}")))?;

        let mut cmd = CommandBuilder::new(&bwrap_bin);
        cmd.args(&bwrap_argv);

        let child = pair
            .slave
            .spawn_command(cmd)
            .map_err(|e| CorvusError::Sandbox(format!("Error iniciando bwrap en PTY: {e}")))?;

        // CRÍTICO en `portable-pty`: soltar `slave` inmediatamente tras `spawn_command`
        // para que el lector del extremo maestro reciba EOF al finalizar el proceso hijo.
        drop(pair.slave);

        let reader = pair
            .master
            .try_clone_reader()
            .map_err(|e| CorvusError::Sandbox(format!("Error clonando lector PTY: {e}")))?;
        let killer = child.clone_killer();
        drop(pair.master);

        Ok(SpawnedPtyChild {
            child,
            killer,
            reader,
        })
    })
    .await
    .map_err(|e| CorvusError::Sandbox(format!("Fallo lanzando tarea PTY: {e}")))??;

    let SpawnedPtyChild {
        mut child,
        mut killer,
        reader,
    } = spawned;

    let mut reader_task =
        tokio::task::spawn_blocking(move || read_pty_output(reader, DEFAULT_MAX_OUTPUT_BYTES));
    let mut wait_task = tokio::task::spawn_blocking(move || child.wait());

    let timeout_duration = Duration::from_secs(timeout_secs);
    let (exit_code, timed_out) = match tokio::time::timeout(timeout_duration, &mut wait_task).await
    {
        Ok(join_res) => {
            let status = join_res
                .map_err(|e| CorvusError::Sandbox(format!("Error esperando proceso PTY: {e}")))?
                .map_err(|e| {
                    CorvusError::Sandbox(format!("Error esperando salida de bwrap en PTY: {e}"))
                })?;
            let code = if status.signal().is_some() {
                -1
            } else {
                i32::try_from(status.exit_code()).unwrap_or(-1)
            };
            (code, false)
        }
        Err(_) => {
            let _ = tokio::task::spawn_blocking(move || killer.kill()).await;
            if tokio::time::timeout(Duration::from_secs(2), &mut wait_task)
                .await
                .is_err()
            {
                wait_task.abort();
            }
            (-1, true)
        }
    };

    let drain_timeout = if timed_out {
        Duration::from_millis(500)
    } else {
        Duration::from_secs(2)
    };
    let output_bytes = match tokio::time::timeout(drain_timeout, &mut reader_task).await {
        Ok(Ok(Ok(bytes))) => bytes,
        Ok(Ok(Err(_))) | Ok(Err(_)) | Err(_) => Vec::new(),
    };

    Ok((exit_code, output_bytes, timed_out))
}

fn read_pty_output(
    mut reader: Box<dyn std::io::Read + Send>,
    max_bytes: usize,
) -> std::io::Result<Vec<u8>> {
    let mut collected = Vec::new();
    let mut chunk = [0u8; 4096];
    let mut truncated = false;

    loop {
        match reader.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                if collected.len() < max_bytes {
                    let remaining = max_bytes - collected.len();
                    let take = n.min(remaining);
                    collected.extend_from_slice(&chunk[..take]);
                    if take < n {
                        truncated = true;
                    }
                } else {
                    truncated = true;
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }

    if truncated {
        let marker = b"\n... [salida PTY truncada]";
        if collected.len() + marker.len() <= max_bytes {
            collected.extend_from_slice(marker);
        }
    }

    Ok(collected)
}

fn map_preset_command(preset: &ByoaPreset, prompt: &str) -> Result<(String, Vec<String>)> {
    match preset {
        ByoaPreset::ClaudeCode => Ok((
            "claude".to_string(),
            vec!["--print".to_string(), prompt.to_string()],
        )),
        ByoaPreset::Codex => Ok((
            "codex".to_string(),
            vec!["exec".to_string(), prompt.to_string()],
        )),
        ByoaPreset::GeminiCli => Ok((
            "gemini".to_string(),
            vec!["-p".to_string(), prompt.to_string()],
        )),
        ByoaPreset::OpenCode => Ok((
            "opencode".to_string(),
            vec!["run".to_string(), prompt.to_string()],
        )),
        ByoaPreset::Custom { binary, extra_args } => {
            if binary.trim().is_empty() {
                return Err(CorvusError::Config(
                    "El binario personalizado BYOA no puede estar vacío".to_string(),
                ));
            }
            let args = if extra_args.is_empty() {
                vec![prompt.to_string()]
            } else {
                extra_args
                    .iter()
                    .map(|arg| arg.replace("{{prompt}}", prompt))
                    .collect()
            };
            Ok((binary.clone(), args))
        }
    }
}

fn resolve_command_and_ro_binds(raw_command: &str, ro_binds: &mut Vec<PathBuf>) -> Result<String> {
    if raw_command.starts_with("/workspace/") || raw_command.starts_with("./") {
        return Ok(raw_command.to_string());
    }

    let resolved = resolve_binary_in_path(raw_command).ok_or_else(|| {
        CorvusError::NotFound(format!(
            "Binario BYOA '{raw_command}' no encontrado en el host"
        ))
    })?;

    if let Some(parent) = resolved.parent() {
        maybe_push_ro_bind(parent, ro_binds);
    }
    if let Ok(canon) = std::fs::canonicalize(&resolved)
        && let Some(canon_parent) = canon.parent()
    {
        maybe_push_ro_bind(canon_parent, ro_binds);
    }

    Ok(resolved.to_string_lossy().into_owned())
}

fn maybe_push_ro_bind(dir: &Path, ro_binds: &mut Vec<PathBuf>) {
    if is_covered_by_base_ro(dir) || is_sensitive_ro_bind_candidate(dir) {
        return;
    }
    if !ro_binds.iter().any(|existing| existing == dir) {
        ro_binds.push(dir.to_path_buf());
    }
}

fn is_covered_by_base_ro(path: &Path) -> bool {
    BASE_RO_PATHS
        .iter()
        .any(|prefix| path.starts_with(Path::new(prefix)))
}

fn is_sensitive_ro_bind_candidate(path: &Path) -> bool {
    let Some(text) = path.to_str() else {
        return true;
    };
    if text.trim().is_empty()
        || matches!(text, "/" | "/home" | "/root" | "/etc")
        || contains_sensitive_host_path(text)
    {
        return true;
    }
    let parts: Vec<&str> = path
        .components()
        .filter_map(|c| match c {
            Component::Normal(s) => s.to_str(),
            _ => None,
        })
        .collect();
    if matches!(parts.as_slice(), ["home", _] | ["Users", _]) {
        return true;
    }
    parts
        .iter()
        .any(|part| matches!(*part, ".git" | ".ssh" | ".gnupg" | ".aws" | ".corvus"))
}

fn contains_sensitive_host_path(value: &str) -> bool {
    const SENSITIVE_PATTERNS: &[&str] = &[
        "/.git",
        "/.ssh",
        "/.gnupg",
        "/.aws",
        "/etc/shadow",
        "/.corvus",
        "/home/",
        "/root/",
    ];
    SENSITIVE_PATTERNS.iter().any(|pat| value.contains(pat))
}

fn resolve_binary_in_path(binary: &str) -> Option<PathBuf> {
    let trimmed = binary.trim();
    if trimmed.is_empty() {
        return None;
    }

    let candidate = Path::new(trimmed);
    if trimmed.contains('/') {
        return is_executable_file(candidate).then(|| candidate.to_path_buf());
    }

    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let full = dir.join(trimmed);
            if is_executable_file(&full) {
                return Some(full);
            }
        }
    }

    None
}

fn is_executable_file(path: &Path) -> bool {
    std::fs::metadata(path)
        .is_ok_and(|meta| meta.is_file() && (meta.permissions().mode() & 0o111 != 0))
}

/// Crea temporalmente `/workspace/.corvus-mcp.json` si no existía y lo elimina al terminar
/// para no ensuciar el diff del worktree.
struct McpConfigGuard {
    path: Option<PathBuf>,
}

impl McpConfigGuard {
    async fn create_if_missing(worktree_path: &Path) -> Result<Self> {
        let config_path = worktree_path.join(".corvus-mcp.json");
        if tokio::fs::try_exists(&config_path).await? {
            return Ok(Self { path: None });
        }

        let payload = json!({
            "mcpServers": {
                "corvus": {
                    "command": "corvus",
                    "args": ["mcp", "stdio"]
                }
            }
        });
        let encoded = serde_json::to_string_pretty(&payload).map_err(|e| {
            CorvusError::Config(format!("Error serializando .corvus-mcp.json: {e}"))
        })?;
        tokio::fs::write(&config_path, encoded).await?;

        Ok(Self {
            path: Some(config_path),
        })
    }

    async fn cleanup(&mut self) {
        if let Some(path) = self.path.take() {
            let _ = tokio::fs::remove_file(path).await;
        }
    }
}

impl Drop for McpConfigGuard {
    fn drop(&mut self) {
        if let Some(path) = self.path.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}
