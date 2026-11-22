//! Proveedor de sandbox nativo Linux basado en `bubblewrap` (`bwrap`).
//!
//! Aísla la ejecución de comandos del agente montando únicamente los
//! directorios mínimos del sistema en modo solo-lectura, un `/tmp` efímero y
//! el *worktree* asignado en `/workspace`. En modo [`NetworkPolicy::DenyAll`]
//! desacopla completamente la red (`--unshare-net`); en modo
//! [`NetworkPolicy::Allowlist`] levanta un [`EgressProxy`] temporal e inyecta
//! únicamente placeholders *secretless* en el entorno.

use std::collections::HashSet;
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use corvus_core::{
    CorvusError, NetworkPolicy, Result, SandboxExecOutput, SandboxExecRequest, SandboxProvider,
};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;
use tokio::sync::RwLock;

use crate::proxy::{EgressProxy, ProxyHandle};
use crate::vault::SecretVault;

const BASE_RO_PATHS: &[&str] = &["/usr", "/lib", "/lib64", "/bin", "/etc/alternatives"];
const TLS_CERTS_PATH: &str = "/etc/ssl/certs";
const DRAIN_GRACE_TIMEOUT: Duration = Duration::from_millis(500);

/// Proveedor de aislamiento en Linux mediante `bubblewrap` (`bwrap`).
#[derive(Debug, Clone, Default)]
pub struct LinuxBwrapSandbox {
    vault: Option<Arc<RwLock<SecretVault>>>,
}

impl LinuxBwrapSandbox {
    /// Crea un sandbox Linux sin bóveda de secretos adjunta.
    #[must_use]
    pub fn new() -> Self {
        Self { vault: None }
    }

    /// Crea un sandbox Linux conectado a una bóveda *secretless* compartida.
    #[must_use]
    pub fn with_vault(vault: Arc<RwLock<SecretVault>>) -> Self {
        Self { vault: Some(vault) }
    }
}

#[async_trait]
impl SandboxProvider for LinuxBwrapSandbox {
    async fn execute(&self, req: SandboxExecRequest) -> Result<SandboxExecOutput> {
        let start = Instant::now();

        if !req.worktree_path.is_dir() {
            return Err(CorvusError::Sandbox(format!(
                "worktree_path no existe o no es un directorio: {}",
                req.worktree_path.display()
            )));
        }
        if req.command.trim().is_empty() {
            return Err(CorvusError::Sandbox(
                "el comando a ejecutar en el sandbox no puede estar vacío".to_string(),
            ));
        }

        let bwrap_bin = resolve_bwrap_binary().ok_or_else(|| {
            CorvusError::Sandbox("bubblewrap (bwrap) no está disponible en el sistema".to_string())
        })?;

        let (proxy_handle, placeholders, is_allowlist) = match &req.network {
            NetworkPolicy::DenyAll => (None, Vec::new(), false),
            NetworkPolicy::Allowlist(hosts) => {
                let vault = self
                    .vault
                    .as_ref()
                    .map(Arc::clone)
                    .unwrap_or_else(|| Arc::new(RwLock::new(SecretVault::new())));
                let handle = EgressProxy::start(hosts.clone(), Arc::clone(&vault)).await?;
                let pairs = vault.read().await.placeholders_for_hosts(hosts);
                (Some(handle), pairs, true)
            }
        };

        let mut cmd = build_bwrap_command(
            bwrap_bin,
            &req,
            proxy_handle.as_ref(),
            &placeholders,
            is_allowlist,
        );

        let exec_result = run_sandboxed_child(&mut cmd, &req).await;

        // Garantiza el cierre del proxy temporal tanto en éxito como en error o timeout.
        if let Some(handle) = proxy_handle {
            handle.shutdown().await;
        }

        let mut output = exec_result?;
        output.duration_ms = u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);
        Ok(output)
    }

    fn name(&self) -> &'static str {
        "linux-bwrap"
    }

    fn is_available(&self) -> bool {
        resolve_bwrap_binary().is_some()
    }
}

fn resolve_bwrap_binary() -> Option<&'static str> {
    if check_bwrap_version("bwrap") {
        return Some("bwrap");
    }
    if Path::new("/usr/bin/bwrap").exists() && check_bwrap_version("/usr/bin/bwrap") {
        return Some("/usr/bin/bwrap");
    }
    None
}

fn check_bwrap_version(bin: &str) -> bool {
    std::process::Command::new(bin)
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

fn build_bwrap_command(
    bwrap_bin: &str,
    req: &SandboxExecRequest,
    proxy_handle: Option<&ProxyHandle>,
    placeholders: &[(String, String)],
    is_allowlist: bool,
) -> Command {
    let mut cmd = Command::new(bwrap_bin);
    cmd.kill_on_drop(true);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    for path in BASE_RO_PATHS {
        if Path::new(path).exists() {
            cmd.args(["--ro-bind", path, path]);
        }
    }

    if is_allowlist && Path::new(TLS_CERTS_PATH).exists() {
        cmd.args(["--ro-bind", TLS_CERTS_PATH, TLS_CERTS_PATH]);
    }

    cmd.args(["--proc", "/proc", "--dev", "/dev", "--tmpfs", "/tmp"]);

    // Solo montamos el directorio del worktree en `/workspace`, nunca el `.git` del repo padre.
    cmd.arg("--bind").arg(&req.worktree_path).arg("/workspace");
    cmd.args(["--chdir", "/workspace"]);

    cmd.args([
        "--unshare-pid",
        "--unshare-ipc",
        "--cap-drop",
        "ALL",
        "--new-session",
        "--die-with-parent",
        "--clearenv",
    ]);

    cmd.args(["--setenv", "PATH", "/usr/bin:/bin"]);
    cmd.args(["--setenv", "HOME", "/tmp"]);
    cmd.args(["--setenv", "WORKSPACE", "/workspace"]);

    let mut reserved_secret_names = HashSet::new();
    if let Some(handle) = proxy_handle {
        let proxy_url = handle.proxy_url();
        cmd.args(["--setenv", "HTTP_PROXY", proxy_url.as_str()]);
        cmd.args(["--setenv", "HTTPS_PROXY", proxy_url.as_str()]);
        cmd.args(["--setenv", "http_proxy", proxy_url.as_str()]);
        cmd.args(["--setenv", "https_proxy", proxy_url.as_str()]);

        for (name, placeholder) in placeholders {
            if is_valid_env_pair(name, placeholder) {
                cmd.args(["--setenv", name.as_str(), placeholder.as_str()]);
                reserved_secret_names.insert(name.clone());
            }
        }
    } else {
        cmd.arg("--unshare-net");
    }

    for (key, value) in filter_request_env(&req.env, &reserved_secret_names) {
        cmd.args(["--setenv", key, value]);
    }

    cmd.arg("--").arg(&req.command).args(&req.args);
    cmd
}

async fn run_sandboxed_child(
    cmd: &mut Command,
    req: &SandboxExecRequest,
) -> Result<SandboxExecOutput> {
    let mut child = cmd
        .spawn()
        .map_err(|e| CorvusError::Sandbox(format!("error al iniciar bwrap: {e}")))?;

    let stdout_pipe = child.stdout.take().ok_or_else(|| {
        CorvusError::Sandbox("no se pudo capturar stdout del sandbox".to_string())
    })?;
    let stderr_pipe = child.stderr.take().ok_or_else(|| {
        CorvusError::Sandbox("no se pudo capturar stderr del sandbox".to_string())
    })?;

    let remaining_budget = Arc::new(AtomicUsize::new(req.limits.max_output_bytes));
    let truncated_flag = Arc::new(AtomicBool::new(false));

    let stdout_task = tokio::spawn(read_bounded_stream(
        stdout_pipe,
        Arc::clone(&remaining_budget),
        Arc::clone(&truncated_flag),
    ));
    let stderr_task = tokio::spawn(read_bounded_stream(
        stderr_pipe,
        Arc::clone(&remaining_budget),
        Arc::clone(&truncated_flag),
    ));

    let timeout_duration = Duration::from_secs(req.limits.timeout_secs);
    let (exit_code, timed_out) = match tokio::time::timeout(timeout_duration, child.wait()).await {
        Ok(wait_res) => {
            let status = wait_res
                .map_err(|e| CorvusError::Sandbox(format!("error esperando a bwrap: {e}")))?;
            (status.code().unwrap_or(-1), false)
        }
        Err(_) => {
            let _ = child.kill().await;
            (-1, true)
        }
    };

    let stdout_bytes = collect_stream_task(stdout_task, timed_out).await;
    let stderr_bytes = collect_stream_task(stderr_task, timed_out).await;

    Ok(SandboxExecOutput {
        exit_code,
        stdout: String::from_utf8_lossy(&stdout_bytes).into_owned(),
        stderr: String::from_utf8_lossy(&stderr_bytes).into_owned(),
        timed_out,
        truncated: truncated_flag.load(Ordering::Acquire),
        duration_ms: 0,
    })
}

async fn collect_stream_task(
    mut handle: tokio::task::JoinHandle<std::io::Result<Vec<u8>>>,
    timed_out: bool,
) -> Vec<u8> {
    let wait_limit = if timed_out {
        DRAIN_GRACE_TIMEOUT
    } else {
        Duration::from_secs(5)
    };

    match tokio::time::timeout(wait_limit, &mut handle).await {
        Ok(Ok(Ok(bytes))) => bytes,
        Ok(Ok(Err(_))) | Ok(Err(_)) => Vec::new(),
        Err(_) => {
            handle.abort();
            Vec::new()
        }
    }
}

async fn read_bounded_stream<R: AsyncRead + Unpin>(
    mut reader: R,
    remaining_budget: Arc<AtomicUsize>,
    truncated: Arc<AtomicBool>,
) -> std::io::Result<Vec<u8>> {
    let mut collected = Vec::new();
    let mut chunk = [0u8; 4096];

    loop {
        let n = reader.read(&mut chunk).await?;
        if n == 0 {
            break;
        }

        let mut take = 0usize;
        let _ = remaining_budget.try_update(Ordering::AcqRel, Ordering::Acquire, |avail| {
            take = n.min(avail);
            Some(avail - take)
        });

        if take > 0 {
            collected.extend_from_slice(&chunk[..take]);
        }
        if take < n {
            truncated.store(true, Ordering::Release);
        }
    }

    Ok(collected)
}

fn filter_request_env<'a>(
    env: &'a std::collections::HashMap<String, String>,
    reserved_secret_names: &HashSet<String>,
) -> Vec<(&'a str, &'a str)> {
    let mut filtered: Vec<(&'a str, &'a str)> = env
        .iter()
        .filter(|(k, v)| {
            if !is_valid_env_pair(k, v) {
                return false;
            }
            if is_protected_env_key(k) || reserved_secret_names.contains(k.as_str()) {
                tracing::warn!(key = %k, "variable de entorno crítica filtrada del sandbox");
                return false;
            }
            if contains_sensitive_host_path(v) {
                tracing::warn!(key = %k, "variable de entorno con ruta sensible filtrada del sandbox");
                return false;
            }
            true
        })
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();

    filtered.sort_by(|a, b| a.0.cmp(b.0));
    filtered
}

fn is_valid_env_pair(key: &str, value: &str) -> bool {
    !key.is_empty() && !key.contains('=') && !key.contains('\0') && !value.contains('\0')
}

fn is_protected_env_key(key: &str) -> bool {
    matches!(
        key.to_ascii_uppercase().as_str(),
        "PATH"
            | "HOME"
            | "WORKSPACE"
            | "HTTP_PROXY"
            | "HTTPS_PROXY"
            | "ALL_PROXY"
            | "NO_PROXY"
            | "LD_PRELOAD"
            | "LD_LIBRARY_PATH"
            | "LD_AUDIT"
            | "LD_DEBUG"
            | "LD_PROFILE"
            | "BASH_ENV"
            | "ENV"
            | "IFS"
            | "CDPATH"
            | "SSH_AUTH_SOCK"
            | "SSH_AGENT_PID"
            | "GPG_AGENT_INFO"
            | "XDG_RUNTIME_DIR"
            | "DBUS_SESSION_BUS_ADDRESS"
            | "GIT_DIR"
            | "GIT_COMMON_DIR"
            | "GIT_INDEX_FILE"
    )
}

fn contains_sensitive_host_path(value: &str) -> bool {
    const SENSITIVE_PATTERNS: &[&str] = &[
        "/.ssh",
        "/.gnupg",
        "/.aws",
        "/etc/shadow",
        "/home/",
        "/root/",
    ];
    SENSITIVE_PATTERNS.iter().any(|pat| value.contains(pat))
}

#[cfg(test)]
mod tests {
    use super::*;
    use corvus_core::ResourceLimits;
    use std::collections::HashMap;
    use tempfile::tempdir;

    #[test]
    fn filter_request_env_blocks_critical_keys_and_sensitive_paths() {
        let mut env = HashMap::new();
        env.insert("PATH".to_string(), "/evil/bin".to_string());
        env.insert("http_proxy".to_string(), "http://evil:9999".to_string());
        env.insert("LD_PRELOAD".to_string(), "/tmp/evil.so".to_string());
        env.insert(
            "SSH_AUTH_SOCK".to_string(),
            "/tmp/ssh-agent.sock".to_string(),
        );
        env.insert(
            "KEY_FILE".to_string(),
            "/home/user/.ssh/id_ed25519".to_string(),
        );
        env.insert("API_KEY".to_string(), "attempted-override".to_string());
        env.insert("SAFE_FLAG".to_string(), "enabled".to_string());

        let reserved = HashSet::from(["API_KEY".to_string()]);
        let kept = filter_request_env(&env, &reserved);

        assert_eq!(kept, vec![("SAFE_FLAG", "enabled")]);
    }

    #[tokio::test]
    async fn sandbox_truncates_output_exceeding_max_output_bytes() {
        let sandbox = LinuxBwrapSandbox::new();
        if !sandbox.is_available() {
            return;
        }
        let worktree = tempdir().expect("crea worktree temporal");
        let req = SandboxExecRequest {
            worktree_path: worktree.path().to_path_buf(),
            command: "/bin/sh".to_string(),
            args: vec![
                "-c".to_string(),
                "python3 -c 'print(\"A\" * 5000)'".to_string(),
            ],
            env: HashMap::new(),
            network: NetworkPolicy::DenyAll,
            limits: ResourceLimits {
                timeout_secs: 10,
                max_output_bytes: 64,
                max_memory_mb: 256,
            },
        };

        let out = sandbox.execute(req).await.expect("debe ejecutar bwrap");
        assert_eq!(out.exit_code, 0);
        assert!(!out.timed_out);
        assert!(out.truncated);
        assert!(out.stdout.len() + out.stderr.len() <= 64);
    }
}
