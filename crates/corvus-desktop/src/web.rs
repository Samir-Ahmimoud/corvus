//! Servidor Studio Web / PWA en 100% Rust puro para `corvus-desktop`.
//!
//! Permite utilizar la interfaz Senior de Corvus tanto en local (`127.0.0.1:7878`,
//! abriendo automáticamente una ventana de aplicación) como de forma remota conectándose
//! desde un cliente **Windows / macOS / otro dispositivo** hacia un **servidor Linux**
//! donde se ejecuta `corvusd` (`--bind 0.0.0.0:7878 --token <CLAVE>`).

use std::collections::{HashMap, HashSet, VecDeque};
use std::net::SocketAddr;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail};
use corvus_core::{
    AgentEvent, AuthMode, ByoaPreset, CapabilityProfile, ChatHistorySummary, CliAccountStatus,
    CustomToolConfig, CustomToolKind, ExtensionsSnapshot, FanOutCandidateSpec, FanOutSpec,
    GraphStats, IpcPayload, IpcRequest, McpServerConfig, McpTransport, MemoryNodeSummary,
    NetworkPolicy, ProviderAccountInput, ProviderAccountSummary, ProviderKind, SessionId,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use crate::daemon::{DaemonBootStatus, ensure_corvusd_running, stop_corvusd};
use crate::ipc::send_ipc_request;
use crate::theme::{MonoFontPreset, UiFontPreset};
use crate::voice::{
    ActiveRecording, VoiceDiagnostics, VoiceSettings, WhisperBackend, probe_voice_environment,
    synthesize_with_piper, transcribe_wav,
};
use crate::web_security::{MAX_WEB_FILE_BYTES, TempFileGuard};
use crate::workspace::{
    DesktopSettings, EditorLanguage, FileTreeEntry, NewWorkspaceSpec, create_workspace,
    default_desktop_config_path, load_settings_from, pick_file_native, pick_folder_native,
    save_settings_to,
};

static WEB_TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);
static WEB_JOB_COUNTER: AtomicU64 = AtomicU64::new(0);

const STUDIO_HTML: &str = include_str!("studio_ui.html");

const PWA_MANIFEST: &str = r##"{
  "id": "/",
  "name": "Corvus ADE — Bohemian Zero-Trust Studio",
  "short_name": "Corvus ADE",
  "start_url": "/",
  "display": "standalone",
  "display_override": ["window-controls-overlay", "standalone"],
  "background_color": "#17120f",
  "theme_color": "#d97248",
  "icons": [
    {
      "src": "/icon.svg",
      "sizes": "any",
      "type": "image/svg+xml",
      "purpose": "any maskable"
    },
    {
      "src": "/icon-256.png",
      "sizes": "256x256",
      "type": "image/png",
      "purpose": "any"
    },
    {
      "src": "/icon-512.png",
      "sizes": "512x512",
      "type": "image/png",
      "purpose": "any maskable"
    }
  ]
}"##;

/// Logo vectorial oficial de Corvus ADE en formato SVG.
pub const STUDIO_ICON_SVG: &str = include_str!("../assets/corvus-logo.svg");
/// Icono rasterizado oficial Bohemian de 48×48 px.
pub const STUDIO_ICON_PNG_48: &[u8] = include_bytes!("../assets/corvus-logo-48.png");
/// Icono rasterizado oficial Bohemian de 128×128 px.
pub const STUDIO_ICON_PNG_128: &[u8] = include_bytes!("../assets/corvus-logo-128.png");
/// Icono rasterizado oficial Bohemian de 256×256 px.
pub const STUDIO_ICON_PNG_256: &[u8] = include_bytes!("../assets/corvus-logo-256.png");
/// Icono rasterizado oficial Bohemian de 512×512 px.
pub const STUDIO_ICON_PNG_512: &[u8] = include_bytes!("../assets/corvus-logo-512.png");

const SERVICE_WORKER_JS: &str = r#"// corvus-sw-v2: nunca interceptar ni envolver /api/* para evitar timeouts en prompts largos
self.addEventListener('install', () => {
  self.skipWaiting();
});

self.addEventListener('activate', (event) => {
  event.waitUntil(self.clients.claim());
});

self.addEventListener('fetch', () => {
  // Dejar pasar todas las peticiones por la red nativa del navegador
});
"#;

/// Estado de un trabajo asíncrono de chat lanzado desde el Workbench Web.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum JobStatus {
    Running,
    Done,
    Error,
}

/// Paso individual observado durante la ejecución del chat/multiagente.
#[derive(Debug, Clone, Serialize)]
pub struct JobTraceStep {
    pub kind: String,
    pub title: String,
    pub detail: String,
    pub status: String,
}

/// Estado instantáneo de un turno de agente ejecutándose en segundo plano.
#[derive(Debug, Clone, Serialize)]
pub struct PromptJobState {
    pub job_id: String,
    pub status: JobStatus,
    pub session_id: Option<SessionId>,
    #[serde(skip)]
    pub started_at: std::time::Instant,
    #[serde(skip)]
    pub started_at_utc: chrono::DateTime<chrono::Utc>,
    pub elapsed_ms: u64,
    pub agent_mode: String,
    pub active_phase: Option<String>,
    pub steps: Vec<JobTraceStep>,
    pub thinking: Vec<String>,
    pub response: Option<String>,
    pub iterations: Option<usize>,
    pub total_tokens: Option<usize>,
    pub tripped_breaker: Option<String>,
    pub error: Option<String>,
}

/// Adjunto enviado desde el Workbench Web al Chat (fragmento de código, archivo de texto o imagen).
#[derive(Debug, Deserialize)]
struct ChatAttachmentInput {
    kind: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    start_line: Option<usize>,
    #[serde(default)]
    end_line: Option<usize>,
    #[serde(default)]
    language: Option<String>,
    #[serde(default)]
    content: Option<String>,
    #[serde(default)]
    mime: Option<String>,
    #[serde(default)]
    base64: Option<String>,
}

/// Petición JSON recibida en `POST /api/chat/prompt`.
#[derive(Debug, Deserialize)]
struct ChatPromptRequest {
    session_id: Option<SessionId>,
    repo_path: Option<PathBuf>,
    model: Option<String>,
    profile: Option<CapabilityProfile>,
    #[serde(default)]
    prompt: String,
    #[serde(default)]
    attachments: Vec<ChatAttachmentInput>,
    #[serde(default)]
    enabled_tools: Option<Vec<String>>,
    #[serde(default)]
    agent_mode: Option<String>,
}

/// Configuración de lanzamiento del servidor Studio Web/Remoto y App Nativa.
#[derive(Debug, Clone)]
pub struct StudioServerConfig {
    pub bind_addr: SocketAddr,
    pub socket_path: PathBuf,
    pub default_model: String,
    pub auto_start_daemon: bool,
    pub auth_token: Option<String>,
    pub open_browser: bool,
    pub web_only: bool,
    pub initial_workspace: Option<PathBuf>,
}

struct PendingOAuthFlow {
    account_id: String,
    provider: ProviderKind,
    token_url: String,
    client_id: String,
    client_secret: Option<String>,
    redirect_uri: String,
    code_verifier: String,
    created_at: std::time::Instant,
}

struct StudioContext {
    socket_path: PathBuf,
    config_path: PathBuf,
    auto_start_daemon: bool,
    is_loopback: bool,
    bound_port: u16,
    auth_token: String,
    workspace_root: Mutex<PathBuf>,
    initial_file: Mutex<Option<PathBuf>>,
    settings: Mutex<DesktopSettings>,
    active_recording: Mutex<Option<ActiveRecording>>,
    jobs: Mutex<HashMap<String, PromptJobState>>,
    oauth_states: Mutex<HashMap<String, PendingOAuthFlow>>,
    terminals: Arc<crate::terminal::TerminalManager>,
    preview_docs: Mutex<VecDeque<(String, String)>>,
}

#[derive(Debug, Serialize)]
struct StudioSecuritySummary {
    token_active: bool,
    is_loopback: bool,
    workspace_confined: bool,
}

#[derive(Debug, Serialize)]
struct StudioGraphView {
    nodes: Vec<MemoryNodeSummary>,
    stats: Option<GraphStats>,
}

#[derive(Debug, Serialize)]
struct StudioStateSnapshot {
    boot_message: Option<String>,
    daemon_error: Option<String>,
    health: Option<corvus_core::HealthStatus>,
    sessions: Vec<corvus_core::SessionSummary>,
    chat_history: Vec<ChatHistorySummary>,
    workspace_root: String,
    workspace_is_git: bool,
    git_branch: Option<String>,
    git_remote_slug: Option<String>,
    git_subrepos: Vec<String>,
    initial_file: Option<String>,
    file_tree: Vec<FileTreeEntry>,
    settings: DesktopSettings,
    events: Vec<corvus_core::AgentEventEnvelope>,
    checkpoints: Vec<corvus_core::CheckpointInfo>,
    diff: Option<corvus_core::DiffSummary>,
    annotations: Vec<corvus_core::DiffAnnotation>,
    inbox: Vec<corvus_core::InboxProposal>,
    skills: Vec<corvus_core::SkillRecord>,
    graph: StudioGraphView,
    system1: Option<corvus_core::SystemOneMetrics>,
    remote: Option<corvus_core::RemoteStatus>,
    accounts: Vec<ProviderAccountSummary>,
    cli_accounts: Vec<CliAccountStatus>,
    extensions: ExtensionsSnapshot,
    voice_diag: VoiceDiagnostics,
    security: StudioSecuritySummary,
}

#[derive(Debug, Deserialize)]
struct IpcBridgeRequest {
    payload: IpcRequest,
}

#[derive(Debug, Deserialize)]
struct FileWriteRequest {
    path: String,
    content: String,
}

#[derive(Debug, Serialize)]
struct FileReadResponse {
    name: String,
    path: String,
    language: String,
    content: String,
}

#[derive(Debug, Deserialize)]
struct TtsRequest {
    text: String,
}

fn next_web_temp_wav(prefix: &str) -> PathBuf {
    let seq = WEB_TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    std::env::temp_dir().join(format!("{prefix}-{}-{nanos}-{seq}.wav", std::process::id()))
}

fn should_skip_tree_entry(name: &str) -> bool {
    matches!(
        name,
        ".git"
            | "target"
            | "node_modules"
            | ".corvus-worktrees"
            | ".ssh"
            | ".gnupg"
            | ".aws"
            | ".netrc"
            | "id_rsa"
            | "id_ed25519"
            | "corvusd.db"
            | "graph.db"
            | "system1.db"
            | "skills.db"
            | "remote.db"
    ) || name.ends_with(".db-wal")
        || name.ends_with(".db-shm")
}

fn list_direct_children(dir: &Path, max_entries: usize) -> Result<Vec<FileTreeEntry>> {
    if !dir.is_dir() {
        bail!("El directorio '{}' no existe", dir.display());
    }
    let mut entries = Vec::new();
    let rd = std::fs::read_dir(dir)
        .with_context(|| format!("No se pudo leer el directorio '{}'", dir.display()))?;
    for item in rd {
        let Ok(entry) = item else {
            continue;
        };
        let name = entry.file_name().to_string_lossy().into_owned();
        if should_skip_tree_entry(&name) {
            continue;
        }
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_symlink() {
            continue;
        }
        entries.push(FileTreeEntry {
            path: entry.path(),
            name,
            is_dir: ft.is_dir(),
            depth: 0,
        });
    }
    entries.sort_by(|a, b| {
        b.is_dir.cmp(&a.is_dir).then_with(|| {
            a.name
                .to_ascii_lowercase()
                .cmp(&b.name.to_ascii_lowercase())
        })
    });
    entries.truncate(max_entries);
    Ok(entries)
}

fn is_inside_git_repo(dir: &Path) -> bool {
    dir.ancestors().any(|anc| anc.join(".git").exists())
}

fn parse_github_remote_slug(raw_url: &str) -> Option<String> {
    let trimmed = raw_url.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return None;
    }
    let path_part = if let Some(rest) = trimmed.strip_prefix("git@github.com:") {
        rest
    } else {
        let rest = trimmed
            .strip_prefix("https://")
            .or_else(|| trimmed.strip_prefix("http://"))
            .or_else(|| trimmed.strip_prefix("ssh://"))?;
        let without_auth = rest.rsplit_once('@').map_or(rest, |(_, after)| after);
        let (host, path) = without_auth.split_once('/')?;
        let host_only = host.split(':').next().unwrap_or(host);
        if !host_only.eq_ignore_ascii_case("github.com") {
            return None;
        }
        path
    };
    let clean = path_part.trim_end_matches(".git").trim_matches('/');
    let mut parts = clean.split('/');
    let owner = parts.next()?.trim();
    let repo = parts.next()?.trim();
    if owner.is_empty() || repo.is_empty() || parts.next().is_some() {
        return None;
    }
    Some(format!("{owner}/{repo}"))
}

/// Construye un comando `git` endurecido frente a hooks, fsmonitor, drivers externos y config del sistema.
fn hardened_git_command(dir: &Path) -> Command {
    let mut cmd = Command::new("git");
    cmd.args([
        "-c",
        "core.hooksPath=/dev/null",
        "-c",
        "core.fsmonitor=false",
        "-c",
        "protocol.ext.allow=never",
        "-c",
        "diff.external=",
    ])
    .env("GIT_CONFIG_NOSYSTEM", "1")
    .current_dir(dir)
    .stdin(Stdio::null());
    cmd
}

fn run_git_capture(dir: &Path, args: &[&str]) -> Option<String> {
    let out = hardened_git_command(dir).args(args).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let txt = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if txt.is_empty() { None } else { Some(txt) }
}

fn run_git_checked(dir: &Path, args: &[&str]) -> Result<()> {
    let out = hardened_git_command(dir)
        .args(args)
        .output()
        .with_context(|| format!("No se pudo ejecutar `git {}`", args.join(" ")))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
        let detail = if !stderr.is_empty() { stderr } else { stdout };
        bail!("`git {}` falló: {detail}", args.join(" "));
    }
    Ok(())
}

fn ensure_studio_git_identity(dir: &Path) -> Result<()> {
    if run_git_capture(dir, &["config", "user.name"]).is_none() {
        run_git_checked(dir, &["config", "--local", "user.name", "Corvus ADE"])?;
    }
    if run_git_capture(dir, &["config", "user.email"]).is_none() {
        run_git_checked(dir, &["config", "--local", "user.email", "corvus@local"])?;
    }
    Ok(())
}

fn inspect_git_branch_and_remote(dir: &Path) -> (Option<String>, Option<String>) {
    if !is_inside_git_repo(dir) {
        return (None, None);
    }
    let branch = run_git_capture(dir, &["rev-parse", "--abbrev-ref", "HEAD"])
        .filter(|b| b != "HEAD")
        .or_else(|| run_git_capture(dir, &["rev-parse", "--short", "HEAD"]));
    let remote_slug = run_git_capture(dir, &["remote", "get-url", "origin"])
        .and_then(|u| parse_github_remote_slug(&u));
    (branch, remote_slug)
}

fn detect_git_subrepos(dir: &Path) -> Vec<String> {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut subrepos = Vec::new();
    for item in rd.flatten() {
        let name = item.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') || should_skip_tree_entry(&name) {
            continue;
        }
        let path = item.path();
        if path.is_dir() && path.join(".git").exists() {
            subrepos.push(name);
        }
    }
    subrepos.sort_by_key(|a| a.to_ascii_lowercase());
    subrepos.truncate(8);
    subrepos
}

fn validate_git_repo_for_agent(repo_path: &Path) -> Result<()> {
    if is_inside_git_repo(repo_path) {
        return Ok(());
    }
    let subrepos = detect_git_subrepos(repo_path);
    if subrepos.is_empty() {
        bail!(
            "La carpeta '{}' no es un repositorio Git. Corvus ejecuta las sesiones agénticas en Git worktrees aislados con checkpoints Zero-Trust: abre una carpeta que contenga un repositorio Git (o inicializa uno desde 'Nuevo Workspace').",
            repo_path.display()
        );
    }
    bail!(
        "La carpeta '{}' no es un repositorio Git, aunque contiene subproyectos con Git. Corvus ejecuta las sesiones agénticas sobre Git worktrees aislados con checkpoints Zero-Trust.\n\nRepositorios Git detectados dentro de esta carpeta: {}.\n\nUsa 'Abrir carpeta' (o abre directamente `corvus desktop {}`) para trabajar con el agente sobre uno de esos proyectos.",
        repo_path.display(),
        subrepos.join(", "),
        repo_path.join(&subrepos[0]).display()
    );
}

/// Inicia el servidor HTTP/REST de Corvus Studio y devuelve la dirección real, el token activo y el `JoinHandle`.
pub async fn spawn_studio_server(
    cfg: StudioServerConfig,
) -> Result<(SocketAddr, String, tokio::task::JoinHandle<()>)> {
    let is_loopback = cfg.bind_addr.ip().is_loopback();
    let provided_token = cfg
        .auth_token
        .as_deref()
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .map(ToOwned::to_owned);

    if !is_loopback && provided_token.is_none() {
        bail!(
            "Seguridad Zero-Trust: exponer Corvus Studio fuera de loopback ('{}') requiere especificar --token <CLAVE>.",
            cfg.bind_addr
        );
    }

    let effective_token = provided_token.unwrap_or_else(generate_ephemeral_token);

    let listener = TcpListener::bind(cfg.bind_addr)
        .await
        .with_context(|| format!("No se pudo enlazar Studio Web en {}", cfg.bind_addr))?;
    let local_addr = listener.local_addr()?;

    let config_path = default_desktop_config_path();
    let mut settings = load_settings_from(&config_path);
    if !cfg.default_model.trim().is_empty() {
        settings.default_model = cfg.default_model.clone();
    }

    let mut initial_file = None;
    let raw_root = if let Some(target) = cfg.initial_workspace.as_ref() {
        let resolved = std::fs::canonicalize(target).unwrap_or_else(|_| target.clone());
        if resolved.is_file() {
            initial_file = Some(resolved.clone());
            resolved
                .parent()
                .map(Path::to_path_buf)
                .filter(|p| p.is_dir())
                .unwrap_or_else(|| PathBuf::from("."))
        } else if resolved.is_dir() {
            resolved
        } else {
            settings
                .last_workspace
                .clone()
                .filter(|p| p.is_dir())
                .or_else(|| std::env::current_dir().ok())
                .unwrap_or_else(|| PathBuf::from("."))
        }
    } else {
        settings
            .last_workspace
            .clone()
            .filter(|p| p.is_dir())
            .or_else(|| std::env::current_dir().ok())
            .unwrap_or_else(|| PathBuf::from("."))
    };
    let workspace_root = std::fs::canonicalize(&raw_root).unwrap_or(raw_root);

    if cfg.auto_start_daemon {
        let _ = ensure_corvusd_running(&cfg.socket_path).await;
    }

    let ctx = Arc::new(StudioContext {
        socket_path: cfg.socket_path,
        config_path,
        auto_start_daemon: cfg.auto_start_daemon,
        is_loopback,
        bound_port: local_addr.port(),
        auth_token: effective_token.clone(),
        workspace_root: Mutex::new(workspace_root),
        initial_file: Mutex::new(initial_file),
        settings: Mutex::new(settings),
        active_recording: Mutex::new(None),
        jobs: Mutex::new(HashMap::new()),
        oauth_states: Mutex::new(HashMap::new()),
        terminals: Arc::new(crate::terminal::TerminalManager::new()),
        preview_docs: Mutex::new(VecDeque::with_capacity(16)),
    });

    let handle = tokio::spawn(async move {
        loop {
            let Ok((stream, _peer)) = listener.accept().await else {
                break;
            };
            let ctx_clone = Arc::clone(&ctx);
            tokio::spawn(async move {
                let _ = handle_connection(stream, ctx_clone).await;
            });
        }
    });

    Ok((local_addr, effective_token, handle))
}

/// Lanza Corvus como **aplicación de escritorio nativa ejecutable** (GTK3 + WebKit2GTK)
/// o como servidor Web/Remoto cuando se indica `--web`, `--no-open` o `--bind` externo.
pub fn run_studio_desktop_app(mut cfg: StudioServerConfig) -> Result<()> {
    let use_native_app_window = !cfg.web_only
        && cfg.open_browser
        && cfg.bind_addr.ip().is_loopback()
        && crate::webview_gtk::is_native_webview_available();

    if use_native_app_window {
        // Permitir múltiples ventanas simultáneas sobre distintos proyectos (igual que VS Code)
        // salvo que el usuario eligiera un puerto manual distinto del 7878 por defecto.
        if cfg.bind_addr.port() == 7878 {
            cfg.bind_addr.set_port(0);
        }

        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()?;

        let (tx, rx) = std::sync::mpsc::channel::<Result<(SocketAddr, String)>>();
        let cfg_clone = cfg.clone();
        std::thread::spawn(move || {
            rt.block_on(async move {
                match spawn_studio_server(cfg_clone).await {
                    Ok((addr, token, handle)) => {
                        let _ = tx.send(Ok((addr, token)));
                        let _ = handle.await;
                    }
                    Err(err) => {
                        let _ = tx.send(Err(err));
                    }
                }
            });
        });

        let (addr, token) = rx
            .recv()
            .context("El servidor interno Studio finalizó inesperadamente")??;
        let url = format!("http://127.0.0.1:{}/?token={token}", addr.port());

        let webview_result = crate::webview_gtk::run_native_webview_window(
            crate::webview_gtk::NativeWindowConfig {
                title: "Corvus ADE — Entorno de Desarrollo Agéntico".to_string(),
                url: url.clone(),
                width: 1440,
                height: 900,
                icon_svg: STUDIO_ICON_SVG,
                icon_png: STUDIO_ICON_PNG_256,
            },
        );
        if let Err(err) = webview_result {
            tracing::warn!(
                "No se pudo abrir la ventana nativa GTK/WebKit ({err:#}); usando el navegador del sistema"
            );
            try_open_app_window(&url);
            loop {
                std::thread::park();
            }
        }
        return Ok(());
    }

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    rt.block_on(run_studio_blocking(cfg))
}

/// Ejecuta el servidor Studio en primer plano para modo `--web` o servidor remoto.
pub async fn run_studio_blocking(cfg: StudioServerConfig) -> Result<()> {
    let open_browser = cfg.open_browser;
    let is_loopback = cfg.bind_addr.ip().is_loopback();
    let (addr, token, handle) = spawn_studio_server(cfg).await?;

    let display_host = if addr.ip().is_unspecified() {
        "127.0.0.1".to_string()
    } else {
        addr.ip().to_string()
    };
    let url = format!("http://{display_host}:{}/?token={token}", addr.port());

    println!("================================================================");
    println!(" Corvus ADE — Studio Web & Remoto Zero-Trust activo");
    if is_loopback {
        println!(" URL Local:   {url}");
    } else {
        println!(
            " Acceso Remoto (Windows/VPN): http://<IP-SERVIDOR>:{}/",
            addr.port()
        );
        println!(" Autenticación: cabecera X-Corvus-Token o ?token=<CLAVE>");
    }
    println!("================================================================");

    if open_browser {
        try_open_app_window(&url);
    }

    handle.await?;
    Ok(())
}

fn try_open_app_window(url: &str) {
    let chromium_candidates = [
        "google-chrome",
        "google-chrome-stable",
        "chromium",
        "chromium-browser",
        "brave-browser",
        "microsoft-edge",
        "vivaldi",
    ];
    if let Some(bin) = crate::voice::find_binary(&chromium_candidates, "")
        && Command::new(&bin)
            .arg(format!("--app={url}"))
            .arg("--class=corvus-ade")
            .arg("--window-size=1440,900")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .is_ok()
    {
        return;
    }

    if let Some(firefox) = crate::voice::find_binary(&["firefox"], "")
        && Command::new(&firefox)
            .args(["--new-window", url])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .is_ok()
    {
        return;
    }

    let _ = Command::new("xdg-open")
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
}

/// Valida que una URL externa use exclusivamente los esquemas `http://` o `https://` sin caracteres de control.
#[must_use]
pub fn is_valid_external_http_url(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > 2048
        || trimmed.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return false;
    }
    let Ok(parsed) = reqwest::Url::parse(trimmed) else {
        return false;
    };
    matches!(parsed.scheme(), "http" | "https") && parsed.has_host()
}

/// Abre de forma segura una URL `http://` o `https://` validada en el navegador del sistema.
pub fn open_external_http_url(url: &str) {
    if !is_valid_external_http_url(url) {
        return;
    }
    #[cfg(target_os = "macos")]
    {
        let _ = Command::new("open")
            .arg(url)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
    }
    #[cfg(target_os = "windows")]
    {
        let _ = Command::new("rundll32")
            .args(["url.dll,FileProtocolHandler", url])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let _ = Command::new("xdg-open")
            .arg(url)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
    }
}

/// Instala los iconos Bohemian (SVG + PNG 48..512px) y el archivo `.desktop` dentro de `xdg_data_home`.
pub fn install_desktop_launcher_in(xdg_data_home: &Path, exe_path: &Path) -> Result<PathBuf> {
    let icons_dir = xdg_data_home.join("icons/hicolor/scalable/apps");
    let apps_dir = xdg_data_home.join("applications");
    std::fs::create_dir_all(&icons_dir).with_context(|| {
        format!(
            "No se pudo crear el directorio de iconos {}",
            icons_dir.display()
        )
    })?;
    std::fs::create_dir_all(&apps_dir).with_context(|| {
        format!(
            "No se pudo crear el directorio de aplicaciones {}",
            apps_dir.display()
        )
    })?;

    let icon_path = icons_dir.join("corvus-ade.svg");
    std::fs::write(&icon_path, STUDIO_ICON_SVG).with_context(|| {
        format!(
            "No se pudo escribir el icono SVG en {}",
            icon_path.display()
        )
    })?;

    for (subdir, bytes) in [
        ("icons/hicolor/48x48/apps", STUDIO_ICON_PNG_48),
        ("icons/hicolor/128x128/apps", STUDIO_ICON_PNG_128),
        ("icons/hicolor/256x256/apps", STUDIO_ICON_PNG_256),
        ("icons/hicolor/512x512/apps", STUDIO_ICON_PNG_512),
    ] {
        let dir = xdg_data_home.join(subdir);
        std::fs::create_dir_all(&dir).with_context(|| {
            format!(
                "No se pudo crear el directorio de iconos rasterizados {}",
                dir.display()
            )
        })?;
        let png_path = dir.join("corvus-ade.png");
        std::fs::write(&png_path, bytes).with_context(|| {
            format!("No se pudo escribir el icono PNG en {}", png_path.display())
        })?;
    }

    let desktop_path = apps_dir.join("corvus-ade.desktop");
    let exe_display = exe_path.display();
    let entry = format!(
        "[Desktop Entry]\n\
         Type=Application\n\
         Version=1.0\n\
         Name=Corvus ADE\n\
         GenericName=Entorno de Desarrollo Agéntico\n\
         Comment=Entorno de Desarrollo Agéntico Zero-Trust Bohemian\n\
         Exec=\"{exe_display}\" %F\n\
         Icon=corvus-ade\n\
         Terminal=false\n\
         Categories=Development;IDE;\n\
         MimeType=text/markdown;text/html;text/plain;\n\
         StartupNotify=true\n\
         StartupWMClass=corvus-ade\n"
    );
    std::fs::write(&desktop_path, entry).with_context(|| {
        format!(
            "No se pudo escribir el lanzador .desktop en {}",
            desktop_path.display()
        )
    })?;

    Ok(desktop_path)
}

/// Instala el lanzador de escritorio `.desktop`, los iconos Bohemian y actualiza las cachés XDG/GTK.
pub fn install_desktop_launcher() -> Result<PathBuf> {
    let data_home = if let Ok(dir) = std::env::var("XDG_DATA_HOME")
        && !dir.trim().is_empty()
    {
        PathBuf::from(dir)
    } else if let Ok(home) = std::env::var("HOME")
        && !home.trim().is_empty()
    {
        PathBuf::from(home).join(".local/share")
    } else {
        return Err(anyhow!(
            "No se pudo resolver XDG_DATA_HOME ni HOME para instalar el lanzador .desktop"
        ));
    };

    let exe_path = std::env::current_exe()
        .context("No se pudo resolver la ruta del ejecutable corvus-desktop")?;
    let desktop_path = install_desktop_launcher_in(&data_home, &exe_path)?;

    #[cfg(target_os = "linux")]
    {
        let hicolor_dir = data_home.join("icons/hicolor");
        let apps_dir = data_home.join("applications");
        let _ = Command::new("gtk-update-icon-cache")
            .arg("-f")
            .arg("-t")
            .arg(&hicolor_dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        let _ = Command::new("update-desktop-database")
            .arg(&apps_dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }

    Ok(desktop_path)
}

struct ParsedHttpRequest {
    method: String,
    path: String,
    query: HashMap<String, String>,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

const HTTP_READ_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

async fn read_http_request(stream: &mut TcpStream) -> Result<Option<ParsedHttpRequest>> {
    tokio::time::timeout(HTTP_READ_TIMEOUT, read_http_request_inner(stream))
        .await
        .map_err(|_| {
            anyhow!(
                "Timeout leyendo petición HTTP ({}s)",
                HTTP_READ_TIMEOUT.as_secs()
            )
        })?
}

async fn read_http_request_inner(stream: &mut TcpStream) -> Result<Option<ParsedHttpRequest>> {
    let mut buf = Vec::with_capacity(8192);
    let mut temp = [0u8; 4096];
    let header_end;

    loop {
        let n = stream.read(&mut temp).await?;
        if n == 0 {
            if buf.is_empty() {
                return Ok(None);
            }
            return Err(anyhow!(
                "Conexión cerrada antes de completar cabeceras HTTP"
            ));
        }
        buf.extend_from_slice(&temp[..n]);
        if let Some(pos) = find_subslice(&buf, b"\r\n\r\n") {
            header_end = pos;
            break;
        }
        if buf.len() > 64 * 1024 {
            return Err(anyhow!("Cabecera HTTP excede 64 KiB"));
        }
    }

    let header_str = std::str::from_utf8(&buf[..header_end])?;
    let mut lines = header_str.split("\r\n");
    let request_line = lines.next().ok_or_else(|| anyhow!("Request HTTP vacío"))?;
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("GET").to_uppercase();
    let raw_target = parts.next().unwrap_or("/");

    let (raw_path, raw_query) = raw_target.split_once('?').unwrap_or((raw_target, ""));
    let path = raw_path.to_string();
    let query = parse_query(raw_query);

    let mut headers = HashMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }

    let content_length = headers
        .get("content-length")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(0);

    if content_length > 32 * 1024 * 1024 {
        return Err(anyhow!("Cuerpo HTTP excede límite de 32 MiB"));
    }

    let body_start = header_end + 4;
    let mut body = buf[body_start..].to_vec();
    while body.len() < content_length {
        let n = stream.read(&mut temp).await?;
        if n == 0 {
            break;
        }
        body.extend_from_slice(&temp[..n]);
    }
    body.truncate(content_length);

    Ok(Some(ParsedHttpRequest {
        method,
        path,
        query,
        headers,
        body,
    }))
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn parse_query(q: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for pair in q.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        map.insert(percent_decode(k), percent_decode(v));
    }
    map
}

fn percent_decode(input: &str) -> String {
    let mut out = Vec::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(h), Some(l)) = (from_hex(bytes[i + 1]), from_hex(bytes[i + 2])) {
                out.push((h << 4) | l);
                i += 3;
                continue;
            }
        } else if bytes[i] == b'+' {
            out.push(b' ');
            i += 1;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

const fn from_hex(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

async fn write_http_response(
    stream: &mut TcpStream,
    status: u16,
    content_type: &str,
    body: &[u8],
) -> Result<()> {
    write_http_response_with_nonce(stream, status, content_type, body, None).await
}

async fn write_http_response_with_nonce(
    stream: &mut TcpStream,
    status: u16,
    content_type: &str,
    body: &[u8],
    script_nonce: Option<&str>,
) -> Result<()> {
    let script_src = match script_nonce {
        Some(nonce) => format!("'self' 'nonce-{nonce}'"),
        None => "'none'".to_string(),
    };
    let csp = format!(
        "default-src 'self'; script-src {script_src}; style-src 'self' 'unsafe-inline'; img-src 'self' data: blob: https:; media-src 'self' blob:; connect-src 'self'; frame-src 'self' http: https: blob:; frame-ancestors 'none'; base-uri 'none'; form-action 'self'"
    );
    write_http_response_with_csp(stream, status, content_type, body, &csp, "DENY").await
}

async fn write_http_response_with_csp(
    stream: &mut TcpStream,
    status: u16,
    content_type: &str,
    body: &[u8],
    csp: &str,
    x_frame_options: &'static str,
) -> Result<()> {
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        500 => "Internal Server Error",
        _ => "OK",
    };
    let header = format!(
        "HTTP/1.1 {status} {reason}\r\n\
         Content-Type: {content_type}\r\n\
         Content-Length: {}\r\n\
         Cache-Control: no-store\r\n\
         X-Content-Type-Options: nosniff\r\n\
         X-Frame-Options: {x_frame_options}\r\n\
         Referrer-Policy: no-referrer\r\n\
         Cross-Origin-Resource-Policy: same-origin\r\n\
         Content-Security-Policy: {csp}\r\n\
         Connection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(header.as_bytes()).await?;
    stream.write_all(body).await?;
    stream.flush().await?;
    Ok(())
}

/// Genera un token efímero CSPRNG de 256 bits (64 caracteres hexadecimales).
#[must_use]
pub fn generate_ephemeral_token() -> String {
    format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    )
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn is_loopback_host_header(raw_host: &str) -> bool {
    let host_only = if raw_host.starts_with('[') {
        raw_host
            .split(']')
            .next()
            .map(|h| h.trim_start_matches('['))
            .unwrap_or("")
    } else {
        raw_host.split(':').next().unwrap_or("")
    };
    matches!(
        host_only.trim().to_ascii_lowercase().as_str(),
        "127.0.0.1" | "localhost" | "::1"
    )
}

fn extract_origin_authority(origin: &str) -> Option<&str> {
    let rest = origin
        .strip_prefix("http://")
        .or_else(|| origin.strip_prefix("https://"))?;
    Some(rest.split('/').next().unwrap_or(rest).trim())
}

fn validate_origin_and_host(
    req: &ParsedHttpRequest,
    ctx: &StudioContext,
) -> Result<(), &'static str> {
    let host_hdr = req.headers.get("host").map(String::as_str);
    if ctx.is_loopback {
        let Some(host) = host_hdr.map(str::trim).filter(|h| !h.is_empty()) else {
            return Err("Cabecera Host requerida en modo local");
        };
        if !is_loopback_host_header(host) {
            return Err("Cabecera Host rechazada por protección anti-DNS-Rebinding");
        }
    }

    if req.path.starts_with("/api/")
        && let Some(origin) = req.headers.get("origin")
    {
        let origin_auth = extract_origin_authority(origin).ok_or("Cabecera Origin inválida")?;
        if ctx.is_loopback && !is_loopback_host_header(origin_auth) {
            return Err("Origen cross-origin bloqueado en modo local");
        }
        if let Some(host) = host_hdr
            && !origin_auth.eq_ignore_ascii_case(host)
            && !origin_auth.eq_ignore_ascii_case(&format!("{host}:{}", ctx.bound_port))
        {
            return Err("Origen cross-origin bloqueado por política CSRF");
        }
    }

    Ok(())
}

fn is_authorized(req: &ParsedHttpRequest, expected: &str) -> bool {
    if let Some(hdr) = req.headers.get("x-corvus-token")
        && constant_time_eq(hdr.as_bytes(), expected.as_bytes())
    {
        return true;
    }
    if let Some(qtok) = req.query.get("token")
        && constant_time_eq(qtok.as_bytes(), expected.as_bytes())
    {
        return true;
    }
    false
}

async fn handle_connection(mut stream: TcpStream, ctx: Arc<StudioContext>) -> Result<()> {
    let Some(req) = read_http_request(&mut stream).await? else {
        return Ok(());
    };

    if let Err(reason) = validate_origin_and_host(&req, &ctx) {
        return write_http_response(
            &mut stream,
            403,
            "text/plain; charset=utf-8",
            reason.as_bytes(),
        )
        .await;
    }

    match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/") => {
            let script_nonce = generate_ephemeral_token();
            let html =
                STUDIO_HTML.replacen("<script>", &format!("<script nonce=\"{script_nonce}\">"), 1);
            return write_http_response_with_nonce(
                &mut stream,
                200,
                "text/html; charset=utf-8",
                html.as_bytes(),
                Some(&script_nonce),
            )
            .await;
        }
        ("GET", "/manifest.json") => {
            return write_http_response(
                &mut stream,
                200,
                "application/manifest+json; charset=utf-8",
                PWA_MANIFEST.as_bytes(),
            )
            .await;
        }
        ("GET", "/icon.svg") => {
            return write_http_response(
                &mut stream,
                200,
                "image/svg+xml; charset=utf-8",
                STUDIO_ICON_SVG.as_bytes(),
            )
            .await;
        }
        ("GET", "/icon-256.png") => {
            return write_http_response(&mut stream, 200, "image/png", STUDIO_ICON_PNG_256).await;
        }
        ("GET", "/icon-512.png") => {
            return write_http_response(&mut stream, 200, "image/png", STUDIO_ICON_PNG_512).await;
        }
        ("GET", "/sw.js") => {
            return write_http_response(
                &mut stream,
                200,
                "application/javascript; charset=utf-8",
                SERVICE_WORKER_JS.as_bytes(),
            )
            .await;
        }
        ("GET", "/oauth/callback") => {
            return handle_oauth_callback(&mut stream, &ctx, &req).await;
        }
        _ => {}
    }

    if req.method == "GET"
        && let Some(grant) = req.path.strip_prefix("/preview-doc/")
    {
        return handle_public_preview_doc(&mut stream, &ctx, grant).await;
    }

    if !is_authorized(&req, &ctx.auth_token) {
        return write_http_response(
            &mut stream,
            401,
            "text/plain; charset=utf-8",
            b"Token de acceso Corvus Studio requerido (X-Corvus-Token)",
        )
        .await;
    }

    if req.method == "GET" && req.path == "/api/preview/asset" {
        return handle_api_preview_asset(&mut stream, &ctx, &req).await;
    }

    let result: Result<(u16, &'static str, Vec<u8>)> =
        match (req.method.as_str(), req.path.as_str()) {
            ("GET", "/api/state") => handle_api_state(&ctx, &req).await,
            ("GET", "/api/chat/history") => handle_api_chat_history(&ctx).await,
            ("GET", "/api/chat/messages") => handle_api_chat_messages(&ctx, &req).await,
            ("POST", "/api/chat/prompt") => handle_api_chat_prompt(Arc::clone(&ctx), &req),
            ("POST", "/api/checkpoints/create") => handle_api_checkpoints_create(&ctx, &req).await,
            ("POST", "/api/checkpoints/rollback") => {
                handle_api_checkpoints_rollback(&ctx, &req).await
            }
            ("GET", "/api/jobs") => handle_api_job_status(&ctx, &req).await,
            ("POST", "/api/ipc") => handle_api_ipc(&ctx, &req).await,
            ("POST", "/api/daemon/ensure") => handle_api_daemon_ensure(&ctx).await,
            ("POST", "/api/daemon/stop") => handle_api_daemon_stop(&ctx).await,
            ("POST", "/api/desktop/install") => handle_api_desktop_install(&ctx),
            ("POST", "/api/dialog/open") => handle_api_dialog_open(&ctx, &req).await,
            ("POST", "/api/settings") => handle_api_save_settings(&ctx, &req),
            ("GET", "/api/accounts") => handle_api_accounts_list(&ctx).await,
            ("POST", "/api/accounts") => handle_api_accounts_upsert(&ctx, &req).await,
            ("POST", "/api/accounts/delete") => handle_api_accounts_delete(&ctx, &req).await,
            ("POST", "/api/accounts/active") => handle_api_accounts_active(&ctx, &req).await,
            ("POST", "/api/accounts/test") => handle_api_accounts_test(&ctx, &req).await,
            ("POST", "/api/accounts/oauth/start") => handle_api_accounts_oauth_start(&ctx, &req),
            ("POST", "/api/accounts/cli-login") => handle_api_accounts_cli_login(&ctx, &req),
            ("GET", "/api/extensions") => handle_api_extensions_list(&ctx).await,
            ("POST", "/api/extensions/mcp") => handle_api_extensions_mcp_upsert(&ctx, &req).await,
            ("POST", "/api/extensions/mcp/delete") => {
                handle_api_extensions_mcp_delete(&ctx, &req).await
            }
            ("POST", "/api/extensions/mcp/probe") => {
                handle_api_extensions_mcp_probe(&ctx, &req).await
            }
            ("POST", "/api/extensions/mcp/import") => {
                handle_api_extensions_mcp_import(&ctx, &req).await
            }
            ("POST", "/api/extensions/tool") => handle_api_extensions_tool_upsert(&ctx, &req).await,
            ("POST", "/api/extensions/tool/delete") => {
                handle_api_extensions_tool_delete(&ctx, &req).await
            }
            ("GET", "/api/fs/tree") => handle_api_fs_tree(&ctx, &req),
            ("GET", "/api/fs/children") => handle_api_fs_children(&ctx, &req),
            ("GET", "/api/fs/read") => handle_api_fs_read(&ctx, &req),
            ("POST", "/api/fs/write") => handle_api_fs_write(&ctx, &req),
            ("POST", "/api/workspace/create") => handle_api_workspace_create(&ctx, &req).await,
            ("POST", "/api/workspace/open") => handle_api_workspace_open(&ctx, &req),
            ("POST", "/api/workspace/init-git") => handle_api_workspace_init_git(&ctx),
            ("POST", "/api/git/commit") => handle_api_git_commit(&ctx, &req).await,
            ("POST", "/api/voice/probe") => handle_api_voice_probe(&ctx),
            ("POST", "/api/voice/record/start") => handle_api_voice_record_start(&ctx),
            ("POST", "/api/voice/record/stop") => handle_api_voice_record_stop(&ctx).await,
            ("POST", "/api/voice/stt") => handle_api_voice_stt(&ctx, &req).await,
            ("POST", "/api/voice/tts") => handle_api_voice_tts(&ctx, &req).await,
            ("GET", "/api/terminal/list") => handle_api_terminal_list(&ctx),
            ("POST", "/api/terminal/spawn") => handle_api_terminal_spawn(&ctx, &req),
            ("GET", "/api/terminal/poll") => handle_api_terminal_poll(&ctx, &req),
            ("POST", "/api/terminal/input") => handle_api_terminal_input(&ctx, &req),
            ("POST", "/api/terminal/resize") => handle_api_terminal_resize(&ctx, &req),
            ("POST", "/api/terminal/close") => handle_api_terminal_close(&ctx, &req),
            ("GET", "/api/preview/html") => handle_api_preview_html(&ctx, &req),
            ("POST", "/api/system/open-url") => handle_api_system_open_url(&ctx, &req),
            _ => Ok((
                404,
                "application/json; charset=utf-8",
                br#"{"error":"Ruta no encontrada"}"#.to_vec(),
            )),
        };

    match result {
        Ok((status, ctype, body)) => write_http_response(&mut stream, status, ctype, &body).await,
        Err(err) => {
            if let Some(client) = err.downcast_ref::<ClientError>() {
                let (status, ctype, body) = json_error_bytes(client.status, &client.message);
                write_http_response(&mut stream, status, ctype, &body).await
            } else {
                tracing::warn!("Studio 500: {err:#}");
                let (status, ctype, body) = json_error_bytes(500, "Error interno del servidor");
                write_http_response(&mut stream, status, ctype, &body).await
            }
        }
    }
}

async fn handle_api_state(
    ctx: &StudioContext,
    req: &ParsedHttpRequest,
) -> Result<(u16, &'static str, Vec<u8>)> {
    let mut boot_message = None;
    if ctx.auto_start_daemon
        && let Ok(DaemonBootStatus::AutoStarted { pid }) =
            ensure_corvusd_running(&ctx.socket_path).await
    {
        boot_message = Some(format!(
            "corvusd iniciado automáticamente en segundo plano (PID {pid})"
        ));
    }

    let socket = &ctx.socket_path;
    let (health, daemon_error) = match send_ipc_request(socket, &IpcRequest::Health).await {
        Ok(IpcPayload::Health(h)) => (Some(h), None),
        Ok(other) => (
            None,
            Some(format!("Respuesta inesperada de corvusd en Health: {other:?}")),
        ),
        Err(err) => (None, Some(format!("{err:#}"))),
    };

    let sessions = match send_ipc_request(socket, &IpcRequest::ListSessions).await {
        Ok(IpcPayload::Sessions(list)) => list,
        _ => Vec::new(),
    };

    let requested_sid = req
        .query
        .get("session_id")
        .and_then(|s| s.parse::<SessionId>().ok())
        .or_else(|| sessions.first().map(|s| s.session_id));

    let workspace_root = ctx
        .workspace_root
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    let repo_for_graph = sessions
        .iter()
        .find(|s| Some(s.session_id) == requested_sid)
        .map(|s| s.repo_path.clone())
        .unwrap_or_else(|| workspace_root.clone());

    let req_inbox = IpcRequest::InboxList { status: None };
    let req_skills = IpcRequest::SkillList { status: None };
    let req_mem_query = IpcRequest::MemoryQuery {
        repo_path: repo_for_graph.clone(),
        query: String::new(),
        views: Vec::new(),
        max_nodes: Some(32),
        include_global: true,
    };
    let req_mem_stats = IpcRequest::MemoryStats {
        repo_path: Some(repo_for_graph),
    };
    let req_sys1 = IpcRequest::SystemOneStatus;
    let req_remote = IpcRequest::RemoteStatus;
    let req_accounts = IpcRequest::AccountsList;
    let req_extensions = IpcRequest::ExtensionsList;
    let req_history = IpcRequest::ListChatHistory;

    let (
        inbox_res,
        skills_res,
        nodes_res,
        stats_res,
        sys1_res,
        rem_res,
        accounts_res,
        ext_res,
        history_res,
    ) = tokio::join!(
        send_ipc_request(socket, &req_inbox),
        send_ipc_request(socket, &req_skills),
        send_ipc_request(socket, &req_mem_query),
        send_ipc_request(socket, &req_mem_stats),
        send_ipc_request(socket, &req_sys1),
        send_ipc_request(socket, &req_remote),
        send_ipc_request(socket, &req_accounts),
        send_ipc_request(socket, &req_extensions),
        send_ipc_request(socket, &req_history),
    );

    let inbox = match inbox_res {
        Ok(IpcPayload::InboxProposals(v)) => v,
        _ => Vec::new(),
    };
    let skills = match skills_res {
        Ok(IpcPayload::Skills(v)) => v,
        _ => Vec::new(),
    };
    let graph_nodes = match nodes_res {
        Ok(IpcPayload::MemoryQueryResult { nodes, .. }) => nodes,
        _ => Vec::new(),
    };
    let graph_stats = match stats_res {
        Ok(IpcPayload::MemoryStats(s)) => Some(s),
        _ => None,
    };
    let system1 = match sys1_res {
        Ok(IpcPayload::SystemOneMetrics(m)) => Some(m),
        _ => None,
    };
    let remote = match rem_res {
        Ok(IpcPayload::RemoteStatus(r)) => Some(*r),
        _ => None,
    };
    let (accounts, cli_accounts) = match accounts_res {
        Ok(IpcPayload::Accounts {
            accounts,
            cli_accounts,
        }) => (accounts, cli_accounts),
        _ => (Vec::new(), Vec::new()),
    };
    let extensions = match ext_res {
        Ok(IpcPayload::Extensions(ext)) => *ext,
        _ => ExtensionsSnapshot::default(),
    };
    let chat_history = match history_res {
        Ok(IpcPayload::ChatHistory(list)) => list,
        _ => Vec::new(),
    };

    let (events, checkpoints, diff, annotations) = if let Some(sid) = requested_sid {
        let req_ev = IpcRequest::GetEvents {
            session_id: sid,
            limit: Some(50),
        };
        let req_cp = IpcRequest::ListCheckpoints { session_id: sid };
        let req_df = IpcRequest::GetDiff { session_id: sid };
        let req_an = IpcRequest::DiffAnnotationsList {
            session_id: sid,
            unresolved_only: false,
        };
        let (ev_r, cp_r, df_r, an_r) = tokio::join!(
            send_ipc_request(socket, &req_ev),
            send_ipc_request(socket, &req_cp),
            send_ipc_request(socket, &req_df),
            send_ipc_request(socket, &req_an),
        );
        (
            match ev_r {
                Ok(IpcPayload::Events(v)) => v,
                _ => Vec::new(),
            },
            match cp_r {
                Ok(IpcPayload::Checkpoints(v)) => v,
                _ => Vec::new(),
            },
            match df_r {
                Ok(IpcPayload::Diff(d)) => Some(d),
                _ => None,
            },
            match an_r {
                Ok(IpcPayload::DiffAnnotations(v)) => v,
                _ => Vec::new(),
            },
        )
    } else {
        (Vec::new(), Vec::new(), None, Vec::new())
    };

    let workspace_is_git = is_inside_git_repo(&workspace_root);
    let (git_branch, git_remote_slug) = inspect_git_branch_and_remote(&workspace_root);
    let git_subrepos = if workspace_is_git {
        Vec::new()
    } else {
        detect_git_subrepos(&workspace_root)
    };
    let file_tree = list_direct_children(&workspace_root, 240).unwrap_or_default();
    let initial_file = ctx
        .initial_file
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
        .map(|p| p.display().to_string());
    let settings = ctx.settings.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let voice_diag = probe_voice_environment(&settings.voice);

    let snapshot = StudioStateSnapshot {
        boot_message,
        daemon_error,
        health,
        sessions,
        chat_history,
        workspace_root: workspace_root.display().to_string(),
        workspace_is_git,
        git_branch,
        git_remote_slug,
        git_subrepos,
        initial_file,
        file_tree,
        settings,
        events,
        checkpoints,
        diff,
        annotations,
        inbox,
        skills,
        graph: StudioGraphView {
            nodes: graph_nodes,
            stats: graph_stats,
        },
        system1,
        remote,
        accounts,
        cli_accounts,
        extensions,
        voice_diag,
        security: StudioSecuritySummary {
            token_active: true,
            is_loopback: ctx.is_loopback,
            workspace_confined: true,
        },
    };

    Ok((
        200,
        "application/json; charset=utf-8",
        serde_json::to_vec(&snapshot)?,
    ))
}

const MAX_CHAT_IMAGES: usize = 4;
const MAX_CHAT_IMAGE_B64_CHARS: usize = 5_600_000;

fn normalize_base64_image(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    let payload = if let Some(rest) = trimmed.strip_prefix("data:") {
        let Some((_, b64)) = rest.split_once(";base64,") else {
            bail!("La imagen adjunta debe venir codificada en data URL base64");
        };
        b64
    } else {
        trimmed
    };
    let clean: String = payload.chars().filter(|c| !c.is_whitespace()).collect();
    if clean.is_empty() {
        bail!("Imagen base64 vacía");
    }
    if clean.len() > MAX_CHAT_IMAGE_B64_CHARS {
        bail!("La imagen adjunta supera el tamaño máximo permitido (4 MiB)");
    }
    if !clean
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'='))
    {
        bail!("La imagen adjunta contiene caracteres base64 inválidos");
    }
    Ok(clean)
}

fn compile_prompt_and_images(
    ws_root: &Path,
    raw_prompt: &str,
    attachments: &[ChatAttachmentInput],
) -> Result<(String, Vec<String>)> {
    let mut context_blocks: Vec<String> = Vec::new();
    let mut images: Vec<String> = Vec::new();

    for att in attachments {
        match att.kind.as_str() {
            "image" => {
                if images.len() >= MAX_CHAT_IMAGES {
                    bail!("Máximo {MAX_CHAT_IMAGES} imágenes adjuntas por mensaje");
                }
                let raw_b64 = att
                    .base64
                    .as_deref()
                    .ok_or_else(|| anyhow!("Falta base64 en imagen adjunta"))?;
                images.push(normalize_base64_image(raw_b64)?);
                let _ = &att.mime;
            }
            "file_ref" | "file_text" => {
                let mut excerpt = att.content.clone().unwrap_or_default();
                if excerpt.trim().is_empty()
                    && att.kind == "file_ref"
                    && let Some(raw_path) = att.path.as_deref()
                {
                    let safe_path = resolve_safe_workspace_path(ws_root, raw_path, true)?;
                    let meta = std::fs::metadata(&safe_path)?;
                    if meta.len() > MAX_WEB_FILE_BYTES {
                        bail!(
                            "Archivo adjunto supera límite de {} bytes",
                            MAX_WEB_FILE_BYTES
                        );
                    }
                    let full = std::fs::read_to_string(&safe_path)?;
                    let lines: Vec<&str> = full.lines().collect();
                    let s = att.start_line.unwrap_or(1).max(1);
                    let e = att.end_line.unwrap_or(lines.len().max(1)).min(lines.len());
                    if s <= e && !lines.is_empty() {
                        excerpt = lines[s - 1..e].join("\n");
                    }
                }
                if excerpt.len() as u64 > MAX_WEB_FILE_BYTES {
                    bail!(
                        "El contenido adjunto supera límite de {} bytes",
                        MAX_WEB_FILE_BYTES
                    );
                }
                let display_name = att
                    .path
                    .as_deref()
                    .and_then(|p| {
                        Path::new(p)
                            .strip_prefix(ws_root)
                            .ok()
                            .map(|r| r.display().to_string())
                    })
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| {
                        if att.name.trim().is_empty() {
                            "archivo".to_string()
                        } else {
                            att.name.trim().to_string()
                        }
                    });
                let range_info = match (att.start_line, att.end_line) {
                    (Some(s), Some(e)) => format!(" (L{s}-L{e})"),
                    _ => String::new(),
                };
                let lang = att
                    .language
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("");
                context_blocks.push(format!(
                    "[Archivo adjunto: {display_name}{range_info}]\n```{lang}\n{excerpt}\n```"
                ));
            }
            other => {
                bail!("Tipo de adjunto no soportado: '{other}'");
            }
        }
    }

    let trimmed = raw_prompt.trim();
    let final_prompt = if context_blocks.is_empty() {
        trimmed.to_string()
    } else if trimmed.is_empty() {
        format!(
            "Contexto adjuntado por el usuario:\n\n{}",
            context_blocks.join("\n\n")
        )
    } else {
        format!(
            "{trimmed}\n\n---\nContexto adjuntado por el usuario:\n\n{}",
            context_blocks.join("\n\n")
        )
    };

    if final_prompt.trim().is_empty() && images.is_empty() {
        bail!("El prompt no puede estar vacío");
    }

    Ok((final_prompt, images))
}

fn handle_api_chat_prompt(
    ctx: Arc<StudioContext>,
    req: &ParsedHttpRequest,
) -> Result<(u16, &'static str, Vec<u8>)> {
    let parsed: ChatPromptRequest =
        serde_json::from_slice(&req.body).context("Petición /api/chat/prompt inválida")?;

    let default_repo = ctx
        .workspace_root
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    let canon_root = std::fs::canonicalize(&default_repo).unwrap_or_else(|_| default_repo.clone());
    let repo_path = if let Some(raw_repo) = parsed.repo_path {
        if raw_repo.as_os_str().is_empty() {
            canon_root.clone()
        } else {
            let candidate = if raw_repo.is_absolute() {
                raw_repo
            } else {
                canon_root.join(raw_repo)
            };
            let Ok(canon_req) = std::fs::canonicalize(&candidate) else {
                return Ok(json_error_bytes(
                    403,
                    "Seguridad Zero-Trust: repo_path inválido o fuera del workspace activo",
                ));
            };
            if !canon_req.starts_with(&canon_root) || !is_allowed_workspace_dir(&canon_req) {
                return Ok(json_error_bytes(
                    403,
                    "Seguridad Zero-Trust: repo_path debe permanecer confinado dentro del workspace activo",
                ));
            }
            canon_req
        }
    } else {
        canon_root
    };
    let (compiled_prompt, images) =
        compile_prompt_and_images(&default_repo, &parsed.prompt, &parsed.attachments)?;

    let agent_mode = match parsed.agent_mode.as_deref().map(str::trim) {
        Some("multi_collab") => "multi_collab".to_string(),
        Some("multi_fanout") => "multi_fanout".to_string(),
        _ => "single".to_string(),
    };

    let seq = WEB_JOB_COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let job_id = format!("job-{}-{nanos}-{seq}", std::process::id());

    let default_model = ctx
        .settings
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .default_model
        .clone();
    let requested_model = parsed
        .model
        .map(|m| m.trim().to_string())
        .filter(|m| !m.is_empty());
    let model = requested_model.clone().unwrap_or(default_model);
    let profile = parsed.profile.unwrap_or_default();
    let now_utc = chrono::Utc::now();

    {
        let mut jobs = ctx.jobs.lock().unwrap_or_else(|e| e.into_inner());
        if jobs.len() > 64 {
            let done_ids: Vec<String> = jobs
                .iter()
                .filter(|(_, j)| j.status != JobStatus::Running)
                .map(|(k, _)| k.clone())
                .take(32)
                .collect();
            for id in done_ids {
                jobs.remove(&id);
            }
        }
        jobs.insert(
            job_id.clone(),
            PromptJobState {
                job_id: job_id.clone(),
                status: JobStatus::Running,
                session_id: parsed.session_id,
                started_at: std::time::Instant::now(),
                started_at_utc: now_utc,
                elapsed_ms: 0,
                agent_mode: agent_mode.clone(),
                active_phase: Some("Preparando entorno y contexto…".to_string()),
                steps: Vec::new(),
                thinking: Vec::new(),
                response: None,
                iterations: None,
                total_tokens: None,
                tripped_breaker: None,
                error: None,
            },
        );
    }

    let job_id_bg = job_id.clone();
    let enabled_tools = parsed.enabled_tools;
    tokio::spawn(async move {
        let outcome = run_async_chat_prompt(
            Arc::clone(&ctx),
            &job_id_bg,
            parsed.session_id,
            repo_path,
            model,
            requested_model,
            profile,
            compiled_prompt,
            images,
            enabled_tools,
            agent_mode,
        )
        .await;

        let mut jobs = ctx.jobs.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(job) = jobs.get_mut(&job_id_bg) {
            job.elapsed_ms =
                u64::try_from(job.started_at.elapsed().as_millis()).unwrap_or(u64::MAX);
            job.active_phase = None;
            match outcome {
                Ok(done) => {
                    job.status = JobStatus::Done;
                    job.session_id = done.session_id;
                    job.response = Some(done.response);
                    job.iterations = Some(done.iterations);
                    job.total_tokens = Some(done.total_tokens);
                    job.tripped_breaker = done.tripped_breaker;
                    job.error = None;
                }
                Err(err) => {
                    job.status = JobStatus::Error;
                    job.error = Some(format!("{err:#}"));
                }
            }
        }
    });

    Ok((
        200,
        "application/json; charset=utf-8",
        serde_json::to_vec(&serde_json::json!({ "job_id": job_id }))?,
    ))
}

struct PromptJobOutcome {
    session_id: Option<SessionId>,
    response: String,
    iterations: usize,
    total_tokens: usize,
    tripped_breaker: Option<String>,
}

fn set_job_phase(ctx: &StudioContext, job_id: &str, phase: impl Into<String>) {
    let mut jobs = ctx.jobs.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(job) = jobs.get_mut(job_id) {
        job.active_phase = Some(phase.into());
    }
}

fn push_job_step(ctx: &StudioContext, job_id: &str, step: JobTraceStep) {
    let mut jobs = ctx.jobs.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(job) = jobs.get_mut(job_id) {
        job.steps.push(step);
    }
}

fn complete_job_step(ctx: &StudioContext, job_id: &str, title: &str, status: &str) {
    let mut jobs = ctx.jobs.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(job) = jobs.get_mut(job_id)
        && let Some(step) = job
            .steps
            .iter_mut()
            .rev()
            .find(|s| s.title == title && s.status == "running")
    {
        step.status = status.to_string();
    }
}

fn push_job_thinking(ctx: &StudioContext, job_id: &str, text: String) {
    if text.trim().is_empty() {
        return;
    }
    let mut jobs = ctx.jobs.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(job) = jobs.get_mut(job_id) {
        job.thinking.push(text);
    }
}

async fn ensure_session_for_job(
    ctx: &StudioContext,
    job_id: &str,
    requested_session: Option<SessionId>,
    repo_path: PathBuf,
    model: String,
    profile: CapabilityProfile,
) -> Result<SessionId> {
    if let Some(id) = requested_session {
        return Ok(id);
    }
    validate_git_repo_for_agent(&repo_path)?;
    let payload = send_ipc_request(
        &ctx.socket_path,
        &IpcRequest::CreateSession {
            repo_path,
            branch_name: None,
            model,
            profile,
            network_policy: NetworkPolicy::DenyAll,
        },
    )
    .await?;
    match payload {
        IpcPayload::SessionCreated(summary) => {
            let mut jobs = ctx.jobs.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(job) = jobs.get_mut(job_id) {
                job.session_id = Some(summary.session_id);
            }
            Ok(summary.session_id)
        }
        other => Err(anyhow!(
            "Respuesta inesperada de corvusd al crear sesión: {other:?}"
        )),
    }
}

async fn send_session_prompt(
    ctx: &StudioContext,
    session_id: SessionId,
    prompt: String,
    images: Vec<String>,
    enabled_tools: Option<Vec<String>>,
    system_override: Option<String>,
    model_override: Option<String>,
) -> Result<(String, usize, usize, Option<String>)> {
    let req = if images.is_empty()
        && enabled_tools.is_none()
        && system_override.is_none()
        && model_override.is_none()
    {
        IpcRequest::SendPrompt { session_id, prompt }
    } else {
        IpcRequest::SendPromptAdvanced {
            session_id,
            prompt,
            images,
            enabled_tools,
            system_override,
            model_override,
        }
    };
    let payload = match send_ipc_request(&ctx.socket_path, &req).await {
        Ok(payload) => payload,
        Err(err) => {
            let detail = format!("{err:#}");
            if detail.contains("unknown variant") && detail.contains("send_prompt_advanced") {
                return Err(anyhow!(
                    "El daemon corvusd en ejecución pertenece a una versión anterior sin soporte para 'send_prompt_advanced'. Reinícialo con `corvus daemon stop && corvus daemon start` o desde el panel Daemon."
                ));
            }
            return Err(err);
        }
    };
    match payload {
        IpcPayload::PromptCompleted {
            response,
            iterations,
            total_tokens,
            tripped_breaker,
            ..
        } => Ok((response, iterations, total_tokens, tripped_breaker)),
        other => Err(anyhow!(
            "Respuesta inesperada de corvusd en SendPrompt: {other:?}"
        )),
    }
}

fn intersect_readonly_tools(enabled_tools: &Option<Vec<String>>) -> Vec<String> {
    let readonly = ["read_file", "list_files", "git_diff"];
    match enabled_tools {
        None => readonly.iter().map(|s| (*s).to_string()).collect(),
        Some(list) => {
            let set: HashSet<&str> = list.iter().map(String::as_str).collect();
            readonly
                .iter()
                .filter(|t| set.contains(**t))
                .map(|s| (*s).to_string())
                .collect()
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_async_chat_prompt(
    ctx: Arc<StudioContext>,
    job_id: &str,
    requested_session: Option<SessionId>,
    repo_path: PathBuf,
    model: String,
    requested_model: Option<String>,
    profile: CapabilityProfile,
    prompt: String,
    images: Vec<String>,
    enabled_tools: Option<Vec<String>>,
    agent_mode: String,
) -> Result<PromptJobOutcome> {
    if ctx.auto_start_daemon {
        ensure_corvusd_running(&ctx.socket_path).await?;
    }

    if let Some(cli_id) = model.strip_prefix("cli:") {
        let preset: ByoaPreset = cli_id.parse()?;
        let session_id = ensure_session_for_job(
            &ctx,
            job_id,
            requested_session,
            repo_path,
            model.clone(),
            profile,
        )
        .await?;
        let step_title = format!("CLI OAuth · {cli_id}");
        set_job_phase(
            &ctx,
            job_id,
            format!("Ejecutando CLI oficial ({cli_id}) en worktree aislado…"),
        );
        push_job_step(
            &ctx,
            job_id,
            JobTraceStep {
                kind: "phase".to_string(),
                title: step_title.clone(),
                detail: "Ejecución PTY + bwrap con sesión local".to_string(),
                status: "running".to_string(),
            },
        );
        let payload = send_ipc_request(
            &ctx.socket_path,
            &IpcRequest::ByoaRun {
                session_id,
                preset,
                prompt,
                timeout_secs: Some(300),
            },
        )
        .await?;
        let IpcPayload::ByoaCompleted(res) = payload else {
            bail!("Respuesta inesperada de corvusd en ByoaRun: {payload:?}");
        };
        complete_job_step(
            &ctx,
            job_id,
            &step_title,
            if res.exit_code == 0 { "done" } else { "error" },
        );
        let response = if res.output.trim().is_empty() {
            format!(
                "Ejecución de CLI `{}` finalizada con código {} ({} ms).",
                res.preset, res.exit_code, res.duration_ms
            )
        } else {
            res.output
        };
        return Ok(PromptJobOutcome {
            session_id: Some(session_id),
            response,
            iterations: 1,
            total_tokens: 0,
            tripped_breaker: None,
        });
    }

    let turn_model_override = if requested_session.is_some() {
        requested_model
    } else {
        None
    };

    if agent_mode == "multi_fanout" {
        validate_git_repo_for_agent(&repo_path)?;
        set_job_phase(
            &ctx,
            job_id,
            "Multiagente Paralelo · Fan-Out en worktrees (2 candidatos)…",
        );
        push_job_step(
            &ctx,
            job_id,
            JobTraceStep {
                kind: "phase".to_string(),
                title: "Fan-Out Paralelo".to_string(),
                detail: format!("Ejecutando agente-a y agente-b con modelo {model}"),
                status: "running".to_string(),
            },
        );
        let payload = send_ipc_request(
            &ctx.socket_path,
            &IpcRequest::FanOutRun {
                spec: Box::new(FanOutSpec {
                    repo_path,
                    prompt,
                    candidates: vec![
                        FanOutCandidateSpec {
                            label: "agente-a".to_string(),
                            model: model.clone(),
                            profile,
                            byoa_preset: None,
                        },
                        FanOutCandidateSpec {
                            label: "agente-b".to_string(),
                            model,
                            profile,
                            byoa_preset: None,
                        },
                    ],
                    network_policy: NetworkPolicy::DenyAll,
                    verify_command: None,
                    cleanup_worktrees: true,
                }),
            },
        )
        .await?;

        let IpcPayload::FanOutCompleted(report) = payload else {
            bail!("Respuesta inesperada de corvusd en FanOutRun: {payload:?}");
        };
        complete_job_step(&ctx, job_id, "Fan-Out Paralelo", "done");

        let mut total_tokens = 0usize;
        let mut lines = vec![format!(
            "**Multiagente Paralelo (Fan-Out)** — Ganador seleccionado: `{}`\n",
            report.winner_label.as_deref().unwrap_or("ninguno")
        )];
        for cand in &report.candidates {
            total_tokens = total_tokens.saturating_add(cand.total_tokens);
            let status = if cand.success { "done" } else { "error" };
            push_job_step(
                &ctx,
                job_id,
                JobTraceStep {
                    kind: "phase".to_string(),
                    title: format!("Candidato `{}`", cand.label),
                    detail: format!(
                        "score={} · {} archivos · {} tokens",
                        cand.score,
                        cand.diff.files.len(),
                        cand.total_tokens
                    ),
                    status: status.to_string(),
                },
            );
            push_job_thinking(
                &ctx,
                job_id,
                format!(
                    "Candidato `{}` ({}): {}",
                    cand.label, cand.backend, cand.final_response
                ),
            );
            lines.push(format!(
                "### Candidato `{}` (score `{}`, {} tok)\n{}",
                cand.label, cand.score, cand.total_tokens, cand.final_response
            ));
        }

        return Ok(PromptJobOutcome {
            session_id: requested_session,
            response: lines.join("\n\n"),
            iterations: report.candidates.len(),
            total_tokens,
            tripped_breaker: None,
        });
    }

    let session_id =
        ensure_session_for_job(&ctx, job_id, requested_session, repo_path, model, profile).await?;

    if agent_mode == "multi_collab" {
        let ro_tools = intersect_readonly_tools(&enabled_tools);
        let mut total_iter = 0usize;
        let mut total_tok = 0usize;

        // Fase 1: Planificador (Solo lectura)
        set_job_phase(&ctx, job_id, "Agente 1/3 · Planificador (Solo lectura)…");
        let (plan_resp, i1, t1, tb1) = send_session_prompt(
            &ctx,
            session_id,
            format!("Analiza la petición y traza un plan breve de máximo 5 puntos sin modificar archivos:\n\n{prompt}"),
            images.clone(),
            Some(ro_tools.clone()),
            Some("Eres el Agente Planificador de Corvus (solo lectura). Inspecciona lo mínimo necesario y devuelve un plan técnico conciso de máximo 5 puntos.".to_string()),
            turn_model_override.clone(),
        )
        .await?;
        total_iter = total_iter.saturating_add(i1);
        total_tok = total_tok.saturating_add(t1);
        push_job_step(
            &ctx,
            job_id,
            JobTraceStep {
                kind: "phase".to_string(),
                title: "Agente 1/3 · Planificador".to_string(),
                detail: format!("{i1} iter · {t1} tok"),
                status: "done".to_string(),
            },
        );
        push_job_thinking(&ctx, job_id, format!("Planificador:\n{plan_resp}"));
        if tb1.is_some() {
            return Ok(PromptJobOutcome {
                session_id: Some(session_id),
                response: plan_resp,
                iterations: total_iter,
                total_tokens: total_tok,
                tripped_breaker: tb1,
            });
        }

        // Fase 2: Implementador
        set_job_phase(&ctx, job_id, "Agente 2/3 · Implementador…");
        let (exec_resp, i2, t2, tb2) = send_session_prompt(
            &ctx,
            session_id,
            format!("Ejecuta los cambios mínimos y necesarios según este plan:\n\n{plan_resp}\n\nObjetivo original:\n{prompt}"),
            images,
            enabled_tools,
            Some("Eres el Agente Implementador de Corvus. Ejecuta únicamente los cambios necesarios con las herramientas permitidas, verifica el resultado y nunca afirmes cambios que no hayas aplicado.".to_string()),
            turn_model_override.clone(),
        )
        .await?;
        total_iter = total_iter.saturating_add(i2);
        total_tok = total_tok.saturating_add(t2);
        push_job_step(
            &ctx,
            job_id,
            JobTraceStep {
                kind: "phase".to_string(),
                title: "Agente 2/3 · Implementador".to_string(),
                detail: format!("{i2} iter · {t2} tok"),
                status: "done".to_string(),
            },
        );
        push_job_thinking(&ctx, job_id, format!("Implementador:\n{exec_resp}"));
        if tb2.is_some() {
            return Ok(PromptJobOutcome {
                session_id: Some(session_id),
                response: exec_resp,
                iterations: total_iter,
                total_tokens: total_tok,
                tripped_breaker: tb2,
            });
        }

        // Fase 3: Revisor QA (Solo lectura)
        set_job_phase(&ctx, job_id, "Agente 3/3 · Revisor QA (Solo lectura)…");
        let (qa_resp, i3, t3, tb3) = send_session_prompt(
            &ctx,
            session_id,
            format!("Verifica brevemente el resultado frente al objetivo y redacta una respuesta final concisa y honesta en español para el usuario.\n\nResultado Implementador:\n{exec_resp}\n\nObjetivo:\n{prompt}"),
            Vec::new(),
            Some(ro_tools),
            Some("Eres el Agente Revisor QA de Corvus (solo lectura). Verifica brevemente el resultado frente al objetivo y redacta una respuesta final clara y honesta en español para el usuario.".to_string()),
            turn_model_override,
        )
        .await?;
        total_iter = total_iter.saturating_add(i3);
        total_tok = total_tok.saturating_add(t3);
        push_job_step(
            &ctx,
            job_id,
            JobTraceStep {
                kind: "phase".to_string(),
                title: "Agente 3/3 · Revisor QA".to_string(),
                detail: format!("{i3} iter · {t3} tok"),
                status: "done".to_string(),
            },
        );

        return Ok(PromptJobOutcome {
            session_id: Some(session_id),
            response: qa_resp,
            iterations: total_iter,
            total_tokens: total_tok,
            tripped_breaker: tb3,
        });
    }

    set_job_phase(&ctx, job_id, "Ejecutando agente Corvus…");
    let (response, iterations, total_tokens, tripped_breaker) = send_session_prompt(
        &ctx,
        session_id,
        prompt,
        images,
        enabled_tools,
        None,
        turn_model_override,
    )
    .await?;
    Ok(PromptJobOutcome {
        session_id: Some(session_id),
        response,
        iterations,
        total_tokens,
        tripped_breaker,
    })
}

fn finalize_matching_tool_step(steps: &mut [JobTraceStep], tool_name: &str, new_status: &str) {
    let target_title = format!("Tool → {tool_name}");
    if let Some(step) = steps
        .iter_mut()
        .rev()
        .find(|s| s.kind == "tool" && s.status == "running" && s.title == target_title)
    {
        step.status = new_status.to_string();
    }
}

fn close_dangling_running_steps(steps: &mut [JobTraceStep], status: JobStatus) {
    if status == JobStatus::Running {
        return;
    }
    let terminal_status = match status {
        JobStatus::Done => "done",
        JobStatus::Error | JobStatus::Running => "error",
    };
    for step in steps {
        if step.status == "running" {
            step.status = terminal_status.to_string();
        }
    }
}

fn reconcile_job_trace_from_events(
    events: Vec<corvus_core::AgentEventEnvelope>,
    started_at_utc: chrono::DateTime<chrono::Utc>,
    existing_steps: Vec<JobTraceStep>,
    existing_thinking: Vec<String>,
    status: JobStatus,
) -> (Vec<JobTraceStep>, Vec<String>) {
    let mut event_steps = Vec::new();
    let mut event_thoughts = Vec::new();
    for env in events {
        if env.timestamp < started_at_utc {
            continue;
        }
        match env.event {
            AgentEvent::MemoryRetrieved { nodes_count, .. } => {
                event_steps.push(JobTraceStep {
                    kind: "memory".to_string(),
                    title: "Memoria recuperada".to_string(),
                    detail: format!("{nodes_count} nodos del Context Graph"),
                    status: "done".to_string(),
                });
            }
            AgentEvent::LlmTurnStarted {
                iteration,
                model,
                estimated_tokens,
            } => {
                event_steps.push(JobTraceStep {
                    kind: "llm".to_string(),
                    title: format!("Turno LLM #{iteration}"),
                    detail: format!("{model} (~{estimated_tokens} tok)"),
                    status: "done".to_string(),
                });
            }
            AgentEvent::AgentThinking { iteration, content } => {
                event_thoughts.push(format!("[Turno #{iteration}] {content}"));
            }
            AgentEvent::ToolCallRequested {
                tool_name,
                arguments_preview,
            } => {
                event_steps.push(JobTraceStep {
                    kind: "tool".to_string(),
                    title: format!("Tool → {tool_name}"),
                    detail: arguments_preview,
                    status: "running".to_string(),
                });
            }
            AgentEvent::ToolCallCompleted {
                tool_name,
                success,
                output_preview,
            } => {
                finalize_matching_tool_step(
                    &mut event_steps,
                    &tool_name,
                    if success { "done" } else { "error" },
                );
                event_steps.push(JobTraceStep {
                    kind: "tool".to_string(),
                    title: format!("Tool ← {tool_name}"),
                    detail: output_preview,
                    status: if success { "done" } else { "error" }.to_string(),
                });
            }
            AgentEvent::ToolCallBlocked { tool_name, reason } => {
                finalize_matching_tool_step(&mut event_steps, &tool_name, "warn");
                event_steps.push(JobTraceStep {
                    kind: "policy".to_string(),
                    title: format!("Tool bloqueada: {tool_name}"),
                    detail: reason,
                    status: "warn".to_string(),
                });
            }
            AgentEvent::CheckpointCreated {
                checkpoint_id,
                label,
                ..
            } => {
                event_steps.push(JobTraceStep {
                    kind: "checkpoint".to_string(),
                    title: format!("Checkpoint {checkpoint_id}"),
                    detail: label,
                    status: "done".to_string(),
                });
            }
            _ => {}
        }
    }
    event_steps.extend(existing_steps);
    close_dangling_running_steps(&mut event_steps, status);
    event_thoughts.extend(existing_thinking);
    (event_steps, event_thoughts)
}

async fn handle_api_job_status(
    ctx: &StudioContext,
    req: &ParsedHttpRequest,
) -> Result<(u16, &'static str, Vec<u8>)> {
    let job_id = req
        .query
        .get("id")
        .ok_or_else(|| client_error(400, "Parámetro 'id' requerido"))?;

    let mut job_snapshot = {
        let mut jobs = ctx.jobs.lock().unwrap_or_else(|e| e.into_inner());
        let Some(job) = jobs.get_mut(job_id) else {
            return Ok((
                404,
                "application/json; charset=utf-8",
                br#"{"error":"Job no encontrado"}"#.to_vec(),
            ));
        };
        if job.status == JobStatus::Running {
            job.elapsed_ms =
                u64::try_from(job.started_at.elapsed().as_millis()).unwrap_or(u64::MAX);
        }
        job.clone()
    };

    if let Some(sid) = job_snapshot.session_id
        && job_snapshot.agent_mode != "multi_fanout"
        && let Ok(IpcPayload::Events(events)) = send_ipc_request(
            &ctx.socket_path,
            &IpcRequest::GetEvents {
                session_id: sid,
                limit: Some(80),
            },
        )
        .await
    {
        let (steps, thinking) = reconcile_job_trace_from_events(
            events,
            job_snapshot.started_at_utc,
            job_snapshot.steps,
            job_snapshot.thinking,
            job_snapshot.status,
        );
        job_snapshot.steps = steps;
        job_snapshot.thinking = thinking;
    } else {
        close_dangling_running_steps(&mut job_snapshot.steps, job_snapshot.status);
    }

    let body = serde_json::to_vec(&job_snapshot)?;
    Ok((200, "application/json; charset=utf-8", body))
}

fn is_ipc_allowed_remote(req: &IpcRequest) -> bool {
    matches!(
        req,
        IpcRequest::Ping
            | IpcRequest::Health
            | IpcRequest::ListSessions
            | IpcRequest::SendPrompt { .. }
            | IpcRequest::SendPromptAdvanced { .. }
            | IpcRequest::GetEvents { .. }
            | IpcRequest::ListCheckpoints { .. }
            | IpcRequest::GetDiff { .. }
            | IpcRequest::DiffAnnotate { .. }
            | IpcRequest::DiffReviewSend { .. }
            | IpcRequest::MemoryQuery { .. }
            | IpcRequest::MemoryStats { .. }
            | IpcRequest::InboxList { .. }
            | IpcRequest::InboxDecide { .. }
            | IpcRequest::SkillList { .. }
            | IpcRequest::SystemOneStatus
            | IpcRequest::RemoteStatus
            | IpcRequest::AccountsList
            | IpcRequest::ExtensionsList
            | IpcRequest::ConnectorListIssues { .. }
            | IpcRequest::ListChatHistory
            | IpcRequest::GetSessionMessages { .. }
    )
}

async fn handle_api_ipc(
    ctx: &StudioContext,
    req: &ParsedHttpRequest,
) -> Result<(u16, &'static str, Vec<u8>)> {
    if ctx.auto_start_daemon {
        let _ = ensure_corvusd_running(&ctx.socket_path).await;
    }
    let parsed: IpcBridgeRequest = serde_json::from_slice(&req.body)
        .map_err(|err| client_error(400, format!("JSON IPC inválido: {err}")))?;
    if !ctx.is_loopback && !is_ipc_allowed_remote(&parsed.payload) {
        return Ok(json_error_bytes(
            403,
            "Seguridad Zero-Trust: operación IPC bloqueada en acceso remoto",
        ));
    }
    let payload = send_ipc_request(&ctx.socket_path, &parsed.payload).await?;
    Ok((
        200,
        "application/json; charset=utf-8",
        serde_json::to_vec(&payload)?,
    ))
}

async fn handle_api_daemon_ensure(ctx: &StudioContext) -> Result<(u16, &'static str, Vec<u8>)> {
    if let Err(resp) = require_loopback(ctx) {
        return Ok(resp);
    }
    let status = ensure_corvusd_running(&ctx.socket_path).await?;
    let msg = match status {
        DaemonBootStatus::AlreadyRunning => "corvusd ya estaba activo",
        DaemonBootStatus::AutoStarted { .. } => "corvusd iniciado automáticamente",
    };
    Ok((
        200,
        "application/json; charset=utf-8",
        serde_json::to_vec(&serde_json::json!({ "ok": true, "message": msg }))?,
    ))
}

async fn handle_api_daemon_stop(ctx: &StudioContext) -> Result<(u16, &'static str, Vec<u8>)> {
    if let Err(resp) = require_loopback(ctx) {
        return Ok(resp);
    }
    stop_corvusd(&ctx.socket_path).await?;
    Ok((
        200,
        "application/json; charset=utf-8",
        br#"{"ok":true}"#.to_vec(),
    ))
}

fn handle_api_desktop_install(ctx: &StudioContext) -> Result<(u16, &'static str, Vec<u8>)> {
    if !ctx.is_loopback {
        return Ok(json_error_bytes(
            403,
            "Seguridad Zero-Trust: instalar el lanzador de escritorio solo está permitido en sesiones locales",
        ));
    }
    let path = install_desktop_launcher()?;
    Ok((
        200,
        "application/json; charset=utf-8",
        serde_json::to_vec(&serde_json::json!({
            "ok": true,
            "path": path.display().to_string()
        }))?,
    ))
}

async fn handle_api_dialog_open(
    ctx: &StudioContext,
    req: &ParsedHttpRequest,
) -> Result<(u16, &'static str, Vec<u8>)> {
    if !ctx.is_loopback {
        return Ok((
            403,
            "application/json; charset=utf-8",
            r#"{"error":"El diálogo nativo del sistema solo está disponible en sesiones locales"}"#
                .as_bytes()
                .to_vec(),
        ));
    }

    #[derive(Deserialize)]
    struct DialogReq {
        kind: String,
    }
    let parsed: DialogReq = serde_json::from_slice(&req.body)?;
    let initial_dir = ctx
        .workspace_root
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    let is_folder = parsed.kind == "folder";

    let picked = tokio::task::spawn_blocking(move || {
        if is_folder {
            pick_folder_native(Some(&initial_dir))
        } else {
            pick_file_native(Some(&initial_dir))
        }
    })
    .await??;

    if let Some(chosen) = &picked {
        if is_folder && chosen.is_dir() {
            let canon = std::fs::canonicalize(chosen).unwrap_or_else(|_| chosen.clone());
            if is_allowed_workspace_dir(&canon) {
                *ctx.workspace_root.lock().unwrap_or_else(|e| e.into_inner()) = canon;
            }
        } else if !is_folder
            && chosen.is_file()
            && let Some(parent) = chosen.parent().filter(|p| p.is_dir())
        {
            let ws_root = ctx.workspace_root.lock().unwrap_or_else(|e| e.into_inner()).clone();
            let canon_chosen = std::fs::canonicalize(chosen).unwrap_or_else(|_| chosen.clone());
            let canon_ws = std::fs::canonicalize(&ws_root).unwrap_or(ws_root);
            if !canon_chosen.starts_with(&canon_ws) {
                let canon_parent =
                    std::fs::canonicalize(parent).unwrap_or_else(|_| parent.to_path_buf());
                if is_allowed_workspace_dir(&canon_parent) {
                    *ctx.workspace_root.lock().unwrap_or_else(|e| e.into_inner()) = canon_parent;
                }
            }
        }
    }

    Ok((
        200,
        "application/json; charset=utf-8",
        serde_json::to_vec(&serde_json::json!({
            "path": picked.map(|p| p.display().to_string())
        }))?,
    ))
}

fn handle_api_save_settings(
    ctx: &StudioContext,
    req: &ParsedHttpRequest,
) -> Result<(u16, &'static str, Vec<u8>)> {
    let mut updated: DesktopSettings = serde_json::from_slice(&req.body)
        .map_err(|err| client_error(400, format!("Ajustes inválidos: {err}")))?;
    if !ctx.is_loopback {
        // SEC-05: Un cliente remoto no puede sobreescribir binarios ni comandos ejecutables del host Linux.
        let current = ctx.settings.lock().unwrap_or_else(|e| e.into_inner()).clone();
        updated.auto_start_daemon = current.auto_start_daemon;
        updated.appearance.custom_ui_font_path = current.appearance.custom_ui_font_path;
        updated.appearance.custom_mono_font_path = current.appearance.custom_mono_font_path;
        if updated.appearance.ui_font == UiFontPreset::Custom {
            updated.appearance.ui_font = current.appearance.ui_font;
        }
        if updated.appearance.mono_font == MonoFontPreset::Custom {
            updated.appearance.mono_font = current.appearance.mono_font;
        }
        updated.voice.whisper_bin = current.voice.whisper_bin;
        updated.voice.piper_bin = current.voice.piper_bin;
        updated.voice.recorder_bin = current.voice.recorder_bin;
        updated.voice.player_bin = current.voice.player_bin;
        updated.voice.whisper_custom_cmd = current.voice.whisper_custom_cmd;
        updated.voice.whisper_model = current.voice.whisper_model;
        updated.voice.piper_model = current.voice.piper_model;
        if updated.voice.whisper_backend == WhisperBackend::CustomCommand {
            updated.voice.whisper_backend = current.voice.whisper_backend;
        }
    }
    save_settings_to(&ctx.config_path, &updated)?;
    *ctx.settings.lock().unwrap_or_else(|e| e.into_inner()) = updated;
    Ok((
        200,
        "application/json; charset=utf-8",
        br#"{"ok":true}"#.to_vec(),
    ))
}

fn is_forbidden_relative_path(rel: &Path) -> bool {
    for comp in rel.components() {
        let Component::Normal(os_str) = comp else {
            return true;
        };
        let s = os_str.to_string_lossy();
        let lower = s.to_ascii_lowercase();
        if matches!(
            lower.as_str(),
            ".git"
                | ".ssh"
                | ".gnupg"
                | ".aws"
                | ".netrc"
                | "id_rsa"
                | "id_ed25519"
                | ".env"
                | ".corvus-policy.toml"
                | ".gitmodules"
        ) || lower.starts_with(".env.")
        {
            return true;
        }
    }
    if let Some(name) = rel.file_name().and_then(|n| n.to_str()) {
        let lower = name.to_ascii_lowercase();
        if matches!(
            lower.as_str(),
            "corvusd.db" | "graph.db" | "system1.db" | "skills.db" | "remote.db"
        ) || lower.ends_with(".db-wal")
            || lower.ends_with(".db-shm")
            || lower.ends_with(".pem")
            || lower.ends_with(".key")
        {
            return true;
        }
    }
    false
}

fn is_allowed_workspace_dir(canon_dir: &Path) -> bool {
    let s = canon_dir.to_string_lossy();
    let blocked_prefixes = ["/etc", "/proc", "/sys", "/dev", "/boot"];
    if blocked_prefixes
        .iter()
        .any(|p| s.as_ref() == *p || s.starts_with(&format!("{p}/")))
    {
        return false;
    }
    for comp in canon_dir.components() {
        if let Component::Normal(os_str) = comp {
            let part = os_str.to_string_lossy();
            if matches!(part.as_ref(), ".git" | ".ssh" | ".gnupg" | ".aws") {
                return false;
            }
        }
    }
    true
}

fn resolve_safe_workspace_path(
    workspace_root: &Path,
    raw_path: &str,
    must_exist: bool,
) -> Result<PathBuf> {
    let trimmed = raw_path.trim();
    if trimmed.is_empty() || trimmed.contains('\0') {
        bail!("Ruta de archivo inválida o vacía");
    }

    let canon_root = std::fs::canonicalize(workspace_root).with_context(|| {
        format!(
            "La raíz del workspace no existe: {}",
            workspace_root.display()
        )
    })?;

    let candidate_raw = Path::new(trimmed);
    let candidate = if candidate_raw.is_absolute() {
        candidate_raw.to_path_buf()
    } else {
        canon_root.join(candidate_raw)
    };

    if must_exist {
        let canon_target = std::fs::canonicalize(&candidate)
            .with_context(|| format!("No se pudo acceder a '{}'", candidate.display()))?;
        let rel = canon_target.strip_prefix(&canon_root).map_err(|_| {
            anyhow!(
                "Acceso denegado (Zero-Trust): '{}' está fuera del workspace activo",
                candidate.display()
            )
        })?;
        if is_forbidden_relative_path(rel) {
            bail!(
                "Acceso denegado a ruta sensible o protegida '{}'",
                rel.display()
            );
        }
        return Ok(canon_target);
    }

    // Para escritura de archivos nuevos/existentes: verificar que el archivo final (y si es symlink) no escape de `canon_root`.
    if candidate
        .components()
        .any(|c| matches!(c, Component::ParentDir))
    {
        bail!("Seguridad: no se permiten segmentos '..' en rutas de escritura");
    }
    if candidate.exists() || candidate.symlink_metadata().is_ok() {
        let canon_target = std::fs::canonicalize(&candidate).with_context(|| {
            format!(
                "No se pudo verificar el destino de escritura '{}'",
                candidate.display()
            )
        })?;
        let rel = canon_target.strip_prefix(&canon_root).map_err(|_| {
            anyhow!(
                "Acceso denegado: '{}' está fuera del workspace activo",
                candidate.display()
            )
        })?;
        if is_forbidden_relative_path(rel) {
            bail!("Escritura denegada en ruta protegida '{}'", rel.display());
        }
        return Ok(canon_target);
    }

    let mut cur = candidate.as_path();
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    while !cur.exists() {
        let Some(name) = cur.file_name() else {
            bail!(
                "No se encontró directorio ancestro válido para '{}'",
                candidate.display()
            );
        };
        tail.push(name.to_os_string());
        cur = cur
            .parent()
            .ok_or_else(|| anyhow!("Ruta sin directorio padre válido"))?;
    }

    let canon_ancestor = std::fs::canonicalize(cur)?;
    if !canon_ancestor.starts_with(&canon_root) {
        bail!(
            "Acceso denegado: '{}' queda fuera del workspace activo",
            candidate.display()
        );
    }
    let mut final_path = canon_ancestor;
    for part in tail.into_iter().rev() {
        final_path.push(part);
    }
    let rel = final_path.strip_prefix(&canon_root).map_err(|_| {
        anyhow!(
            "Acceso denegado: '{}' queda fuera del workspace activo",
            final_path.display()
        )
    })?;
    if is_forbidden_relative_path(rel) {
        bail!("Escritura denegada en ruta protegida '{}'", rel.display());
    }
    Ok(final_path)
}

fn handle_api_fs_tree(
    ctx: &StudioContext,
    req: &ParsedHttpRequest,
) -> Result<(u16, &'static str, Vec<u8>)> {
    let ws_root = ctx.workspace_root.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let canon_root = std::fs::canonicalize(&ws_root).unwrap_or(ws_root);
    let target_dir = match req.query.get("path").map(String::as_str).map(str::trim) {
        Some(raw) if !raw.is_empty() => {
            if Path::new(raw) == canon_root {
                canon_root.clone()
            } else {
                let canon_req = resolve_safe_workspace_path(&canon_root, raw, true)?;
                if canon_req == canon_root {
                    canon_root.clone()
                } else {
                    canon_req
                }
            }
        }
        _ => canon_root.clone(),
    };
    if !target_dir.is_dir() {
        return Err(anyhow!(
            "El directorio '{}' no existe",
            target_dir.display()
        ));
    }
    let tree = list_direct_children(&target_dir, 240)?;
    let body = serde_json::to_vec(&serde_json::json!({
        "workspace_root": canon_root.display().to_string(),
        "file_tree": tree
    }))?;
    Ok((200, "application/json; charset=utf-8", body))
}

fn handle_api_fs_children(
    ctx: &StudioContext,
    req: &ParsedHttpRequest,
) -> Result<(u16, &'static str, Vec<u8>)> {
    let ws_root = ctx.workspace_root.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let canon_root = std::fs::canonicalize(&ws_root).unwrap_or(ws_root);
    let raw = req
        .query
        .get("path")
        .map(String::as_str)
        .map(str::trim)
        .unwrap_or("");
    let target_dir = if raw.is_empty() || Path::new(raw) == canon_root {
        canon_root.clone()
    } else {
        let p = Path::new(raw);
        if p.components().any(|c| matches!(c, Component::ParentDir)) {
            bail!("Seguridad Zero-Trust: no se permite subir de directorio ('..')");
        }
        resolve_safe_workspace_path(&canon_root, raw, true)?
    };
    if !target_dir.is_dir() {
        bail!("La ruta '{}' no es un directorio", target_dir.display());
    }
    let children = list_direct_children(&target_dir, 240)?;
    let body = serde_json::to_vec(&serde_json::json!({
        "path": target_dir.display().to_string(),
        "children": children
    }))?;
    Ok((200, "application/json; charset=utf-8", body))
}

fn handle_api_workspace_open(
    ctx: &StudioContext,
    req: &ParsedHttpRequest,
) -> Result<(u16, &'static str, Vec<u8>)> {
    if !ctx.is_loopback {
        return Ok((
            403,
            "application/json; charset=utf-8",
            r#"{"error":"Cambiar la carpeta raíz del workspace solo está permitido en sesiones locales"}"#
                .as_bytes()
                .to_vec(),
        ));
    }
    #[derive(Deserialize)]
    struct OpenWsReq {
        path: String,
    }
    let parsed: OpenWsReq = serde_json::from_slice(&req.body)?;
    let canon = std::fs::canonicalize(parsed.path.trim())
        .with_context(|| format!("El directorio '{}' no existe", parsed.path.trim()))?;
    if !canon.is_dir() {
        bail!("La ruta '{}' no es un directorio", canon.display());
    }
    if !is_allowed_workspace_dir(&canon) {
        bail!("Directorio restringido por política de seguridad");
    }
    *ctx.workspace_root.lock().unwrap_or_else(|e| e.into_inner()) = canon.clone();
    let tree = list_direct_children(&canon, 240)?;
    let workspace_is_git = is_inside_git_repo(&canon);
    let (git_branch, git_remote_slug) = inspect_git_branch_and_remote(&canon);
    let git_subrepos = if workspace_is_git {
        Vec::new()
    } else {
        detect_git_subrepos(&canon)
    };
    Ok((
        200,
        "application/json; charset=utf-8",
        serde_json::to_vec(&serde_json::json!({
            "ok": true,
            "workspace_root": canon.display().to_string(),
            "workspace_is_git": workspace_is_git,
            "git_branch": git_branch,
            "git_remote_slug": git_remote_slug,
            "git_subrepos": git_subrepos,
            "file_tree": tree
        }))?,
    ))
}

fn handle_api_workspace_init_git(ctx: &StudioContext) -> Result<(u16, &'static str, Vec<u8>)> {
    if !ctx.is_loopback {
        return Ok(json_error_bytes(
            403,
            "Inicializar Git en el workspace solo está permitido en sesiones locales",
        ));
    }
    let ws_root = ctx.workspace_root.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let canon = std::fs::canonicalize(&ws_root)
        .with_context(|| format!("El workspace '{}' no existe", ws_root.display()))?;
    if !canon.is_dir() || !is_allowed_workspace_dir(&canon) {
        bail!("Directorio de workspace no permitido para inicializar Git");
    }
    if is_inside_git_repo(&canon) {
        let (git_branch, git_remote_slug) = inspect_git_branch_and_remote(&canon);
        return Ok((
            200,
            "application/json; charset=utf-8",
            serde_json::to_vec(&serde_json::json!({
                "ok": true,
                "already_git": true,
                "workspace_root": canon.display().to_string(),
                "workspace_is_git": true,
                "git_branch": git_branch,
                "git_remote_slug": git_remote_slug,
            }))?,
        ));
    }

    run_git_checked(&canon, &["init"])?;
    ensure_studio_git_identity(&canon)?;

    // Zero-Trust: solo añadimos la política por defecto si la creamos nosotros; nunca `git add -A` automático sobre carpetas desconocidas.
    let policy_path = canon.join(".corvus-policy.toml");
    if !policy_path.exists() {
        let serialized_policy = toml::to_string_pretty(&corvus_core::ProjectPolicy::default())
            .context("Error serializando política Zero-Trust")?;
        let policy_content =
            format!("# Política Zero-Trust del proyecto Corvus\n{serialized_policy}");
        std::fs::write(&policy_path, policy_content)
            .with_context(|| format!("No se pudo escribir {}", policy_path.display()))?;
        run_git_checked(&canon, &["add", ".corvus-policy.toml"])?;
    }
    run_git_checked(
        &canon,
        &[
            "commit",
            "--no-verify",
            "--allow-empty",
            "-m",
            "chore: inicializar workspace corvus",
        ],
    )?;

    let (git_branch, git_remote_slug) = inspect_git_branch_and_remote(&canon);
    Ok((
        200,
        "application/json; charset=utf-8",
        serde_json::to_vec(&serde_json::json!({
            "ok": true,
            "already_git": false,
            "workspace_root": canon.display().to_string(),
            "workspace_is_git": true,
            "git_branch": git_branch,
            "git_remote_slug": git_remote_slug,
        }))?,
    ))
}

async fn handle_api_git_commit(
    ctx: &StudioContext,
    req: &ParsedHttpRequest,
) -> Result<(u16, &'static str, Vec<u8>)> {
    #[derive(Deserialize)]
    struct GitCommitReq {
        session_id: Option<SessionId>,
        message: String,
        #[serde(default = "default_true_opt")]
        stage_all: bool,
    }
    const fn default_true_opt() -> bool {
        true
    }

    let parsed: GitCommitReq =
        serde_json::from_slice(&req.body).context("Petición /api/git/commit inválida")?;
    let message = parsed.message.trim();
    if message.is_empty() {
        return Err(client_error(400, "El mensaje de commit no puede estar vacío"));
    }
    if message.len() > 4096 {
        return Err(client_error(
            400,
            "El mensaje de commit supera el límite de 4096 caracteres",
        ));
    }

    let target_dir = if let Some(sid) = parsed.session_id {
        let IpcPayload::Sessions(sessions) =
            send_ipc_request(&ctx.socket_path, &IpcRequest::ListSessions).await?
        else {
            bail!("Respuesta inesperada de corvusd al consultar sesiones");
        };
        let summary = sessions
            .into_iter()
            .find(|s| s.session_id == sid)
            .ok_or_else(|| anyhow!("Sesión activa no encontrada para commit en worktree"))?;
        summary.worktree_path
    } else {
        if !ctx.is_loopback {
            return Ok(json_error_bytes(
                403,
                "Commits directos fuera de una sesión requieren acceso local",
            ));
        }
        ctx.workspace_root.lock().unwrap_or_else(|e| e.into_inner()).clone()
    };

    if !target_dir.is_dir() || !is_inside_git_repo(&target_dir) {
        bail!(
            "El directorio '{}' no es un repositorio o worktree Git válido",
            target_dir.display()
        );
    }

    ensure_studio_git_identity(&target_dir)?;
    if parsed.stage_all {
        run_git_checked(&target_dir, &["add", "-A"])?;
    }

    let has_staged = hardened_git_command(&target_dir)
        .args(["diff", "--cached", "--quiet"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .context("Error comprobando cambios preparados en Git")?;
    if has_staged.success() {
        bail!("No hay cambios preparados para confirmar commit local");
    }

    // Zero-Trust: commit estrictamente local, nunca `git push` automático.
    run_git_checked(&target_dir, &["commit", "--no-verify", "-m", message])?;
    let commit_hash =
        run_git_capture(&target_dir, &["rev-parse", "--short", "HEAD"]).unwrap_or_default();
    let (branch, _) = inspect_git_branch_and_remote(&target_dir);

    Ok((
        200,
        "application/json; charset=utf-8",
        serde_json::to_vec(&serde_json::json!({
            "ok": true,
            "commit_hash": commit_hash,
            "branch": branch,
            "message": message,
        }))?,
    ))
}

fn handle_api_fs_read(
    ctx: &StudioContext,
    req: &ParsedHttpRequest,
) -> Result<(u16, &'static str, Vec<u8>)> {
    let raw_path = req
        .query
        .get("path")
        .ok_or_else(|| client_error(400, "Parámetro 'path' requerido"))?;
    let ws_root = ctx.workspace_root.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let path = resolve_safe_workspace_path(&ws_root, raw_path, true)?;
    let meta = std::fs::metadata(&path)?;
    if !meta.is_file() {
        bail!("La ruta '{}' no es un archivo regular", path.display());
    }
    if meta.len() > MAX_WEB_FILE_BYTES {
        bail!(
            "El archivo supera el límite de {} bytes",
            MAX_WEB_FILE_BYTES
        );
    }
    let content = std::fs::read_to_string(&path)
        .with_context(|| format!("No se pudo leer '{}'", path.display()))?;
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("archivo")
        .to_string();
    let language = EditorLanguage::from_path(&path).label().to_string();
    let resp = FileReadResponse {
        name,
        path: path.display().to_string(),
        language,
        content,
    };
    Ok((
        200,
        "application/json; charset=utf-8",
        serde_json::to_vec(&resp)?,
    ))
}

fn handle_api_fs_write(
    ctx: &StudioContext,
    req: &ParsedHttpRequest,
) -> Result<(u16, &'static str, Vec<u8>)> {
    let payload: FileWriteRequest = serde_json::from_slice(&req.body)?;
    if payload.content.len() as u64 > MAX_WEB_FILE_BYTES {
        bail!(
            "El contenido supera el límite de {} bytes",
            MAX_WEB_FILE_BYTES
        );
    }
    let ws_root = ctx.workspace_root.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let path = resolve_safe_workspace_path(&ws_root, &payload.path, false)?;
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&path, payload.content.as_bytes())
        .with_context(|| format!("No se pudo escribir en '{}'", path.display()))?;
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("archivo")
        .to_string();
    Ok((
        200,
        "application/json; charset=utf-8",
        serde_json::to_vec(&serde_json::json!({
            "ok": true,
            "name": name,
            "path": path.display().to_string()
        }))?,
    ))
}

async fn handle_api_workspace_create(
    ctx: &StudioContext,
    req: &ParsedHttpRequest,
) -> Result<(u16, &'static str, Vec<u8>)> {
    if !ctx.is_loopback {
        return Ok(json_error_bytes(
            403,
            "Seguridad Zero-Trust: crear nuevos workspaces solo está permitido en sesiones locales",
        ));
    }
    #[derive(Deserialize)]
    struct CreateWsReq {
        parent_dir: String,
        name: String,
        init_git: bool,
        write_policy: bool,
    }
    let parsed: CreateWsReq = serde_json::from_slice(&req.body)?;
    let raw_parent = parsed.parent_dir.trim();
    if raw_parent.is_empty() {
        return Ok(json_error_bytes(
            400,
            "El directorio padre del workspace no puede estar vacío",
        ));
    }
    let canon_parent = std::fs::canonicalize(raw_parent)
        .with_context(|| format!("El directorio padre '{raw_parent}' no existe"))?;
    if !canon_parent.is_dir() {
        bail!(
            "La ruta padre '{}' no es un directorio",
            canon_parent.display()
        );
    }
    if !is_allowed_workspace_dir(&canon_parent) {
        return Ok(json_error_bytes(
            403,
            "Directorio padre restringido por política de seguridad",
        ));
    }
    let ws_path = create_workspace(&NewWorkspaceSpec {
        parent_dir: canon_parent,
        name: parsed.name,
        init_git: parsed.init_git,
        write_policy: parsed.write_policy,
    })?;
    let canon_ws = std::fs::canonicalize(&ws_path).unwrap_or(ws_path);
    *ctx.workspace_root.lock().unwrap_or_else(|e| e.into_inner()) = canon_ws.clone();

    let model = ctx
        .settings
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .default_model
        .clone();
    let _ = send_ipc_request(
        &ctx.socket_path,
        &IpcRequest::CreateSession {
            repo_path: canon_ws.clone(),
            branch_name: None,
            model,
            profile: CapabilityProfile::default(),
            network_policy: NetworkPolicy::DenyAll,
        },
    )
    .await;

    Ok((
        200,
        "application/json; charset=utf-8",
        serde_json::to_vec(&serde_json::json!({
            "ok": true,
            "workspace_root": canon_ws.display().to_string()
        }))?,
    ))
}

fn handle_api_voice_probe(ctx: &StudioContext) -> Result<(u16, &'static str, Vec<u8>)> {
    let voice: VoiceSettings = ctx.settings.lock().unwrap_or_else(|e| e.into_inner()).voice.clone();
    let diag = probe_voice_environment(&voice);
    Ok((
        200,
        "application/json; charset=utf-8",
        serde_json::to_vec(&diag)?,
    ))
}

fn handle_api_voice_record_start(ctx: &StudioContext) -> Result<(u16, &'static str, Vec<u8>)> {
    let voice = ctx.settings.lock().unwrap_or_else(|e| e.into_inner()).voice.clone();
    let mut guard = ctx.active_recording.lock().unwrap_or_else(|e| e.into_inner());
    if guard.is_none() {
        let wav_path = next_web_temp_wav("corvus-studio-rec");
        *guard = Some(ActiveRecording::start_recording(&voice, wav_path)?);
    }
    Ok((
        200,
        "application/json; charset=utf-8",
        br#"{"ok":true}"#.to_vec(),
    ))
}

async fn handle_api_voice_record_stop(ctx: &StudioContext) -> Result<(u16, &'static str, Vec<u8>)> {
    let rec = ctx
        .active_recording
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take()
        .ok_or_else(|| anyhow!("No había grabación activa en el servidor"))?;
    let voice = ctx.settings.lock().unwrap_or_else(|e| e.into_inner()).voice.clone();
    let text = tokio::task::spawn_blocking(move || -> Result<String> {
        let wav_path = rec.stop()?;
        let out = transcribe_wav(&wav_path, &voice);
        let _ = std::fs::remove_file(&wav_path);
        out
    })
    .await??;

    Ok((
        200,
        "application/json; charset=utf-8",
        serde_json::to_vec(&serde_json::json!({ "text": text }))?,
    ))
}

async fn handle_api_voice_stt(
    ctx: &StudioContext,
    req: &ParsedHttpRequest,
) -> Result<(u16, &'static str, Vec<u8>)> {
    if req.body.is_empty() {
        return Err(anyhow!("Audio WAV vacío"));
    }
    let voice = ctx.settings.lock().unwrap_or_else(|e| e.into_inner()).voice.clone();
    let wav_bytes = req.body.clone();
    let text = tokio::task::spawn_blocking(move || -> Result<String> {
        let tmp_wav = next_web_temp_wav("corvus-remote-stt");
        let _guard = TempFileGuard(tmp_wav.clone());
        std::fs::write(&tmp_wav, &wav_bytes)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&tmp_wav, std::fs::Permissions::from_mode(0o600));
        }
        transcribe_wav(&tmp_wav, &voice)
    })
    .await??;

    Ok((
        200,
        "application/json; charset=utf-8",
        serde_json::to_vec(&serde_json::json!({ "text": text }))?,
    ))
}

async fn handle_api_voice_tts(
    ctx: &StudioContext,
    req: &ParsedHttpRequest,
) -> Result<(u16, &'static str, Vec<u8>)> {
    let parsed: TtsRequest = serde_json::from_slice(&req.body)?;
    let voice = ctx.settings.lock().unwrap_or_else(|e| e.into_inner()).voice.clone();
    let wav_bytes = tokio::task::spawn_blocking(move || -> Result<Vec<u8>> {
        let wav_path = next_web_temp_wav("corvus-studio-tts");
        let _guard = TempFileGuard(wav_path.clone());
        synthesize_with_piper(&parsed.text, &voice, &wav_path)?;
        Ok(std::fs::read(&wav_path)?)
    })
    .await??;

    Ok((200, "audio/wav", wav_bytes))
}

#[derive(Debug, Deserialize)]
struct TerminalSpawnRequest {
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default = "default_term_cols")]
    cols: u16,
    #[serde(default = "default_term_rows")]
    rows: u16,
}

const fn default_term_cols() -> u16 {
    100
}

const fn default_term_rows() -> u16 {
    28
}

#[derive(Debug, Deserialize)]
struct TerminalInputRequest {
    id: u64,
    data: String,
}

#[derive(Debug, Deserialize)]
struct TerminalResizeRequest {
    id: u64,
    cols: u16,
    rows: u16,
}

#[derive(Debug, Deserialize)]
struct TerminalCloseRequest {
    id: u64,
}

#[derive(Debug, Deserialize)]
struct SystemOpenUrlRequest {
    url: String,
}

fn require_loopback(ctx: &StudioContext) -> Result<(), (u16, &'static str, Vec<u8>)> {
    if ctx.is_loopback {
        Ok(())
    } else {
        Err(json_error_bytes(
            403,
            "Seguridad Zero-Trust: acción restringida exclusivamente al host local (loopback).",
        ))
    }
}

fn handle_api_terminal_list(ctx: &StudioContext) -> Result<(u16, &'static str, Vec<u8>)> {
    if let Err(resp) = require_loopback(ctx) {
        return Ok(resp);
    }
    let shell = crate::terminal::resolve_default_shell();
    let terminals = ctx.terminals.list();
    json_ok_bytes(&serde_json::json!({
        "shell": shell,
        "terminals": terminals,
    }))
}

fn handle_api_terminal_spawn(
    ctx: &StudioContext,
    req: &ParsedHttpRequest,
) -> Result<(u16, &'static str, Vec<u8>)> {
    if let Err(resp) = require_loopback(ctx) {
        return Ok(resp);
    }
    let parsed: TerminalSpawnRequest = if req.body.is_empty() {
        TerminalSpawnRequest {
            cwd: None,
            cols: default_term_cols(),
            rows: default_term_rows(),
        }
    } else {
        match serde_json::from_slice(&req.body) {
            Ok(v) => v,
            Err(err) => return Ok(json_error_bytes(400, &format!("JSON inválido: {err}"))),
        }
    };

    let ws_root = ctx.workspace_root.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let cwd = if let Some(raw_cwd) = parsed
        .cwd
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        match resolve_safe_workspace_path(&ws_root, raw_cwd, true) {
            Ok(p) if p.is_dir() => p,
            Ok(_) => {
                return Ok(json_error_bytes(
                    400,
                    "La ruta 'cwd' de terminal debe ser un directorio dentro del workspace",
                ));
            }
            Err(err) => {
                return Ok(json_error_bytes(403, &err.to_string()));
            }
        }
    } else {
        ws_root
    };

    match ctx.terminals.spawn(cwd, parsed.cols, parsed.rows) {
        Ok(terminal) => json_ok_bytes(&serde_json::json!({ "terminal": terminal })),
        Err(err) => Ok(json_error_bytes(400, &err.to_string())),
    }
}

fn handle_api_terminal_poll(
    ctx: &StudioContext,
    req: &ParsedHttpRequest,
) -> Result<(u16, &'static str, Vec<u8>)> {
    if let Err(resp) = require_loopback(ctx) {
        return Ok(resp);
    }
    let Some(id) = req.query.get("id").and_then(|v| v.parse::<u64>().ok()) else {
        return Ok(json_error_bytes(400, "Parámetro 'id' de terminal inválido"));
    };
    let cursor = req
        .query
        .get("cursor")
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(0);
    match ctx.terminals.poll(id, cursor) {
        Ok(polled) => json_ok_bytes(&polled),
        Err(err) => Ok(json_error_bytes(404, &err.to_string())),
    }
}

fn handle_api_terminal_input(
    ctx: &StudioContext,
    req: &ParsedHttpRequest,
) -> Result<(u16, &'static str, Vec<u8>)> {
    if let Err(resp) = require_loopback(ctx) {
        return Ok(resp);
    }
    let parsed: TerminalInputRequest = match serde_json::from_slice(&req.body) {
        Ok(v) => v,
        Err(err) => return Ok(json_error_bytes(400, &format!("JSON inválido: {err}"))),
    };
    match ctx.terminals.write_input(parsed.id, &parsed.data) {
        Ok(()) => json_ok_bytes(&serde_json::json!({ "ok": true })),
        Err(err) => Ok(json_error_bytes(400, &err.to_string())),
    }
}

fn handle_api_terminal_resize(
    ctx: &StudioContext,
    req: &ParsedHttpRequest,
) -> Result<(u16, &'static str, Vec<u8>)> {
    if let Err(resp) = require_loopback(ctx) {
        return Ok(resp);
    }
    let parsed: TerminalResizeRequest = match serde_json::from_slice(&req.body) {
        Ok(v) => v,
        Err(err) => return Ok(json_error_bytes(400, &format!("JSON inválido: {err}"))),
    };
    match ctx.terminals.resize(parsed.id, parsed.cols, parsed.rows) {
        Ok(()) => json_ok_bytes(&serde_json::json!({ "ok": true })),
        Err(err) => Ok(json_error_bytes(400, &err.to_string())),
    }
}

fn handle_api_terminal_close(
    ctx: &StudioContext,
    req: &ParsedHttpRequest,
) -> Result<(u16, &'static str, Vec<u8>)> {
    if let Err(resp) = require_loopback(ctx) {
        return Ok(resp);
    }
    let parsed: TerminalCloseRequest = match serde_json::from_slice(&req.body) {
        Ok(v) => v,
        Err(err) => return Ok(json_error_bytes(400, &format!("JSON inválido: {err}"))),
    };
    match ctx.terminals.close(parsed.id) {
        Ok(()) => json_ok_bytes(&serde_json::json!({ "ok": true })),
        Err(err) => Ok(json_error_bytes(404, &err.to_string())),
    }
}

fn preview_asset_mime(path: &Path) -> Option<(&'static str, bool)> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    match ext.as_str() {
        "png" => Some(("image/png", false)),
        "jpg" | "jpeg" => Some(("image/jpeg", false)),
        "gif" => Some(("image/gif", false)),
        "webp" => Some(("image/webp", false)),
        "ico" => Some(("image/x-icon", false)),
        "bmp" => Some(("image/bmp", false)),
        "svg" => Some(("image/svg+xml; charset=utf-8", true)),
        _ => None,
    }
}

fn handle_api_preview_html(
    ctx: &StudioContext,
    req: &ParsedHttpRequest,
) -> Result<(u16, &'static str, Vec<u8>)> {
    let Some(raw_path) = req.query.get("path").map(String::as_str) else {
        return Ok(json_error_bytes(400, "Parámetro 'path' requerido"));
    };
    let ws_root = ctx.workspace_root.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let path = match resolve_safe_workspace_path(&ws_root, raw_path, true) {
        Ok(p) => p,
        Err(err) => return Ok(json_error_bytes(403, &err.to_string())),
    };
    let is_html = path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| matches!(e.to_ascii_lowercase().as_str(), "html" | "htm"));
    if !is_html {
        return Ok(json_error_bytes(
            400,
            "Solo se permite vista previa HTML para archivos .html o .htm",
        ));
    }
    let meta = match std::fs::metadata(&path) {
        Ok(m) if m.is_file() => m,
        _ => return Ok(json_error_bytes(404, "Archivo HTML no encontrado")),
    };
    if meta.len() > MAX_WEB_FILE_BYTES {
        return Ok(json_error_bytes(
            400,
            "El archivo HTML supera el límite permitido para vista previa",
        ));
    }
    let html = match std::fs::read_to_string(&path) {
        Ok(s) => s,
        Err(err) => return Ok(json_error_bytes(400, &format!("UTF-8 inválido: {err}"))),
    };
    let title = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("preview.html")
        .to_string();
    let grant = generate_ephemeral_token();
    {
        let mut docs = ctx.preview_docs.lock().unwrap_or_else(|e| e.into_inner());
        if docs.len() >= 16 {
            docs.pop_front();
        }
        docs.push_back((grant.clone(), html.clone()));
    }
    json_ok_bytes(&serde_json::json!({
        "path": path.display().to_string(),
        "title": title,
        "html": html,
        "grant": grant,
    }))
}

async fn handle_public_preview_doc(
    stream: &mut TcpStream,
    ctx: &StudioContext,
    grant: &str,
) -> Result<()> {
    let html_opt = {
        let docs = ctx.preview_docs.lock().unwrap_or_else(|e| e.into_inner());
        docs.iter()
            .rfind(|(g, _)| constant_time_eq(g.as_bytes(), grant.as_bytes()))
            .map(|(_, body)| body.clone())
    };
    let Some(html) = html_opt else {
        return write_http_response(
            stream,
            404,
            "text/plain; charset=utf-8",
            b"Documento HTML de vista previa no encontrado o expirado",
        )
        .await;
    };
    write_http_response_with_csp(
        stream,
        200,
        "text/html; charset=utf-8",
        html.as_bytes(),
        "sandbox allow-scripts allow-forms allow-modals allow-popups; default-src 'self' 'unsafe-inline' 'unsafe-eval' data: blob:; style-src 'self' 'unsafe-inline' data:; img-src * data: blob:; font-src * data: blob:; connect-src * data: blob:; frame-ancestors 'self'",
        "SAMEORIGIN",
    )
    .await
}

async fn handle_api_preview_asset(
    stream: &mut TcpStream,
    ctx: &StudioContext,
    req: &ParsedHttpRequest,
) -> Result<()> {
    let ws_root = ctx.workspace_root.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let target_raw = if let Some(path) = req.query.get("path").filter(|s| !s.trim().is_empty()) {
        path.clone()
    } else if let (Some(base), Some(asset)) = (req.query.get("base"), req.query.get("asset")) {
        let base_safe = match resolve_safe_workspace_path(&ws_root, base, true) {
            Ok(p) => p,
            Err(err) => {
                let (st, ct, body) = json_error_bytes(403, &err.to_string());
                return write_http_response(stream, st, ct, &body).await;
            }
        };
        let parent = base_safe.parent().unwrap_or(&ws_root);
        let asset_clean = asset.split('#').next().unwrap_or(asset);
        let asset_clean = asset_clean.split('?').next().unwrap_or(asset_clean).trim();
        let asset_path = Path::new(asset_clean);
        if asset_path.is_absolute() {
            asset_clean.to_string()
        } else {
            parent.join(asset_path).display().to_string()
        }
    } else {
        let (st, ct, body) = json_error_bytes(400, "Parámetro 'path' o 'base'+'asset' requerido");
        return write_http_response(stream, st, ct, &body).await;
    };

    let resolved = match resolve_safe_workspace_path(&ws_root, &target_raw, true) {
        Ok(p) => p,
        Err(err) => {
            let (st, ct, body) = json_error_bytes(403, &err.to_string());
            return write_http_response(stream, st, ct, &body).await;
        }
    };
    let Some((mime, is_svg)) = preview_asset_mime(&resolved) else {
        let (st, ct, body) = json_error_bytes(
            400,
            "Tipo de asset no permitido; solo imágenes raster y SVG dentro del workspace",
        );
        return write_http_response(stream, st, ct, &body).await;
    };
    let Ok(meta) = std::fs::metadata(&resolved) else {
        let (st, ct, body) = json_error_bytes(404, "Asset no encontrado");
        return write_http_response(stream, st, ct, &body).await;
    };
    if !meta.is_file() || meta.len() > MAX_WEB_FILE_BYTES {
        let (st, ct, body) = json_error_bytes(400, "Asset inválido o demasiado grande");
        return write_http_response(stream, st, ct, &body).await;
    }
    let bytes = std::fs::read(&resolved)?;
    if is_svg {
        write_http_response_with_csp(
            stream,
            200,
            mime,
            &bytes,
            "default-src 'none'; style-src 'unsafe-inline'; sandbox",
            "DENY",
        )
        .await
    } else {
        write_http_response(stream, 200, mime, &bytes).await
    }
}

fn handle_api_system_open_url(
    ctx: &StudioContext,
    req: &ParsedHttpRequest,
) -> Result<(u16, &'static str, Vec<u8>)> {
    if let Err(resp) = require_loopback(ctx) {
        return Ok(resp);
    }
    let parsed: SystemOpenUrlRequest = match serde_json::from_slice(&req.body) {
        Ok(v) => v,
        Err(err) => return Ok(json_error_bytes(400, &format!("JSON inválido: {err}"))),
    };
    let trimmed = parsed.url.trim();
    if !is_valid_external_http_url(trimmed) {
        return Ok(json_error_bytes(
            400,
            "URL inválida o bloqueada: solo se permiten direcciones http:// o https://",
        ));
    }
    open_external_http_url(trimmed);
    json_ok_bytes(&serde_json::json!({ "ok": true, "url": trimmed }))
}

#[derive(Debug, Deserialize)]
struct AccountIdRequest {
    account_id: String,
}

#[derive(Debug, Deserialize)]
struct ExtensionIdRequest {
    id: String,
}

#[derive(Debug, Deserialize)]
struct McpImportRequest {
    raw_json: String,
}

#[derive(Debug, Deserialize)]
struct OAuthStartRequest {
    account_id: String,
    provider: ProviderKind,
    authorize_url: String,
    token_url: String,
    client_id: String,
    #[serde(default)]
    client_secret: Option<String>,
    #[serde(default)]
    scope: Option<String>,
}

#[derive(Debug, Deserialize)]
struct CliLoginRequest {
    id: String,
}

fn json_ok_bytes<T: Serialize>(value: &T) -> Result<(u16, &'static str, Vec<u8>)> {
    Ok((
        200,
        "application/json; charset=utf-8",
        serde_json::to_vec(value)?,
    ))
}

fn json_error_bytes(status: u16, message: &str) -> (u16, &'static str, Vec<u8>) {
    let body = serde_json::to_vec(&serde_json::json!({ "error": message }))
        .unwrap_or_else(|_| br#"{"error":"Error interno"}"#.to_vec());
    (status, "application/json; charset=utf-8", body)
}

/// Error atribuible a la petición del cliente (400/403/404), no al servidor.
#[derive(Debug)]
struct ClientError {
    status: u16,
    message: String,
}

impl std::fmt::Display for ClientError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ClientError {}

fn client_error(status: u16, message: impl Into<String>) -> anyhow::Error {
    anyhow::Error::new(ClientError {
        status,
        message: message.into(),
    })
}

fn base64url_encode(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    let mut i = 0;
    while i + 3 <= bytes.len() {
        let n = ((bytes[i] as u32) << 16) | ((bytes[i + 1] as u32) << 8) | (bytes[i + 2] as u32);
        out.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
        out.push(TABLE[((n >> 6) & 0x3f) as usize] as char);
        out.push(TABLE[(n & 0x3f) as usize] as char);
        i += 3;
    }
    let rem = bytes.len() - i;
    if rem == 1 {
        let n = (bytes[i] as u32) << 16;
        out.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
    } else if rem == 2 {
        let n = ((bytes[i] as u32) << 16) | ((bytes[i + 1] as u32) << 8);
        out.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
        out.push(TABLE[((n >> 6) & 0x3f) as usize] as char);
    }
    out
}

fn sha256_pkce_challenge(verifier: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(verifier.as_bytes());
    let digest = hasher.finalize();
    base64url_encode(&digest)
}

fn percent_encode_component(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.as_bytes() {
        let safe = byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~');
        if safe {
            out.push(*byte as char);
        } else {
            out.push('%');
            let hi = (byte >> 4) & 0x0f;
            let lo = byte & 0x0f;
            out.push(char::from(if hi < 10 { b'0' + hi } else { b'A' + hi - 10 }));
            out.push(char::from(if lo < 10 { b'0' + lo } else { b'A' + lo - 10 }));
        }
    }
    out
}

fn is_safe_oauth_endpoint(url: &str) -> bool {
    let Ok(parsed) = reqwest::Url::parse(url.trim()) else {
        return false;
    };
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return false;
    }
    let Some(host) = parsed.host_str() else {
        return false;
    };
    match parsed.scheme() {
        "https" => !host.is_empty(),
        "http" => matches!(
            host.to_ascii_lowercase().as_str(),
            "127.0.0.1" | "localhost" | "::1" | "[::1]"
        ),
        _ => false,
    }
}

fn html_escape(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}

fn render_oauth_result_html(title: &str, detail: &str, ok: bool) -> Vec<u8> {
    let accent = if ok { "#34d399" } else { "#f87171" };
    let safe_title = html_escape(title);
    let safe_detail = html_escape(detail);
    format!(
        "<!doctype html><html lang=\"es\"><head><meta charset=\"utf-8\"><title>{safe_title}</title>\
        <style>body{{margin:0;min-height:100vh;display:flex;align-items:center;justify-content:center;background:#0d1117;color:#e6edf3;font-family:system-ui,-apple-system,sans-serif;}}\
        .box{{max-width:460px;padding:24px 28px;border:1px solid #30363d;border-left:4px solid {accent};border-radius:8px;background:#161b22;}}\
        h1{{margin:0 0 10px;font-size:18px;}}p{{margin:0;font-size:13px;line-height:1.55;color:#8b949e;}}</style></head>\
        <body><div class=\"box\"><h1>{safe_title}</h1><p>{safe_detail}</p></div></body></html>"
    )
    .into_bytes()
}

fn default_oauth_meta(provider: ProviderKind) -> (&'static str, &'static str, &'static str) {
    match provider {
        ProviderKind::Ollama => (
            "Ollama Local",
            "http://127.0.0.1:11434",
            "gemma4:e4b-it-qat",
        ),
        ProviderKind::OpenAi => ("OpenAI (OAuth)", "https://api.openai.com/v1", "gpt-4o"),
        ProviderKind::Anthropic => (
            "Anthropic Claude (OAuth)",
            "https://api.anthropic.com",
            "claude-sonnet-4-5",
        ),
        ProviderKind::Gemini => (
            "Google Gemini (OAuth)",
            "https://generativelanguage.googleapis.com",
            "gemini-2.5-pro",
        ),
        ProviderKind::OpenAiCompatible => (
            "Proveedor Compatible",
            "https://openrouter.ai/api/v1",
            "openai/gpt-4o",
        ),
    }
}

async fn handle_oauth_callback(
    stream: &mut TcpStream,
    ctx: &StudioContext,
    req: &ParsedHttpRequest,
) -> Result<()> {
    if !ctx.is_loopback {
        return write_http_response(
            stream,
            403,
            "text/html; charset=utf-8",
            &render_oauth_result_html(
                "Acceso remoto bloqueado",
                "El callback OAuth loopback solo está habilitado cuando Corvus se ejecuta localmente.",
                false,
            ),
        )
        .await;
    }

    let state = req
        .query
        .get("state")
        .map(String::as_str)
        .map(str::trim)
        .unwrap_or("");
    let flow = {
        let mut map = ctx.oauth_states.lock().unwrap_or_else(|e| e.into_inner());
        map.retain(|_, v| v.created_at.elapsed().as_secs() <= 600);
        map.remove(state)
    };
    let Some(flow) = flow else {
        return write_http_response(
            stream,
            400,
            "text/html; charset=utf-8",
            &render_oauth_result_html(
                "Estado OAuth inválido o expirado",
                "Vuelve a Corvus y reinicia el flujo 'Conectar con cuenta (OAuth)'.",
                false,
            ),
        )
        .await;
    };

    if let Some(err) = req.query.get("error") {
        let desc = req
            .query
            .get("error_description")
            .map(String::as_str)
            .unwrap_or("El proveedor rechazó o canceló la autorización.");
        return write_http_response(
            stream,
            400,
            "text/html; charset=utf-8",
            &render_oauth_result_html(&format!("Autorización cancelada ({err})"), desc, false),
        )
        .await;
    }

    let Some(code) = req
        .query
        .get("code")
        .map(String::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return write_http_response(
            stream,
            400,
            "text/html; charset=utf-8",
            &render_oauth_result_html(
                "Código OAuth ausente",
                "El proveedor redirigió sin el parámetro 'code'.",
                false,
            ),
        )
        .await;
    };

    let client = match reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(std::time::Duration::from_secs(20))
        .build()
    {
        Ok(c) => c,
        Err(err) => {
            tracing::warn!("Studio OAuth 500 building client: {err:#}");
            return write_http_response(
                stream,
                500,
                "text/html; charset=utf-8",
                &render_oauth_result_html(
                    "Error HTTP interno",
                    "No se pudo inicializar el cliente HTTP para el intercambio OAuth.",
                    false,
                ),
            )
            .await;
        }
    };

    let mut form: Vec<(&str, &str)> = vec![
        ("grant_type", "authorization_code"),
        ("code", code),
        ("redirect_uri", &flow.redirect_uri),
        ("client_id", &flow.client_id),
        ("code_verifier", &flow.code_verifier),
    ];
    if let Some(secret) = flow
        .client_secret
        .as_deref()
        .filter(|s| !s.trim().is_empty())
    {
        form.push(("client_secret", secret));
    }

    let token_resp = client
        .post(&flow.token_url)
        .header("Accept", "application/json")
        .form(&form)
        .send()
        .await;

    let access_token = match token_resp {
        Ok(resp) => {
            let status = resp.status();
            let body_val = resp
                .json::<serde_json::Value>()
                .await
                .unwrap_or(serde_json::Value::Null);
            if !status.is_success() {
                let err_detail = body_val["error_description"]
                    .as_str()
                    .or_else(|| body_val["error"].as_str())
                    .unwrap_or("El endpoint de tokens devolvió error.");
                return write_http_response(
                    stream,
                    400,
                    "text/html; charset=utf-8",
                    &render_oauth_result_html(
                        &format!("Fallo intercambiando token ({status})"),
                        err_detail,
                        false,
                    ),
                )
                .await;
            }
            body_val["access_token"]
                .as_str()
                .map(str::trim)
                .unwrap_or("")
                .to_string()
        }
        Err(err) => {
            tracing::warn!("Studio OAuth 500 contacting token endpoint: {err:#}");
            return write_http_response(
                stream,
                500,
                "text/html; charset=utf-8",
                &render_oauth_result_html(
                    "Error conectando al servidor OAuth",
                    "No se pudo completar la solicitud al endpoint de tokens.",
                    false,
                ),
            )
            .await;
        }
    };

    if access_token.is_empty() {
        return write_http_response(
            stream,
            400,
            "text/html; charset=utf-8",
            &render_oauth_result_html(
                "Token vacío en respuesta OAuth",
                "El servidor no devolvió el campo 'access_token'.",
                false,
            ),
        )
        .await;
    }

    let existing = match send_ipc_request(&ctx.socket_path, &IpcRequest::AccountsList).await {
        Ok(IpcPayload::Accounts { accounts, .. }) => {
            accounts.into_iter().find(|a| a.id == flow.account_id)
        }
        _ => None,
    };
    let (def_label, def_base, def_model) = default_oauth_meta(flow.provider);
    let input = ProviderAccountInput {
        id: flow.account_id.clone(),
        label: existing
            .as_ref()
            .map_or_else(|| def_label.to_string(), |a| a.label.clone()),
        provider: flow.provider,
        auth_mode: AuthMode::OAuthToken,
        base_url: existing
            .as_ref()
            .map_or_else(|| def_base.to_string(), |a| a.base_url.clone()),
        default_model: existing
            .as_ref()
            .map_or_else(|| def_model.to_string(), |a| a.default_model.clone()),
        models: existing
            .as_ref()
            .map_or_else(|| vec![def_model.to_string()], |a| a.models.clone()),
        secret_token: Some(access_token),
        account_hint: Some("Conectado vía OAuth PKCE".to_string()),
        oauth_client_id: Some(flow.client_id),
        set_active: existing.as_ref().is_some_and(|a| a.is_active),
    };

    if let Err(err) = send_ipc_request(
        &ctx.socket_path,
        &IpcRequest::AccountUpsert {
            input: Box::new(input),
        },
    )
    .await
    {
        tracing::warn!("Studio OAuth 500 saving account: {err:#}");
        return write_http_response(
            stream,
            500,
            "text/html; charset=utf-8",
            &render_oauth_result_html(
                "Error guardando cuenta en corvusd",
                "No se pudo registrar la credencial en el daemon local.",
                false,
            ),
        )
        .await;
    }

    write_http_response(
        stream,
        200,
        "text/html; charset=utf-8",
        &render_oauth_result_html(
            "Cuenta conectada en Corvus",
            "El token OAuth fue almacenado localmente con permisos POSIX estrictos 0o600 (solo propietario). Ya puedes cerrar esta pestaña y pulsar Actualizar en Cuentas.",
            true,
        ),
    )
    .await
}

async fn handle_api_accounts_list(ctx: &StudioContext) -> Result<(u16, &'static str, Vec<u8>)> {
    if ctx.auto_start_daemon {
        let _ = ensure_corvusd_running(&ctx.socket_path).await;
    }
    match send_ipc_request(&ctx.socket_path, &IpcRequest::AccountsList).await? {
        IpcPayload::Accounts {
            accounts,
            cli_accounts,
        } => json_ok_bytes(&serde_json::json!({
            "accounts": accounts,
            "cli_accounts": cli_accounts,
        })),
        other => bail!("Respuesta inesperada en AccountsList: {other:?}"),
    }
}

async fn handle_api_accounts_upsert(
    ctx: &StudioContext,
    req: &ParsedHttpRequest,
) -> Result<(u16, &'static str, Vec<u8>)> {
    if ctx.auto_start_daemon {
        let _ = ensure_corvusd_running(&ctx.socket_path).await;
    }
    let input: ProviderAccountInput =
        serde_json::from_slice(&req.body).context("JSON de cuenta inválido")?;
    match send_ipc_request(
        &ctx.socket_path,
        &IpcRequest::AccountUpsert {
            input: Box::new(input),
        },
    )
    .await?
    {
        IpcPayload::AccountUpdated(acc) => json_ok_bytes(&acc),
        other => bail!("Respuesta inesperada en AccountUpsert: {other:?}"),
    }
}

async fn handle_api_accounts_delete(
    ctx: &StudioContext,
    req: &ParsedHttpRequest,
) -> Result<(u16, &'static str, Vec<u8>)> {
    let parsed: AccountIdRequest = serde_json::from_slice(&req.body)?;
    send_ipc_request(
        &ctx.socket_path,
        &IpcRequest::AccountDelete {
            account_id: parsed.account_id,
        },
    )
    .await?;
    json_ok_bytes(&serde_json::json!({ "ok": true }))
}

async fn handle_api_accounts_active(
    ctx: &StudioContext,
    req: &ParsedHttpRequest,
) -> Result<(u16, &'static str, Vec<u8>)> {
    let parsed: AccountIdRequest = serde_json::from_slice(&req.body)?;
    match send_ipc_request(
        &ctx.socket_path,
        &IpcRequest::AccountSetActive {
            account_id: parsed.account_id,
        },
    )
    .await?
    {
        IpcPayload::AccountUpdated(acc) => json_ok_bytes(&acc),
        other => bail!("Respuesta inesperada en AccountSetActive: {other:?}"),
    }
}

async fn handle_api_accounts_test(
    ctx: &StudioContext,
    req: &ParsedHttpRequest,
) -> Result<(u16, &'static str, Vec<u8>)> {
    if ctx.auto_start_daemon {
        let _ = ensure_corvusd_running(&ctx.socket_path).await;
    }
    let parsed: AccountIdRequest = serde_json::from_slice(&req.body)?;
    match send_ipc_request(
        &ctx.socket_path,
        &IpcRequest::AccountTest {
            account_id: parsed.account_id,
        },
    )
    .await?
    {
        IpcPayload::AccountTested(res) => json_ok_bytes(&res),
        other => bail!("Respuesta inesperada en AccountTest: {other:?}"),
    }
}

fn handle_api_accounts_oauth_start(
    ctx: &StudioContext,
    req: &ParsedHttpRequest,
) -> Result<(u16, &'static str, Vec<u8>)> {
    if !ctx.is_loopback {
        return Ok(json_error_bytes(
            403,
            "Seguridad Zero-Trust: el flujo OAuth con callback loopback solo puede iniciarse desde la máquina local",
        ));
    }
    let parsed: OAuthStartRequest =
        serde_json::from_slice(&req.body).context("Petición OAuth inválida")?;
    if parsed.account_id.trim().is_empty() || parsed.client_id.trim().is_empty() {
        return Ok(json_error_bytes(
            400,
            "Debes indicar account_id y client_id para iniciar OAuth",
        ));
    }
    if !is_safe_oauth_endpoint(&parsed.authorize_url) || !is_safe_oauth_endpoint(&parsed.token_url)
    {
        return Ok(json_error_bytes(
            400,
            "Las URLs authorize_url y token_url deben comenzar por https:// (o http://127.0.0.1)",
        ));
    }

    let state = generate_ephemeral_token();
    let code_verifier = format!(
        "{}{}",
        generate_ephemeral_token(),
        generate_ephemeral_token()
    );
    let challenge = sha256_pkce_challenge(&code_verifier);
    let redirect_uri = format!("http://127.0.0.1:{}/oauth/callback", ctx.bound_port);

    {
        let mut map = ctx.oauth_states.lock().unwrap_or_else(|e| e.into_inner());
        map.retain(|_, v| v.created_at.elapsed().as_secs() <= 600);
        map.insert(
            state.clone(),
            PendingOAuthFlow {
                account_id: parsed.account_id.trim().to_string(),
                provider: parsed.provider,
                token_url: parsed.token_url.trim().to_string(),
                client_id: parsed.client_id.trim().to_string(),
                client_secret: parsed.client_secret.clone(),
                redirect_uri: redirect_uri.clone(),
                code_verifier,
                created_at: std::time::Instant::now(),
            },
        );
    }

    let sep = if parsed.authorize_url.contains('?') {
        '&'
    } else {
        '?'
    };
    let mut full_url = format!(
        "{}{sep}response_type=code&client_id={}&redirect_uri={}&state={}&code_challenge={}&code_challenge_method=S256",
        parsed.authorize_url.trim(),
        percent_encode_component(parsed.client_id.trim()),
        percent_encode_component(&redirect_uri),
        percent_encode_component(&state),
        percent_encode_component(&challenge),
    );
    if let Some(scope) = parsed
        .scope
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        full_url.push_str("&scope=");
        full_url.push_str(&percent_encode_component(scope));
    }

    let _ = Command::new("xdg-open")
        .arg(&full_url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();

    json_ok_bytes(&serde_json::json!({
        "ok": true,
        "authorize_url": full_url,
        "redirect_uri": redirect_uri
    }))
}

fn handle_api_accounts_cli_login(
    ctx: &StudioContext,
    req: &ParsedHttpRequest,
) -> Result<(u16, &'static str, Vec<u8>)> {
    if !ctx.is_loopback {
        return Ok(json_error_bytes(
            403,
            "Seguridad Zero-Trust: iniciar sesión de CLIs locales solo está permitido en localhost",
        ));
    }
    let parsed: CliLoginRequest = serde_json::from_slice(&req.body)?;
    let (bin, args, display_cmd): (&str, &[&str], &str) = match parsed.id.trim() {
        "claude" => ("claude", &["setup-token"], "claude setup-token"),
        "codex" => ("codex", &["login"], "codex login"),
        "gemini" => ("gemini", &[], "gemini"),
        "opencode" => ("opencode", &["auth", "login"], "opencode auth login"),
        "gcloud" => (
            "gcloud",
            &["auth", "application-default", "login"],
            "gcloud auth application-default login",
        ),
        other => {
            return Ok(json_error_bytes(
                400,
                &format!("CLI no soportada '{other}'"),
            ));
        }
    };

    let mut launched = false;
    let terms = [
        "x-terminal-emulator",
        "gnome-terminal",
        "konsole",
        "xfce4-terminal",
        "alacritty",
        "kitty",
    ];
    if let Some(term) = crate::voice::find_binary(&terms, "") {
        let mut cmd = Command::new(&term);
        let term_name = Path::new(&term)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("");
        if term_name == "gnome-terminal" {
            cmd.arg("--").arg(bin).args(args);
        } else if term_name == "kitty" {
            cmd.arg(bin).args(args);
        } else {
            cmd.arg("-e").arg(bin).args(args);
        }
        launched = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .is_ok();
    }

    let message = if launched {
        format!("Terminal abierto ejecutando `{display_cmd}`. Al finalizar pulsa Re-detectar.")
    } else {
        format!(
            "No se encontró un emulador de terminal gráfico; ejecuta manualmente `{display_cmd}` y pulsa Re-detectar."
        )
    };

    json_ok_bytes(&serde_json::json!({
        "ok": true,
        "launched": launched,
        "command": display_cmd,
        "message": message,
    }))
}

async fn handle_api_extensions_list(ctx: &StudioContext) -> Result<(u16, &'static str, Vec<u8>)> {
    if ctx.auto_start_daemon {
        let _ = ensure_corvusd_running(&ctx.socket_path).await;
    }
    match send_ipc_request(&ctx.socket_path, &IpcRequest::ExtensionsList).await? {
        IpcPayload::Extensions(ext) => json_ok_bytes(&ext),
        other => bail!("Respuesta inesperada en ExtensionsList: {other:?}"),
    }
}

async fn handle_api_extensions_mcp_upsert(
    ctx: &StudioContext,
    req: &ParsedHttpRequest,
) -> Result<(u16, &'static str, Vec<u8>)> {
    let server: McpServerConfig =
        serde_json::from_slice(&req.body).context("JSON de servidor MCP inválido")?;
    if !ctx.is_loopback
        && matches!(
            server.transport,
            McpTransport::Stdio { .. } | McpTransport::Http { .. }
        )
    {
        return Ok(json_error_bytes(
            403,
            "Seguridad Zero-Trust: los servidores MCP solo pueden configurarse desde la sesión local",
        ));
    }
    match send_ipc_request(
        &ctx.socket_path,
        &IpcRequest::McpServerUpsert {
            server: Box::new(server),
        },
    )
    .await?
    {
        IpcPayload::McpServerUpdated(srv) => json_ok_bytes(&srv),
        other => bail!("Respuesta inesperada en McpServerUpsert: {other:?}"),
    }
}

async fn handle_api_extensions_mcp_delete(
    ctx: &StudioContext,
    req: &ParsedHttpRequest,
) -> Result<(u16, &'static str, Vec<u8>)> {
    let parsed: ExtensionIdRequest = serde_json::from_slice(&req.body)?;
    send_ipc_request(
        &ctx.socket_path,
        &IpcRequest::McpServerDelete { id: parsed.id },
    )
    .await?;
    json_ok_bytes(&serde_json::json!({ "ok": true }))
}

async fn handle_api_extensions_mcp_probe(
    ctx: &StudioContext,
    req: &ParsedHttpRequest,
) -> Result<(u16, &'static str, Vec<u8>)> {
    if !ctx.is_loopback {
        return Ok(json_error_bytes(
            403,
            "Seguridad Zero-Trust: probar servidores MCP solo está permitido desde la sesión local",
        ));
    }
    if ctx.auto_start_daemon {
        let _ = ensure_corvusd_running(&ctx.socket_path).await;
    }
    let parsed: ExtensionIdRequest = serde_json::from_slice(&req.body)?;
    match send_ipc_request(
        &ctx.socket_path,
        &IpcRequest::McpServerProbe { id: parsed.id },
    )
    .await?
    {
        IpcPayload::McpServerUpdated(srv) => json_ok_bytes(&srv),
        other => bail!("Respuesta inesperada en McpServerProbe: {other:?}"),
    }
}

async fn handle_api_extensions_mcp_import(
    ctx: &StudioContext,
    req: &ParsedHttpRequest,
) -> Result<(u16, &'static str, Vec<u8>)> {
    if !ctx.is_loopback {
        return Ok(json_error_bytes(
            403,
            "Seguridad Zero-Trust: importar configuraciones mcpServers JSON solo está permitido en localhost",
        ));
    }
    let parsed: McpImportRequest = serde_json::from_slice(&req.body)?;
    match send_ipc_request(
        &ctx.socket_path,
        &IpcRequest::McpImportJson {
            raw_json: parsed.raw_json,
        },
    )
    .await?
    {
        IpcPayload::McpImported { count, servers } => json_ok_bytes(&serde_json::json!({
            "count": count,
            "servers": servers,
        })),
        other => bail!("Respuesta inesperada en McpImportJson: {other:?}"),
    }
}

async fn handle_api_extensions_tool_upsert(
    ctx: &StudioContext,
    req: &ParsedHttpRequest,
) -> Result<(u16, &'static str, Vec<u8>)> {
    let tool: CustomToolConfig =
        serde_json::from_slice(&req.body).context("JSON de herramienta personalizada inválido")?;
    if !ctx.is_loopback
        && matches!(
            tool.kind,
            CustomToolKind::SandboxCommand { .. } | CustomToolKind::HttpEndpoint { .. }
        )
    {
        return Ok(json_error_bytes(
            403,
            "Seguridad Zero-Trust: las herramientas personalizadas solo pueden crearse desde la sesión local",
        ));
    }
    match send_ipc_request(
        &ctx.socket_path,
        &IpcRequest::CustomToolUpsert {
            tool: Box::new(tool),
        },
    )
    .await?
    {
        IpcPayload::CustomToolUpdated(t) => json_ok_bytes(&t),
        other => bail!("Respuesta inesperada en CustomToolUpsert: {other:?}"),
    }
}

async fn handle_api_extensions_tool_delete(
    ctx: &StudioContext,
    req: &ParsedHttpRequest,
) -> Result<(u16, &'static str, Vec<u8>)> {
    let parsed: ExtensionIdRequest = serde_json::from_slice(&req.body)?;
    send_ipc_request(
        &ctx.socket_path,
        &IpcRequest::CustomToolDelete { id: parsed.id },
    )
    .await?;
    json_ok_bytes(&serde_json::json!({ "ok": true }))
}

#[derive(Debug, Deserialize)]
struct CheckpointCreateRequest {
    session_id: SessionId,
    #[serde(default)]
    label: String,
}

#[derive(Debug, Deserialize)]
struct CheckpointRollbackRequest {
    session_id: SessionId,
    checkpoint_id: corvus_core::CheckpointId,
}

async fn handle_api_chat_history(ctx: &StudioContext) -> Result<(u16, &'static str, Vec<u8>)> {
    if ctx.auto_start_daemon {
        let _ = ensure_corvusd_running(&ctx.socket_path).await;
    }
    match send_ipc_request(&ctx.socket_path, &IpcRequest::ListChatHistory).await? {
        IpcPayload::ChatHistory(history) => json_ok_bytes(&serde_json::json!({
            "history": history,
        })),
        other => bail!("Respuesta inesperada en ListChatHistory: {other:?}"),
    }
}

async fn handle_api_chat_messages(
    ctx: &StudioContext,
    req: &ParsedHttpRequest,
) -> Result<(u16, &'static str, Vec<u8>)> {
    if ctx.auto_start_daemon {
        let _ = ensure_corvusd_running(&ctx.socket_path).await;
    }
    let Some(sid) = req
        .query
        .get("session_id")
        .and_then(|s| s.parse::<SessionId>().ok())
    else {
        return Ok(json_error_bytes(
            400,
            "Parámetro 'session_id' inválido o ausente",
        ));
    };

    let req_msgs = IpcRequest::GetSessionMessages { session_id: sid };
    let req_cps = IpcRequest::ListCheckpoints { session_id: sid };
    let req_evs = IpcRequest::GetEvents {
        session_id: sid,
        limit: Some(120),
    };
    let (msgs_res, cps_res, evs_res) = tokio::join!(
        send_ipc_request(&ctx.socket_path, &req_msgs),
        send_ipc_request(&ctx.socket_path, &req_cps),
        send_ipc_request(&ctx.socket_path, &req_evs),
    );

    let messages = match msgs_res? {
        IpcPayload::SessionMessages { messages, .. } => messages,
        other => bail!("Respuesta inesperada en GetSessionMessages: {other:?}"),
    };
    let checkpoints = match cps_res {
        Ok(IpcPayload::Checkpoints(list)) => list,
        _ => Vec::new(),
    };
    let events = match evs_res {
        Ok(IpcPayload::Events(list)) => list,
        _ => Vec::new(),
    };

    json_ok_bytes(&serde_json::json!({
        "session_id": sid,
        "messages": messages,
        "checkpoints": checkpoints,
        "events": events,
    }))
}

async fn handle_api_checkpoints_create(
    ctx: &StudioContext,
    req: &ParsedHttpRequest,
) -> Result<(u16, &'static str, Vec<u8>)> {
    let parsed: CheckpointCreateRequest = serde_json::from_slice(&req.body)
        .map_err(|err| client_error(400, format!("Checkpoint inválido: {err}")))?;
    match send_ipc_request(
        &ctx.socket_path,
        &IpcRequest::CreateCheckpoint {
            session_id: parsed.session_id,
            label: parsed.label,
        },
    )
    .await?
    {
        IpcPayload::CheckpointCreated(cp) => json_ok_bytes(&cp),
        other => bail!("Respuesta inesperada en CreateCheckpoint: {other:?}"),
    }
}

async fn handle_api_checkpoints_rollback(
    ctx: &StudioContext,
    req: &ParsedHttpRequest,
) -> Result<(u16, &'static str, Vec<u8>)> {
    let parsed: CheckpointRollbackRequest = serde_json::from_slice(&req.body)
        .map_err(|err| client_error(400, format!("Rollback inválido: {err}")))?;
    match send_ipc_request(
        &ctx.socket_path,
        &IpcRequest::Rollback {
            session_id: parsed.session_id,
            checkpoint_id: parsed.checkpoint_id,
        },
    )
    .await?
    {
        IpcPayload::RolledBack {
            session_id,
            checkpoint_id,
        } => json_ok_bytes(&serde_json::json!({
            "ok": true,
            "session_id": session_id,
            "checkpoint_id": checkpoint_id,
        })),
        other => bail!("Respuesta inesperada en Rollback: {other:?}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use corvus_core::IpcResponse;
    use tempfile::TempDir;
    use tokio::io::{AsyncBufReadExt, BufReader};
    use tokio::net::UnixListener;

    async fn http_raw_call(addr: SocketAddr, raw_req: &str) -> String {
        let mut stream = TcpStream::connect(addr).await.expect("conectar studio");
        stream
            .write_all(raw_req.as_bytes())
            .await
            .expect("escribir request");
        let mut resp = Vec::new();
        stream.read_to_end(&mut resp).await.expect("leer respuesta");
        String::from_utf8_lossy(&resp).into_owned()
    }

    #[tokio::test]
    async fn studio_server_serves_spa_enforces_token_and_bridges_ipc_and_fs() {
        let tmp = TempDir::new().expect("tempdir");
        let sock_path = tmp.path().join("mock-studio.sock");
        let listener = UnixListener::bind(&sock_path).expect("bind unix");

        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let (r, mut w) = stream.into_split();
                    let mut lines = BufReader::new(r).lines();
                    if let Ok(Some(line)) = lines.next_line().await {
                        let req: IpcRequest = serde_json::from_str(&line).expect("req json");
                        let resp = match req {
                            IpcRequest::Health => {
                                IpcResponse::ok(IpcPayload::Health(corvus_core::HealthStatus {
                                    version: "0.4.0".to_string(),
                                    pid: 9001,
                                    socket_path: PathBuf::from("/tmp/mock.sock"),
                                    git_available: true,
                                    bwrap_available: true,
                                    ollama_reachable: true,
                                    active_sessions: 0,
                                }))
                            }
                            IpcRequest::ListSessions => {
                                IpcResponse::ok(IpcPayload::Sessions(vec![]))
                            }
                            _ => IpcResponse::ok(IpcPayload::Pong),
                        };
                        let mut out = serde_json::to_string(&resp).unwrap();
                        out.push('\n');
                        let _ = w.write_all(out.as_bytes()).await;
                    }
                });
            }
        });

        let demo_file = tmp.path().join("entry.rs");
        std::fs::write(&demo_file, "fn main() {}\n").expect("write entry.rs");

        let (addr, _tok, handle) = spawn_studio_server(StudioServerConfig {
            bind_addr: "127.0.0.1:0".parse().unwrap(),
            socket_path: sock_path,
            default_model: "gemma4:e4b-it-qat".to_string(),
            auto_start_daemon: false,
            auth_token: Some("secret-win-token".to_string()),
            open_browser: false,
            web_only: true,
            initial_workspace: Some(demo_file.clone()),
        })
        .await
        .expect("spawn studio");

        // 1. GET /, /icon.svg and /sw.js are served publicly for PWA & app window bootstrap
        let root_resp = http_raw_call(
            addr,
            "GET / HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n",
        )
        .await;
        assert!(root_resp.starts_with("HTTP/1.1 200 OK"));
        assert!(root_resp.contains("Corvus ADE"));

        let icon_resp = http_raw_call(
            addr,
            "GET /icon.svg HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n",
        )
        .await;
        assert!(icon_resp.starts_with("HTTP/1.1 200 OK"));
        assert!(icon_resp.contains("<svg"));
        assert!(icon_resp.contains("corvus-wing"));

        let sw_resp = http_raw_call(
            addr,
            "GET /sw.js HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n",
        )
        .await;
        assert!(sw_resp.starts_with("HTTP/1.1 200 OK"));
        assert!(sw_resp.contains("application/javascript"));
        assert!(sw_resp.contains("corvus-sw-v2"));
        assert!(!sw_resp.contains("event.respondWith(fetch("));

        // 2. GET /api/state without token -> 401 Unauthorized
        let unauth_resp = http_raw_call(
            addr,
            "GET /api/state HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n",
        )
        .await;
        assert!(unauth_resp.starts_with("HTTP/1.1 401 Unauthorized"));

        // 3. GET /api/state with X-Corvus-Token -> 200 OK with health PID 9001 and initial_file once
        let state_resp = http_raw_call(
            addr,
            "GET /api/state HTTP/1.1\r\nHost: 127.0.0.1\r\nX-Corvus-Token: secret-win-token\r\nConnection: close\r\n\r\n",
        )
        .await;
        assert!(state_resp.starts_with("HTTP/1.1 200 OK"));
        assert!(state_resp.contains("\"pid\":9001"));
        assert!(state_resp.contains("entry.rs"));

        // GET /api/state es idempotente: el archivo inicial sigue disponible para otra
        // pestaña o un refresco, y la UI lo abre una sola vez por ruta.
        let second_state_resp = http_raw_call(
            addr,
            "GET /api/state HTTP/1.1\r\nHost: 127.0.0.1\r\nX-Corvus-Token: secret-win-token\r\nConnection: close\r\n\r\n",
        )
        .await;
        assert!(second_state_resp.contains("entry.rs"));
        assert!(!second_state_resp.contains("\"initial_file\":null"));

        // 4. POST /api/fs/write & GET /api/fs/read on server filesystem
        let target_file = tmp.path().join("remote_from_windows.rs");
        let write_body = serde_json::json!({
            "path": target_file.display().to_string(),
            "content": "fn from_windows() {}\n"
        })
        .to_string();
        let write_req = format!(
            "POST /api/fs/write HTTP/1.1\r\nHost: 127.0.0.1\r\nX-Corvus-Token: secret-win-token\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            write_body.len(),
            write_body
        );
        let write_resp = http_raw_call(addr, &write_req).await;
        assert!(write_resp.starts_with("HTTP/1.1 200 OK"));

        let read_req = format!(
            "GET /api/fs/read?path={} HTTP/1.1\r\nHost: 127.0.0.1\r\nX-Corvus-Token: secret-win-token\r\nConnection: close\r\n\r\n",
            target_file.display()
        );
        let read_resp = http_raw_call(addr, &read_req).await;
        assert!(read_resp.starts_with("HTTP/1.1 200 OK"));
        assert!(read_resp.contains("fn from_windows()"));

        handle.abort();
    }

    #[test]
    fn install_desktop_launcher_writes_svg_and_desktop_entry_in_temp_dir() {
        let tmp = TempDir::new().expect("tempdir");
        let fake_exe = tmp.path().join("bin/corvus-desktop");
        let desktop_file = install_desktop_launcher_in(tmp.path(), &fake_exe)
            .expect("instalar lanzador en tempdir");

        let icon_file = tmp
            .path()
            .join("icons/hicolor/scalable/apps/corvus-ade.svg");
        assert!(icon_file.is_file());
        let icon_contents = std::fs::read_to_string(&icon_file).expect("leer svg");
        assert!(icon_contents.contains("<svg"));
        assert!(icon_contents.contains("corvus-wing"));

        for size in ["48x48", "128x128", "256x256", "512x512"] {
            let png_path = tmp
                .path()
                .join(format!("icons/hicolor/{size}/apps/corvus-ade.png"));
            assert!(png_path.is_file(), "Debe existir icono PNG {size}");
            let bytes = std::fs::read(&png_path).expect("leer png");
            assert!(bytes.starts_with(b"\x89PNG\r\n\x1a\n"));
        }

        assert!(desktop_file.is_file());
        let entry = std::fs::read_to_string(&desktop_file).expect("leer .desktop");
        assert!(entry.contains("Name=Corvus ADE"));
        assert!(entry.contains("StartupWMClass=corvus-ade"));
        assert!(entry.contains("MimeType=text/markdown;text/html;text/plain;"));
        assert!(entry.contains("bin/corvus-desktop"));
        assert!(entry.contains("Icon=corvus-ade"));
    }

    #[tokio::test]
    async fn studio_server_async_chat_prompt_job_completes_without_blocking() {
        let tmp = TempDir::new().expect("tempdir");
        let sock_path = tmp.path().join("mock-async-chat.sock");
        let listener = UnixListener::bind(&sock_path).expect("bind unix");
        let mock_sid = SessionId::new();

        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let sid = mock_sid;
                tokio::spawn(async move {
                    let (r, mut w) = stream.into_split();
                    let mut lines = BufReader::new(r).lines();
                    if let Ok(Some(line)) = lines.next_line().await {
                        let req: IpcRequest = serde_json::from_str(&line).expect("req json");
                        let resp = match req {
                            IpcRequest::CreateSession {
                                repo_path, model, ..
                            } => IpcResponse::ok(IpcPayload::SessionCreated(
                                corvus_core::SessionSummary {
                                    session_id: sid,
                                    repo_path,
                                    worktree_path: PathBuf::from("/tmp/wt-mock"),
                                    branch_name: "corvus/mock".to_string(),
                                    model,
                                    profile: CapabilityProfile::LocalCompact,
                                    network_policy: NetworkPolicy::DenyAll,
                                    status: corvus_core::SessionStatus::Active,
                                    created_at: chrono::Utc::now(),
                                },
                            )),
                            IpcRequest::SendPrompt { session_id, prompt } => {
                                tokio::time::sleep(std::time::Duration::from_millis(60)).await;
                                IpcResponse::ok(IpcPayload::PromptCompleted {
                                    session_id,
                                    response: format!("Echo seguro: {prompt}"),
                                    iterations: 2,
                                    total_tokens: 128,
                                    tripped_breaker: None,
                                    diff: corvus_core::DiffSummary::default(),
                                })
                            }
                            _ => IpcResponse::ok(IpcPayload::Pong),
                        };
                        let mut out = serde_json::to_string(&resp).unwrap();
                        out.push('\n');
                        let _ = w.write_all(out.as_bytes()).await;
                    }
                });
            }
        });

        let (addr, _tok, handle) = spawn_studio_server(StudioServerConfig {
            bind_addr: "127.0.0.1:0".parse().unwrap(),
            socket_path: sock_path,
            default_model: "gemma4:e4b-it-qat".to_string(),
            auto_start_daemon: false,
            auth_token: Some("job-tok".to_string()),
            open_browser: false,
            web_only: true,
            initial_workspace: None,
        })
        .await
        .expect("spawn studio");

        let req_body = serde_json::json!({
            "prompt": "Hola Corvus",
            "profile": "local-compact"
        })
        .to_string();
        let post_req = format!(
            "POST /api/chat/prompt HTTP/1.1\r\nHost: 127.0.0.1\r\nX-Corvus-Token: job-tok\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            req_body.len(),
            req_body
        );
        let post_resp = http_raw_call(addr, &post_req).await;
        assert!(post_resp.starts_with("HTTP/1.1 200 OK"));
        let (_, json_str) = post_resp.split_once("\r\n\r\n").expect("split http body");
        let created: serde_json::Value = serde_json::from_str(json_str).expect("job_id json");
        let job_id = created["job_id"].as_str().expect("job_id string");

        let mut finished = None;
        for _ in 0..40 {
            tokio::time::sleep(std::time::Duration::from_millis(30)).await;
            let poll_req = format!(
                "GET /api/jobs?id={job_id} HTTP/1.1\r\nHost: 127.0.0.1\r\nX-Corvus-Token: job-tok\r\nConnection: close\r\n\r\n"
            );
            let poll_resp = http_raw_call(addr, &poll_req).await;
            assert!(poll_resp.starts_with("HTTP/1.1 200 OK"));
            let (_, body) = poll_resp.split_once("\r\n\r\n").expect("poll body");
            let job_json: serde_json::Value = serde_json::from_str(body).expect("poll json");
            if job_json["status"] == "done" {
                finished = Some(job_json);
                break;
            }
        }

        let done = finished.expect("el job asíncrono debe completar");
        assert_eq!(done["response"], "Echo seguro: Hola Corvus");
        assert_eq!(done["iterations"], 2);
        assert_eq!(done["total_tokens"], 128);
        assert_eq!(done["session_id"], mock_sid.to_string());

        handle.abort();
    }

    #[tokio::test]
    async fn studio_server_rejects_non_loopback_without_token() {
        let tmp = TempDir::new().expect("tempdir");
        let res = spawn_studio_server(StudioServerConfig {
            bind_addr: "0.0.0.0:0".parse().unwrap(),
            socket_path: tmp.path().join("no.sock"),
            default_model: "gemma4:e4b-it-qat".to_string(),
            auto_start_daemon: false,
            auth_token: None,
            open_browser: false,
            web_only: true,
            initial_workspace: None,
        })
        .await;
        assert!(res.is_err());
    }

    #[tokio::test]
    async fn studio_server_guards_daemon_control_and_reports_client_errors() {
        let tmp = TempDir::new().expect("tempdir");
        let (addr, tok, handle) = spawn_studio_server(StudioServerConfig {
            bind_addr: "0.0.0.0:0".parse().unwrap(),
            socket_path: tmp.path().join("missing.sock"),
            default_model: "gemma4:e4b-it-qat".to_string(),
            auto_start_daemon: false,
            auth_token: Some("remote-token".to_string()),
            open_browser: false,
            web_only: true,
            initial_workspace: Some(tmp.path().to_path_buf()),
        })
        .await
        .expect("spawn studio remoto");
        assert_eq!(tok, "remote-token");

        let stop = http_raw_call(
            addr,
            "POST /api/daemon/stop HTTP/1.1\r\nHost: 127.0.0.1\r\nX-Corvus-Token: remote-token\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        )
        .await;
        assert!(
            stop.starts_with("HTTP/1.1 403"),
            "detener corvusd desde un cliente remoto debe ser 403: {stop}"
        );

        let ensure = http_raw_call(
            addr,
            "POST /api/daemon/ensure HTTP/1.1\r\nHost: 127.0.0.1\r\nX-Corvus-Token: remote-token\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        )
        .await;
        assert!(
            ensure.starts_with("HTTP/1.1 403"),
            "arrancar corvusd desde un cliente remoto debe ser 403: {ensure}"
        );

        let missing_path = http_raw_call(
            addr,
            "GET /api/fs/read HTTP/1.1\r\nHost: 127.0.0.1\r\nX-Corvus-Token: remote-token\r\nConnection: close\r\n\r\n",
        )
        .await;
        assert!(
            missing_path.starts_with("HTTP/1.1 400"),
            "faltar el parámetro 'path' debe ser 400, no 500: {missing_path}"
        );

        let state = http_raw_call(
            addr,
            "GET /api/state HTTP/1.1\r\nHost: 127.0.0.1\r\nX-Corvus-Token: remote-token\r\nConnection: close\r\n\r\n",
        )
        .await;
        assert!(state.starts_with("HTTP/1.1 200"));
        assert!(
            state.contains("\"daemon_error\":\""),
            "el estado debe exponer el fallo de corvusd en vez de una UI vacía: {state}"
        );

        handle.abort();
    }

    #[tokio::test]
    async fn studio_server_confines_tree_and_children_to_granted_root() {
        let tmp = TempDir::new().expect("tempdir");
        let ws = tmp.path().join("proyecto");
        let sub = ws.join("src");
        let other = tmp.path().join("otro_dir");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        std::fs::write(sub.join("main.rs"), "fn main() {}\n").unwrap();

        let (addr, tok, handle) = spawn_studio_server(StudioServerConfig {
            bind_addr: "127.0.0.1:0".parse().unwrap(),
            socket_path: tmp.path().join("no.sock"),
            default_model: "gemma4:e4b-it-qat".to_string(),
            auto_start_daemon: false,
            auth_token: None,
            open_browser: false,
            web_only: true,
            initial_workspace: Some(ws.clone()),
        })
        .await
        .expect("spawn studio");

        // Subir a '..' o apuntar a '/' queda bloqueado
        for bad in ["..", "/", "/etc", &tmp.path().display().to_string()] {
            let r1 = http_raw_call(
                addr,
                &format!(
                    "GET /api/fs/children?path={bad} HTTP/1.1\r\nHost: 127.0.0.1\r\nX-Corvus-Token: {tok}\r\nConnection: close\r\n\r\n"
                ),
            )
            .await;
            assert!(
                !r1.starts_with("HTTP/1.1 200 OK"),
                "children debe bloquear {bad}: {r1}"
            );

            let r2 = http_raw_call(
                addr,
                &format!(
                    "GET /api/fs/tree?path={bad} HTTP/1.1\r\nHost: 127.0.0.1\r\nX-Corvus-Token: {tok}\r\nConnection: close\r\n\r\n"
                ),
            )
            .await;
            assert!(
                !r2.starts_with("HTTP/1.1 200 OK"),
                "tree debe bloquear {bad}: {r2}"
            );
        }

        // Hijo directo dentro del workspace sí responde con main.rs
        let ok_children = http_raw_call(
            addr,
            &format!(
                "GET /api/fs/children?path={} HTTP/1.1\r\nHost: 127.0.0.1\r\nX-Corvus-Token: {tok}\r\nConnection: close\r\n\r\n",
                sub.display()
            ),
        )
        .await;
        assert!(ok_children.starts_with("HTTP/1.1 200 OK"));
        assert!(ok_children.contains("main.rs"));

        // Cambio explícito vía POST /api/workspace/open sí abre el nuevo proyecto en modo local
        let open_body = serde_json::json!({ "path": other.display().to_string() }).to_string();
        let open_resp = http_raw_call(
            addr,
            &format!(
                "POST /api/workspace/open HTTP/1.1\r\nHost: 127.0.0.1\r\nX-Corvus-Token: {tok}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{open_body}",
                open_body.len()
            ),
        )
        .await;
        assert!(open_resp.starts_with("HTTP/1.1 200 OK"));
        assert!(open_resp.contains("otro_dir"));

        handle.abort();
    }

    #[tokio::test]
    async fn studio_server_forwards_chat_attachments_images_tool_toggles_and_traces() {
        let tmp = TempDir::new().expect("tempdir");
        let ws = tmp.path().join("ws");
        std::fs::create_dir_all(ws.join(".git")).unwrap();
        std::fs::create_dir_all(ws.join("src")).unwrap();
        std::fs::write(ws.join("src/lib.rs"), "fn a() {}\nfn b() {}\nfn c() {}\n").unwrap();

        let sock_path = tmp.path().join("mock-adv-chat.sock");
        let listener = UnixListener::bind(&sock_path).expect("bind unix");
        let mock_sid = SessionId::new();
        let captured_prompt = Arc::new(Mutex::new(String::new()));
        let captured_images = Arc::new(Mutex::new(Vec::<String>::new()));
        let captured_tools = Arc::new(Mutex::new(None::<Vec<String>>));
        let cp_p = Arc::clone(&captured_prompt);
        let cp_i = Arc::clone(&captured_images);
        let cp_t = Arc::clone(&captured_tools);

        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let cp_p = Arc::clone(&cp_p);
                let cp_i = Arc::clone(&cp_i);
                let cp_t = Arc::clone(&cp_t);
                tokio::spawn(async move {
                    let (r, mut w) = stream.into_split();
                    let mut lines = BufReader::new(r).lines();
                    if let Ok(Some(line)) = lines.next_line().await {
                        let req: IpcRequest = serde_json::from_str(&line).expect("req json");
                        let resp = match req {
                            IpcRequest::CreateSession {
                                repo_path, model, ..
                            } => IpcResponse::ok(IpcPayload::SessionCreated(
                                corvus_core::SessionSummary {
                                    session_id: mock_sid,
                                    repo_path,
                                    worktree_path: PathBuf::from("/tmp/wt-adv"),
                                    branch_name: "corvus/adv".to_string(),
                                    model,
                                    profile: CapabilityProfile::LocalCompact,
                                    network_policy: NetworkPolicy::DenyAll,
                                    status: corvus_core::SessionStatus::Active,
                                    created_at: chrono::Utc::now(),
                                },
                            )),
                            IpcRequest::SendPromptAdvanced {
                                session_id,
                                prompt,
                                images,
                                enabled_tools,
                                ..
                            } => {
                                *cp_p.lock().unwrap() = prompt;
                                *cp_i.lock().unwrap() = images;
                                *cp_t.lock().unwrap() = enabled_tools;
                                IpcResponse::ok(IpcPayload::PromptCompleted {
                                    session_id,
                                    response: "Analizado archivo y foto.".to_string(),
                                    iterations: 1,
                                    total_tokens: 80,
                                    tripped_breaker: None,
                                    diff: corvus_core::DiffSummary::default(),
                                })
                            }
                            IpcRequest::GetEvents { session_id, .. } => {
                                IpcResponse::ok(IpcPayload::Events(vec![
                                    corvus_core::AgentEventEnvelope::new(
                                        session_id,
                                        AgentEvent::AgentThinking {
                                            iteration: 1,
                                            content: "Razonamiento paso a paso".to_string(),
                                        },
                                    ),
                                ]))
                            }
                            _ => IpcResponse::ok(IpcPayload::Pong),
                        };
                        let mut out = serde_json::to_string(&resp).unwrap();
                        out.push('\n');
                        let _ = w.write_all(out.as_bytes()).await;
                    }
                });
            }
        });

        let (addr, tok, handle) = spawn_studio_server(StudioServerConfig {
            bind_addr: "127.0.0.1:0".parse().unwrap(),
            socket_path: sock_path,
            default_model: "gemma4:e4b-it-qat".to_string(),
            auto_start_daemon: false,
            auth_token: None,
            open_browser: false,
            web_only: true,
            initial_workspace: Some(ws.clone()),
        })
        .await
        .expect("spawn studio");

        let req_body = serde_json::json!({
            "prompt": "Revisa estas líneas",
            "agent_mode": "single",
            "enabled_tools": ["read_file", "git_diff"],
            "attachments": [
                {
                    "kind": "file_ref",
                    "name": "lib.rs",
                    "path": ws.join("src/lib.rs").display().to_string(),
                    "start_line": 2,
                    "end_line": 3,
                    "language": "Rust"
                },
                {
                    "kind": "image",
                    "name": "captura.png",
                    "mime": "image/png",
                    "base64": "data:image/png;base64,QUJDRA=="
                }
            ]
        })
        .to_string();

        let post_resp = http_raw_call(
            addr,
            &format!(
                "POST /api/chat/prompt HTTP/1.1\r\nHost: 127.0.0.1\r\nX-Corvus-Token: {tok}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{req_body}",
                req_body.len()
            ),
        )
        .await;
        assert!(post_resp.starts_with("HTTP/1.1 200 OK"));
        let (_, json_str) = post_resp.split_once("\r\n\r\n").unwrap();
        let created: serde_json::Value = serde_json::from_str(json_str).unwrap();
        let job_id = created["job_id"].as_str().unwrap();

        let mut finished = None;
        for _ in 0..40 {
            tokio::time::sleep(std::time::Duration::from_millis(30)).await;
            let poll = http_raw_call(
                addr,
                &format!(
                    "GET /api/jobs?id={job_id} HTTP/1.1\r\nHost: 127.0.0.1\r\nX-Corvus-Token: {tok}\r\nConnection: close\r\n\r\n"
                ),
            )
            .await;
            let (_, body) = poll.split_once("\r\n\r\n").unwrap();
            let job_json: serde_json::Value = serde_json::from_str(body).unwrap();
            if job_json["status"] == "done" {
                finished = Some(job_json);
                break;
            }
        }

        let done = finished.expect("job completo");
        assert_eq!(done["response"], "Analizado archivo y foto.");
        assert_eq!(done["thinking"][0], "[Turno #1] Razonamiento paso a paso");

        let prompt_seen = captured_prompt.lock().unwrap().clone();
        assert!(prompt_seen.contains("src/lib.rs (L2-L3)"));
        assert!(prompt_seen.contains("fn b() {}"));
        assert!(!prompt_seen.contains("fn a() {}"));
        assert_eq!(
            *captured_images.lock().unwrap(),
            vec!["QUJDRA==".to_string()]
        );
        assert_eq!(
            *captured_tools.lock().unwrap(),
            Some(vec!["read_file".to_string(), "git_diff".to_string()])
        );

        handle.abort();
    }

    #[tokio::test]
    async fn studio_server_blocks_path_traversal_sensitive_files_and_cross_origin_csrf() {
        let tmp = TempDir::new().expect("tempdir");
        let ws = tmp.path().join("ws");
        std::fs::create_dir_all(ws.join(".git")).expect("mkdir .git");
        std::fs::write(ws.join(".git/config"), "[core]\n").expect("write git config");
        std::fs::write(ws.join("inside.rs"), "pub fn ok() {}\n").expect("write inside.rs");
        std::fs::write(tmp.path().join("outside.txt"), "SECRETO_EXTERNO\n").expect("write outside");

        let (addr, token, handle) = spawn_studio_server(StudioServerConfig {
            bind_addr: "127.0.0.1:0".parse().unwrap(),
            socket_path: tmp.path().join("missing.sock"),
            default_model: "gemma4:e4b-it-qat".to_string(),
            auto_start_daemon: false,
            auth_token: None,
            open_browser: false,
            web_only: true,
            initial_workspace: Some(ws.clone()),
        })
        .await
        .expect("spawn studio with ephemeral token");
        assert_eq!(token.len(), 64);

        // Security headers must be present on SPA response
        let root_resp = http_raw_call(
            addr,
            "GET / HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n",
        )
        .await;
        assert!(root_resp.contains("Content-Security-Policy: default-src 'self'"));
        assert!(root_resp.contains("X-Frame-Options: DENY"));
        assert!(root_resp.contains("X-Content-Type-Options: nosniff"));

        // DNS rebinding Host header -> 403 Forbidden
        let rebind_resp = http_raw_call(
            addr,
            "GET / HTTP/1.1\r\nHost: attacker.example:7878\r\nConnection: close\r\n\r\n",
        )
        .await;
        assert!(rebind_resp.starts_with("HTTP/1.1 403 Forbidden"));

        // Cross-origin CSRF Origin -> 403 Forbidden
        let csrf_resp = http_raw_call(
            addr,
            &format!(
                "GET /api/state HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nOrigin: https://evil.example\r\nX-Corvus-Token: {token}\r\nConnection: close\r\n\r\n",
                addr.port()
            ),
        )
        .await;
        assert!(csrf_resp.starts_with("HTTP/1.1 403 Forbidden"));

        // Path traversal /etc/passwd & ../outside.txt & .git/config -> blocked (500 error)
        for forbidden in [
            "/etc/passwd",
            &tmp.path().join("outside.txt").display().to_string(),
            "../outside.txt",
            ".git/config",
        ] {
            let req = format!(
                "GET /api/fs/read?path={forbidden} HTTP/1.1\r\nHost: 127.0.0.1\r\nX-Corvus-Token: {token}\r\nConnection: close\r\n\r\n"
            );
            let resp = http_raw_call(addr, &req).await;
            assert!(
                !resp.starts_with("HTTP/1.1 200 OK"),
                "debe bloquear lectura prohibida de {forbidden}: {resp}"
            );
            assert!(!resp.contains("SECRETO_EXTERNO"));
        }

        // Write outside workspace -> blocked
        let evil_write = serde_json::json!({
            "path": tmp.path().join("pwn.txt").display().to_string(),
            "content": "hacked"
        })
        .to_string();
        let write_req = format!(
            "POST /api/fs/write HTTP/1.1\r\nHost: 127.0.0.1\r\nX-Corvus-Token: {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            evil_write.len(),
            evil_write
        );
        let write_resp = http_raw_call(addr, &write_req).await;
        assert!(!write_resp.starts_with("HTTP/1.1 200 OK"));
        assert!(!tmp.path().join("pwn.txt").exists());

        // Legitimate read inside workspace -> 200 OK
        let ok_req = format!(
            "GET /api/fs/read?path={} HTTP/1.1\r\nHost: 127.0.0.1\r\nX-Corvus-Token: {token}\r\nConnection: close\r\n\r\n",
            ws.join("inside.rs").display()
        );
        let ok_resp = http_raw_call(addr, &ok_req).await;
        assert!(ok_resp.starts_with("HTTP/1.1 200 OK"));
        assert!(ok_resp.contains("pub fn ok()"));

        handle.abort();
    }

    #[test]
    fn studio_ui_and_backend_coherence_validator() {
        for tool in [
            "read_file",
            "write_file",
            "list_files",
            "run_in_sandbox",
            "git_diff",
        ] {
            let marker = format!("key: '{tool}'");
            assert!(
                STUDIO_HTML.contains(&marker),
                "El panel de herramientas UI debe declarar '{tool}'"
            );
        }

        let lower = STUDIO_HTML.to_ascii_lowercase();
        for forbidden_attr in [
            "onclick=",
            "oninput=",
            "onchange=",
            "onkeydown=",
            "onsubmit=",
            "ondragover=",
            "ondrop=",
        ] {
            assert!(
                !lower.contains(forbidden_attr),
                "La UI no debe usar atributos inline '{forbidden_attr}'"
            );
        }

        assert!(
            !STUDIO_HTML.contains("alert("),
            "La UI no debe usar alert()"
        );
        assert!(
            !STUDIO_HTML.contains("confirm("),
            "La UI no debe usar confirm()"
        );
        assert!(
            !STUDIO_HTML.contains("window.prompt("),
            "La UI no debe usar window.prompt()"
        );
        assert!(
            STUDIO_HTML.contains("!navigator.userAgent.includes('CorvusADE/')"),
            "El registro del Service Worker debe estar desactivado dentro de CorvusADE/"
        );
        assert!(
            !STUDIO_HTML.contains(".msg-card {"),
            "El chat debe usar el diseño plano moderno .chat-turn y no burbujas .msg-card"
        );
        assert!(
            !STUDIO_HTML.contains(r#"data-theme="OrcaDark""#),
            "El tema por defecto no debe seguir siendo OrcaDark"
        );
        assert!(
            STUDIO_HTML.contains(r#"data-theme="BohemianEspresso""#),
            "La UI debe usar BohemianEspresso como tema por defecto"
        );
        assert!(PWA_MANIFEST.contains("#17120f"));
        assert!(PWA_MANIFEST.contains("#d97248"));
        assert!(PWA_MANIFEST.contains("Bohemian Zero-Trust Studio"));
        for theme in [
            "BohemianEspresso",
            "BohemianTerracottaDusk",
            "BohemianVelvetIndigo",
            "BohemianParchment",
            "BohemianSageStudio",
            "BohemianOchreSun",
        ] {
            assert!(
                STUDIO_HTML.contains(theme),
                "La UI debe incluir la tonalidad Bohemian '{theme}'"
            );
        }
        for marker in [
            "chat-turn",
            "think-block",
            "Accounts",
            "Extensions",
            "/api/accounts",
            "/api/extensions",
            "color-scheme: dark",
            "appearance: none",
            ".select option",
            "opencode",
            "acct-save-test",
            "acct-preset",
            "History",
            "open-history-session",
            "create-checkpoint",
            "rollback-checkpoint",
            "/api/chat/messages",
            "/api/checkpoints/create",
            "needs-you",
            "jump-palette",
            "ai-commit-draft",
            "toggle-chat-terminal",
            "design-send-chat",
            "bohemian-swatch",
            "init-workspace-git",
            "/api/git/commit",
            "/api/workspace/init-git",
            "new-terminal",
            "new-url-preview",
            "preview-file",
            "/api/terminal/spawn",
            "/api/preview/html",
            "/api/system/open-url",
            "sandbox=\"allow-scripts allow-forms allow-modals allow-popups\"",
        ] {
            assert!(
                STUDIO_HTML.contains(marker),
                "La UI debe contener el componente actualizado '{marker}'"
            );
        }

        let mut actions = HashSet::new();
        let mut cursor = 0usize;
        let needle = "data-act=\"";
        while let Some(pos) = STUDIO_HTML[cursor..].find(needle) {
            let start = cursor + pos + needle.len();
            if let Some(end_rel) = STUDIO_HTML[start..].find('"') {
                actions.insert(&STUDIO_HTML[start..start + end_rel]);
                cursor = start + end_rel + 1;
            } else {
                break;
            }
        }
        assert!(
            actions.len() >= 80,
            "Se esperaban >= 80 acciones data-act declaradas, encontradas {}",
            actions.len()
        );
        for act in actions {
            let case_arm = format!("case '{act}':");
            assert!(
                STUDIO_HTML.contains(&case_arm),
                "Acción data-act='{act}' sin manejador '{case_arm}' en el script"
            );
        }
    }

    #[test]
    fn reconcile_job_trace_clears_running_states_on_completion_and_block() {
        let sid = SessionId::new();
        let started = chrono::Utc::now() - chrono::Duration::seconds(2);
        let events = vec![
            corvus_core::AgentEventEnvelope::new(
                sid,
                AgentEvent::ToolCallRequested {
                    tool_name: "read_file".to_string(),
                    arguments_preview: "{}".to_string(),
                },
            ),
            corvus_core::AgentEventEnvelope::new(
                sid,
                AgentEvent::ToolCallCompleted {
                    tool_name: "read_file".to_string(),
                    success: true,
                    output_preview: "ok".to_string(),
                },
            ),
            corvus_core::AgentEventEnvelope::new(
                sid,
                AgentEvent::ToolCallRequested {
                    tool_name: "write_file".to_string(),
                    arguments_preview: "{}".to_string(),
                },
            ),
            corvus_core::AgentEventEnvelope::new(
                sid,
                AgentEvent::ToolCallBlocked {
                    tool_name: "write_file".to_string(),
                    reason: "Herramienta desactivada".to_string(),
                },
            ),
        ];

        let existing = vec![JobTraceStep {
            kind: "phase".to_string(),
            title: "Fan-Out Paralelo".to_string(),
            detail: "2 candidatos".to_string(),
            status: "running".to_string(),
        }];

        let (steps, _) =
            reconcile_job_trace_from_events(events, started, existing, Vec::new(), JobStatus::Done);
        assert!(
            steps.iter().all(|s| s.status != "running"),
            "No deben quedar pasos 'running' cuando el job termina: {steps:?}"
        );
        assert!(
            steps
                .iter()
                .any(|s| s.title == "Tool → read_file" && s.status == "done")
        );
        assert!(
            steps
                .iter()
                .any(|s| s.title == "Tool → write_file" && s.status == "warn")
        );
        assert!(
            steps
                .iter()
                .any(|s| s.title == "Fan-Out Paralelo" && s.status == "done")
        );
    }

    #[test]
    fn validate_git_repo_for_agent_reports_detected_subrepos() {
        let tmp = TempDir::new().expect("tempdir");
        let subrepo = tmp.path().join("demo-app");
        std::fs::create_dir_all(subrepo.join(".git")).expect("mkdir .git");
        std::fs::create_dir_all(tmp.path().join(".hidden-git/.git")).expect("mkdir .hidden");

        let err = validate_git_repo_for_agent(tmp.path())
            .expect_err("La raíz sin .git debe devolver error guiado");
        let msg = format!("{err:#}");
        assert!(msg.contains("Git worktrees"), "mensaje inesperado: {msg}");
        assert!(msg.contains("demo-app"), "debe listar demo-app: {msg}");
        assert!(
            !msg.contains(".hidden-git"),
            "no debe listar directorios ocultos: {msg}"
        );
        assert!(validate_git_repo_for_agent(&subrepo).is_ok());
    }

    #[test]
    fn pkce_s256_challenge_matches_rfc_7636_vector() {
        // Vector oficial del Apéndice B del RFC 7636.
        let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
        let expected = "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM";
        assert_eq!(sha256_pkce_challenge(verifier), expected);
    }

    #[tokio::test]
    async fn studio_server_blocks_remote_stdio_sandbox_and_oauth_actions() {
        let tmp = TempDir::new().expect("tempdir");
        let (addr, _tok, handle) = spawn_studio_server(StudioServerConfig {
            bind_addr: "0.0.0.0:0".parse().unwrap(),
            socket_path: tmp.path().join("no.sock"),
            default_model: "gemma4:e4b-it-qat".to_string(),
            auto_start_daemon: false,
            auth_token: Some("sec05-tok".to_string()),
            open_browser: false,
            web_only: true,
            initial_workspace: Some(tmp.path().to_path_buf()),
        })
        .await
        .expect("spawn remote studio");

        let connect_addr: SocketAddr = format!("127.0.0.1:{}", addr.port()).parse().unwrap();

        let cases: Vec<(&str, String)> = vec![
            (
                "/api/extensions/mcp",
                serde_json::json!({
                    "id": "fs",
                    "name": "Filesystem",
                    "enabled": true,
                    "transport": { "type": "stdio", "command": "npx", "args": [], "env": {} }
                })
                .to_string(),
            ),
            (
                "/api/extensions/mcp",
                serde_json::json!({
                    "id": "fs-http",
                    "name": "HTTP MCP",
                    "enabled": true,
                    "transport": { "type": "http", "url": "http://127.0.0.1:9000/mcp", "headers": {} }
                })
                .to_string(),
            ),
            (
                "/api/extensions/mcp/probe",
                serde_json::json!({ "id": "fs-http" }).to_string(),
            ),
            (
                "/api/extensions/mcp/import",
                serde_json::json!({ "raw_json": "{}" }).to_string(),
            ),
            (
                "/api/extensions/tool",
                serde_json::json!({
                    "id": "custom1",
                    "name": "custom1",
                    "description": "demo",
                    "parameters_schema": {"type": "object"},
                    "enabled": true,
                    "kind": { "type": "sandbox_command", "command": "/bin/echo", "args_template": ["hi"] }
                })
                .to_string(),
            ),
            (
                "/api/extensions/tool",
                serde_json::json!({
                    "id": "custom-http",
                    "name": "custom_http",
                    "description": "http demo",
                    "parameters_schema": {"type": "object"},
                    "enabled": true,
                    "kind": { "type": "http_endpoint", "method": "GET", "url_template": "http://127.0.0.1:8080/health", "headers": {} }
                })
                .to_string(),
            ),
            (
                "/api/accounts/oauth/start",
                serde_json::json!({
                    "account_id": "gemini",
                    "provider": "gemini",
                    "authorize_url": "https://accounts.google.com/o/oauth2/v2/auth",
                    "token_url": "https://oauth2.googleapis.com/token",
                    "client_id": "demo-client"
                })
                .to_string(),
            ),
            (
                "/api/accounts/cli-login",
                serde_json::json!({ "id": "claude" }).to_string(),
            ),
            (
                "/api/workspace/create",
                serde_json::json!({
                    "parent_dir": tmp.path().display().to_string(),
                    "name": "nuevo",
                    "init_git": false,
                    "write_policy": false
                })
                .to_string(),
            ),
            ("/api/desktop/install", "{}".to_string()),
            (
                "/api/ipc",
                serde_json::json!({
                    "payload": {
                        "op": "mcp_import_json",
                        "args": { "raw_json": "{}" }
                    }
                })
                .to_string(),
            ),
            (
                "/api/ipc",
                serde_json::json!({ "payload": { "op": "shutdown" } }).to_string(),
            ),
            (
                "/api/ipc",
                serde_json::json!({
                    "payload": {
                        "op": "vault_set",
                        "args": { "name": "k", "value": "v", "allowed_hosts": [] }
                    }
                })
                .to_string(),
            ),
            (
                "/api/ipc",
                serde_json::json!({
                    "payload": {
                        "op": "mcp_server_upsert",
                        "args": {
                            "server": {
                                "id": "http-mcp",
                                "name": "http-mcp",
                                "enabled": true,
                                "transport": { "type": "http", "url": "http://127.0.0.1:9000", "headers": {} }
                            }
                        }
                    }
                })
                .to_string(),
            ),
            ("/api/workspace/init-git", "{}".to_string()),
        ];

        for (path, body) in cases {
            let raw = format!(
                "POST {path} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nX-Corvus-Token: sec05-tok\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                addr.port(),
                body.len()
            );
            let resp = http_raw_call(connect_addr, &raw).await;
            assert!(
                resp.starts_with("HTTP/1.1 403 Forbidden"),
                "Se esperaba 403 Forbidden para {path} en modo remoto, recibido:\n{resp}"
            );
        }

        handle.abort();
    }

    #[test]
    fn parse_github_remote_slug_strips_credentials_and_handles_https_and_ssh() {
        assert_eq!(
            parse_github_remote_slug("https://user:secret_pat@github.com/acme/corvus.git"),
            Some("acme/corvus".to_string())
        );
        assert_eq!(
            parse_github_remote_slug("git@github.com:acme/corvus.git"),
            Some("acme/corvus".to_string())
        );
        assert_eq!(
            parse_github_remote_slug("https://gitlab.com/acme/corvus.git"),
            None
        );
    }

    #[tokio::test]
    async fn studio_server_initializes_git_and_commits_locally_without_pushing() {
        let tmp = TempDir::new().expect("tempdir");
        let ws = tmp.path().join("folder-ws");
        std::fs::create_dir_all(&ws).expect("mkdir");
        std::fs::write(ws.join("notes.txt"), "borrador inicial\n").expect("write notes");

        let (addr, tok, handle) = spawn_studio_server(StudioServerConfig {
            bind_addr: "127.0.0.1:0".parse().unwrap(),
            socket_path: tmp.path().join("missing.sock"),
            default_model: "gemma4:e4b-it-qat".to_string(),
            auto_start_daemon: false,
            auth_token: None,
            open_browser: false,
            web_only: true,
            initial_workspace: Some(ws.clone()),
        })
        .await
        .expect("spawn studio");

        // 1. State reports folder workspace (workspace_is_git = false)
        let st_resp = http_raw_call(
            addr,
            &format!(
                "GET /api/state HTTP/1.1\r\nHost: 127.0.0.1\r\nX-Corvus-Token: {tok}\r\nConnection: close\r\n\r\n"
            ),
        )
        .await;
        assert!(st_resp.starts_with("HTTP/1.1 200 OK"));
        assert!(st_resp.contains("\"workspace_is_git\":false"));

        // 2. POST /api/workspace/init-git initializes git & policy safely
        let init_resp = http_raw_call(
            addr,
            &format!(
                "POST /api/workspace/init-git HTTP/1.1\r\nHost: 127.0.0.1\r\nX-Corvus-Token: {tok}\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}"
            ),
        )
        .await;
        assert!(init_resp.starts_with("HTTP/1.1 200 OK"));
        assert!(init_resp.contains("\"workspace_is_git\":true"));
        assert!(ws.join(".git").exists());

        // 3. Empty commit message is rejected; valid message creates local commit
        let empty_body = serde_json::json!({ "message": "   " }).to_string();
        let empty_resp = http_raw_call(
            addr,
            &format!(
                "POST /api/git/commit HTTP/1.1\r\nHost: 127.0.0.1\r\nX-Corvus-Token: {tok}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{empty_body}",
                empty_body.len()
            ),
        )
        .await;
        assert!(!empty_resp.starts_with("HTTP/1.1 200 OK"));

        let commit_body = serde_json::json!({
            "message": "feat: añadir notas iniciales",
            "stage_all": true
        })
        .to_string();
        let commit_resp = http_raw_call(
            addr,
            &format!(
                "POST /api/git/commit HTTP/1.1\r\nHost: 127.0.0.1\r\nX-Corvus-Token: {tok}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{commit_body}",
                commit_body.len()
            ),
        )
        .await;
        assert!(
            commit_resp.starts_with("HTTP/1.1 200 OK"),
            "Se esperaba 200 OK en commit local: {commit_resp}"
        );
        assert!(commit_resp.contains("\"ok\":true"));

        handle.abort();
    }

    fn extract_csp_nonce(resp: &str) -> String {
        let marker = "script-src 'self' 'nonce-";
        let start = resp.find(marker).expect("CSP debe incluir nonce") + marker.len();
        let end = resp[start..].find('\'').expect("fin de nonce");
        resp[start..start + end].to_string()
    }

    #[tokio::test]
    async fn studio_server_csp_nonce_per_request_and_api_script_none() {
        let tmp = TempDir::new().expect("tempdir");
        let (addr, tok, handle) = spawn_studio_server(StudioServerConfig {
            bind_addr: "127.0.0.1:0".parse().unwrap(),
            socket_path: tmp.path().join("missing.sock"),
            default_model: "gemma4:e4b-it-qat".to_string(),
            auto_start_daemon: false,
            auth_token: None,
            open_browser: false,
            web_only: true,
            initial_workspace: Some(tmp.path().to_path_buf()),
        })
        .await
        .expect("spawn studio");

        let resp1 = http_raw_call(
            addr,
            "GET / HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n",
        )
        .await;
        let resp2 = http_raw_call(
            addr,
            "GET / HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n",
        )
        .await;

        assert!(resp1.starts_with("HTTP/1.1 200 OK"));
        assert!(!resp1.contains("script-src 'self' 'unsafe-inline'"));
        let nonce1 = extract_csp_nonce(&resp1);
        let nonce2 = extract_csp_nonce(&resp2);
        assert_eq!(nonce1.len(), 64);
        assert_ne!(nonce1, nonce2);

        let (_, body1) = resp1.split_once("\r\n\r\n").expect("split html");
        assert!(body1.contains(&format!("<script nonce=\"{nonce1}\">")));
        assert!(!body1.contains("<script>"));
        assert!(!body1.contains("cifrado en permisos"));

        // API and non-HTML responses must lock script-src to 'none'
        let api_resp = http_raw_call(
            addr,
            &format!(
                "GET /api/state HTTP/1.1\r\nHost: 127.0.0.1\r\nX-Corvus-Token: {tok}\r\nConnection: close\r\n\r\n"
            ),
        )
        .await;
        assert!(api_resp.starts_with("HTTP/1.1 200 OK"));
        assert!(api_resp.contains("script-src 'none'"));

        // Missing Host header on loopback -> 403 Forbidden
        let no_host = http_raw_call(addr, "GET / HTTP/1.0\r\nConnection: close\r\n\r\n").await;
        assert!(no_host.starts_with("HTTP/1.1 403 Forbidden"));

        // Sanitized 500 JSON must not leak host path or filename
        let secret_marker = "nombre_super_secreto_no_filtrar.rs";
        let err_resp = http_raw_call(
            addr,
            &format!(
                "GET /api/fs/read?path={secret_marker} HTTP/1.1\r\nHost: 127.0.0.1\r\nX-Corvus-Token: {tok}\r\nConnection: close\r\n\r\n"
            ),
        )
        .await;
        assert!(err_resp.starts_with("HTTP/1.1 500 Internal Server Error"));
        assert!(!err_resp.contains(secret_marker));
        assert!(!err_resp.contains(&tmp.path().display().to_string()));
        assert!(err_resp.contains(r#"{"error":"Error interno del servidor"}"#));

        handle.abort();
    }

    #[tokio::test]
    async fn studio_server_enforces_workspace_create_and_chat_repo_confinement_and_remote_ipc_allowlist()
     {
        let tmp = TempDir::new().expect("tempdir");
        let ws = tmp.path().join("ws");
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(ws.join(".git")).unwrap();
        std::fs::create_dir_all(outside.join(".git")).unwrap();

        let sock_path = tmp.path().join("mock-allowlist.sock");
        let listener = UnixListener::bind(&sock_path).expect("bind unix");
        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let (r, mut w) = stream.into_split();
                    let mut lines = BufReader::new(r).lines();
                    if let Ok(Some(line)) = lines.next_line().await {
                        let req: IpcRequest = serde_json::from_str(&line).expect("req json");
                        let resp = match req {
                            IpcRequest::Ping => IpcResponse::ok(IpcPayload::Pong),
                            _ => IpcResponse::ok(IpcPayload::Sessions(vec![])),
                        };
                        let mut out = serde_json::to_string(&resp).unwrap();
                        out.push('\n');
                        let _ = w.write_all(out.as_bytes()).await;
                    }
                });
            }
        });

        // 1. Loopback server checks workspace/create & chat/prompt repo_path confinement
        let (local_addr, local_tok, local_handle) = spawn_studio_server(StudioServerConfig {
            bind_addr: "127.0.0.1:0".parse().unwrap(),
            socket_path: sock_path.clone(),
            default_model: "gemma4:e4b-it-qat".to_string(),
            auto_start_daemon: false,
            auth_token: None,
            open_browser: false,
            web_only: true,
            initial_workspace: Some(ws.clone()),
        })
        .await
        .expect("spawn local");

        let etc_ws = serde_json::json!({
            "parent_dir": "/etc",
            "name": "evil",
            "init_git": false,
            "write_policy": false
        })
        .to_string();
        let etc_resp = http_raw_call(
            local_addr,
            &format!(
                "POST /api/workspace/create HTTP/1.1\r\nHost: 127.0.0.1\r\nX-Corvus-Token: {local_tok}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{etc_ws}",
                etc_ws.len()
            ),
        )
        .await;
        assert!(etc_resp.starts_with("HTTP/1.1 403 Forbidden"));

        let dot_ws = serde_json::json!({
            "parent_dir": tmp.path().display().to_string(),
            "name": ".ssh",
            "init_git": false,
            "write_policy": false
        })
        .to_string();
        let dot_resp = http_raw_call(
            local_addr,
            &format!(
                "POST /api/workspace/create HTTP/1.1\r\nHost: 127.0.0.1\r\nX-Corvus-Token: {local_tok}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{dot_ws}",
                dot_ws.len()
            ),
        )
        .await;
        assert!(!dot_resp.starts_with("HTTP/1.1 200 OK"));
        assert!(!tmp.path().join(".ssh").exists());

        let escape_chat = serde_json::json!({
            "repo_path": outside.display().to_string(),
            "prompt": "hola"
        })
        .to_string();
        let escape_resp = http_raw_call(
            local_addr,
            &format!(
                "POST /api/chat/prompt HTTP/1.1\r\nHost: 127.0.0.1\r\nX-Corvus-Token: {local_tok}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{escape_chat}",
                escape_chat.len()
            ),
        )
        .await;
        assert!(escape_resp.starts_with("HTTP/1.1 403 Forbidden"));

        local_handle.abort();

        // 2. Remote server allows safe read/chat IPC operations and rejects privileged ones
        let (rem_addr, _rem_tok, rem_handle) = spawn_studio_server(StudioServerConfig {
            bind_addr: "0.0.0.0:0".parse().unwrap(),
            socket_path: sock_path,
            default_model: "gemma4:e4b-it-qat".to_string(),
            auto_start_daemon: false,
            auth_token: Some("allow-tok".to_string()),
            open_browser: false,
            web_only: true,
            initial_workspace: Some(ws),
        })
        .await
        .expect("spawn remote");
        let rem_connect: SocketAddr = format!("127.0.0.1:{}", rem_addr.port()).parse().unwrap();

        let ping_body = serde_json::json!({ "payload": { "op": "ping" } }).to_string();
        let ping_resp = http_raw_call(
            rem_connect,
            &format!(
                "POST /api/ipc HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nX-Corvus-Token: allow-tok\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{ping_body}",
                rem_addr.port(),
                ping_body.len()
            ),
        )
        .await;
        assert!(ping_resp.starts_with("HTTP/1.1 200 OK"));

        for blocked_op in [
            serde_json::json!({ "op": "shutdown" }),
            serde_json::json!({ "op": "vault_set", "args": { "name": "x", "value": "y", "allowed_hosts": [] } }),
            serde_json::json!({ "op": "account_delete", "args": { "account_id": "openai" } }),
            serde_json::json!({ "op": "skill_run", "args": { "name": "s", "input": "{}", "session_id": null } }),
            serde_json::json!({ "op": "dag_run", "args": { "session_id": SessionId::new(), "pipeline_toml": "" } }),
            serde_json::json!({ "op": "remote_start_pairing", "args": { "ttl_secs": 60 } }),
            serde_json::json!({ "op": "remote_revoke_device", "args": { "device_id": "d1" } }),
        ] {
            let body = serde_json::json!({ "payload": blocked_op }).to_string();
            let resp = http_raw_call(
                rem_connect,
                &format!(
                    "POST /api/ipc HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nX-Corvus-Token: allow-tok\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    rem_addr.port(),
                    body.len()
                ),
            )
            .await;
            assert!(
                resp.starts_with("HTTP/1.1 403 Forbidden"),
                "Debe rechazar IPC remoto {body}: {resp}"
            );
        }

        rem_handle.abort();
    }

    #[test]
    fn oauth_endpoint_validation_rejects_prefix_spoofing_and_non_loopback_http() {
        assert!(is_safe_oauth_endpoint(
            "https://accounts.google.com/o/oauth2/v2/auth"
        ));
        assert!(is_safe_oauth_endpoint("http://127.0.0.1:8080/token"));
        assert!(is_safe_oauth_endpoint("http://localhost:3000/callback"));
        assert!(is_safe_oauth_endpoint("http://[::1]:8080/token"));

        for bad in [
            "http://localhost.evil.com/token",
            "http://127.0.0.1.evil.com/token",
            "http://127.0.0.2/token",
            "http://example.com/token",
            "http://169.254.169.254/latest",
            "https://user:pass@example.com/token",
            "http://localhost@evil.com/token",
            "ftp://example.com/token",
            "javascript:alert(1)",
            "not-a-url",
        ] {
            assert!(
                !is_safe_oauth_endpoint(bad),
                "is_safe_oauth_endpoint debe rechazar {bad}"
            );
        }
    }

    #[test]
    fn forbidden_relative_paths_block_env_policy_gitmodules_and_key_material() {
        for forbidden in [
            ".env",
            ".env.local",
            ".env.production",
            "config/.env",
            "config/.env.dev",
            ".corvus-policy.toml",
            "nested/.corvus-policy.toml",
            ".gitmodules",
            "certs/server.pem",
            "secrets/private.key",
            ".git/config",
            ".ssh/id_rsa",
            "corvusd.db",
        ] {
            assert!(
                is_forbidden_relative_path(Path::new(forbidden)),
                "Debe bloquear ruta sensible {forbidden}"
            );
        }
        assert!(!is_forbidden_relative_path(Path::new("src/main.rs")));
        assert!(!is_forbidden_relative_path(Path::new("README.md")));
    }

    #[test]
    fn remote_ipc_allowlist_covers_expected_safe_and_blocked_variants() {
        assert!(is_ipc_allowed_remote(&IpcRequest::Ping));
        assert!(is_ipc_allowed_remote(&IpcRequest::Health));
        assert!(is_ipc_allowed_remote(&IpcRequest::ListSessions));
        assert!(is_ipc_allowed_remote(&IpcRequest::AccountsList));
        assert!(is_ipc_allowed_remote(&IpcRequest::ExtensionsList));
        assert!(is_ipc_allowed_remote(&IpcRequest::ListChatHistory));
        assert!(!is_ipc_allowed_remote(&IpcRequest::Shutdown));
        assert!(!is_ipc_allowed_remote(&IpcRequest::MemorySyncVault));
        assert!(!is_ipc_allowed_remote(&IpcRequest::McpServerProbe {
            id: "x".to_string()
        }));
        assert!(!is_ipc_allowed_remote(&IpcRequest::CustomToolDelete {
            id: "x".to_string()
        }));
        assert!(!is_ipc_allowed_remote(&IpcRequest::McpServerDelete {
            id: "x".to_string()
        }));
    }

    #[tokio::test]
    async fn studio_terminal_and_preview_endpoints_enforce_zero_trust_boundaries() {
        let tmp = TempDir::new().expect("tempdir");
        let ws = tmp.path().join("ws");
        std::fs::create_dir_all(ws.join("docs")).expect("mkdir docs");
        std::fs::write(ws.join("docs/demo.html"), "<h1>Hola Corvus</h1>").expect("write html");
        std::fs::write(ws.join("docs/notes.md"), "# Nota\n![pic](./img.png)\n").expect("write md");
        std::fs::write(ws.join("docs/img.png"), STUDIO_ICON_PNG_48).expect("write png");
        std::fs::write(ws.join("docs/code.rs"), "fn nope() {}").expect("write rs");
        let outside = tmp.path().join("outside.html");
        std::fs::write(&outside, "<h1>SECRET</h1>").expect("write outside");

        let sock_path = tmp.path().join("unused.sock");

        // 1. Loopback server tests
        let (addr, tok, handle) = spawn_studio_server(StudioServerConfig {
            bind_addr: "127.0.0.1:0".parse().unwrap(),
            socket_path: sock_path.clone(),
            default_model: "gemma4:e4b-it-qat".to_string(),
            auto_start_daemon: false,
            auth_token: None,
            open_browser: false,
            web_only: true,
            initial_workspace: Some(ws.clone()),
        })
        .await
        .expect("spawn loopback studio");

        // Icon PNG route & CSP frame-src
        let png_resp = http_raw_call(
            addr,
            "GET /icon-256.png HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n",
        )
        .await;
        assert!(png_resp.starts_with("HTTP/1.1 200 OK"));
        assert!(png_resp.contains("Content-Type: image/png"));

        let root_resp = http_raw_call(
            addr,
            "GET / HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n",
        )
        .await;
        assert!(root_resp.contains("frame-src 'self' http: https: blob:"));
        assert!(root_resp.contains("frame-ancestors 'none'"));

        // Terminal spawn, input, poll, close on loopback
        let spawn_body = r#"{"cols":90,"rows":24}"#;
        let spawn_resp = http_raw_call(
            addr,
            &format!(
                "POST /api/terminal/spawn HTTP/1.1\r\nHost: 127.0.0.1\r\nX-Corvus-Token: {tok}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{spawn_body}",
                spawn_body.len()
            ),
        )
        .await;
        assert!(spawn_resp.starts_with("HTTP/1.1 200 OK"), "{spawn_resp}");
        let json_start = spawn_resp.find('{').expect("json body");
        let spawn_json: serde_json::Value =
            serde_json::from_str(&spawn_resp[json_start..]).unwrap();
        let term_id = spawn_json["terminal"]["id"].as_u64().expect("term id");

        let close_body = format!(r#"{{"id":{term_id}}}"#);
        let close_resp = http_raw_call(
            addr,
            &format!(
                "POST /api/terminal/close HTTP/1.1\r\nHost: 127.0.0.1\r\nX-Corvus-Token: {tok}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{close_body}",
                close_body.len()
            ),
        )
        .await;
        assert!(close_resp.starts_with("HTTP/1.1 200 OK"));

        // HTML preview & confinement
        let html_ok = http_raw_call(
            addr,
            &format!(
                "GET /api/preview/html?path=docs/demo.html HTTP/1.1\r\nHost: 127.0.0.1\r\nX-Corvus-Token: {tok}\r\nConnection: close\r\n\r\n"
            ),
        )
        .await;
        assert!(html_ok.starts_with("HTTP/1.1 200 OK"));
        assert!(html_ok.contains("Hola Corvus"));
        let html_json_start = html_ok.find('{').expect("html json");
        let html_json: serde_json::Value =
            serde_json::from_str(&html_ok[html_json_start..]).unwrap();
        let grant = html_json["grant"].as_str().expect("preview grant");
        let doc_ok = http_raw_call(
            addr,
            &format!(
                "GET /preview-doc/{grant} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n"
            ),
        )
        .await;
        assert!(doc_ok.starts_with("HTTP/1.1 200 OK"));
        assert!(doc_ok.contains("X-Frame-Options: SAMEORIGIN"));
        assert!(doc_ok.contains("sandbox allow-scripts allow-forms allow-modals allow-popups"));
        assert!(!doc_ok.contains("allow-same-origin"));
        assert!(doc_ok.contains("Hola Corvus"));

        let html_escape = http_raw_call(
            addr,
            &format!(
                "GET /api/preview/html?path=../outside.html HTTP/1.1\r\nHost: 127.0.0.1\r\nX-Corvus-Token: {tok}\r\nConnection: close\r\n\r\n"
            ),
        )
        .await;
        assert!(html_escape.starts_with("HTTP/1.1 403 Forbidden"));

        let html_wrong_ext = http_raw_call(
            addr,
            &format!(
                "GET /api/preview/html?path=docs/code.rs HTTP/1.1\r\nHost: 127.0.0.1\r\nX-Corvus-Token: {tok}\r\nConnection: close\r\n\r\n"
            ),
        )
        .await;
        assert!(html_wrong_ext.starts_with("HTTP/1.1 400 Bad Request"));

        // Preview asset MIME allowlist
        let asset_ok = http_raw_call(
            addr,
            &format!(
                "GET /api/preview/asset?base=docs/notes.md&asset=./img.png HTTP/1.1\r\nHost: 127.0.0.1\r\nX-Corvus-Token: {tok}\r\nConnection: close\r\n\r\n"
            ),
        )
        .await;
        assert!(asset_ok.starts_with("HTTP/1.1 200 OK"));
        assert!(asset_ok.contains("Content-Type: image/png"));

        let asset_bad = http_raw_call(
            addr,
            &format!(
                "GET /api/preview/asset?path=docs/code.rs HTTP/1.1\r\nHost: 127.0.0.1\r\nX-Corvus-Token: {tok}\r\nConnection: close\r\n\r\n"
            ),
        )
        .await;
        assert!(asset_bad.starts_with("HTTP/1.1 400 Bad Request"));

        // URL scheme validation
        assert!(is_valid_external_http_url("https://example.com/docs?q=1"));
        assert!(!is_valid_external_http_url("javascript:alert(1)"));
        assert!(!is_valid_external_http_url("file:///etc/passwd"));
        let bad_url_body = r#"{"url":"javascript:alert(1)"}"#;
        let bad_url_resp = http_raw_call(
            addr,
            &format!(
                "POST /api/system/open-url HTTP/1.1\r\nHost: 127.0.0.1\r\nX-Corvus-Token: {tok}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{bad_url_body}",
                bad_url_body.len()
            ),
        )
        .await;
        assert!(bad_url_resp.starts_with("HTTP/1.1 400 Bad Request"));

        handle.abort();

        // 2. Remote server mode must block terminal & system open-url with 403
        let (rem_addr, _, rem_handle) = spawn_studio_server(StudioServerConfig {
            bind_addr: "0.0.0.0:0".parse().unwrap(),
            socket_path: sock_path,
            default_model: "gemma4:e4b-it-qat".to_string(),
            auto_start_daemon: false,
            auth_token: Some("rem-tok".to_string()),
            open_browser: false,
            web_only: true,
            initial_workspace: Some(ws),
        })
        .await
        .expect("spawn remote");
        let rem_connect: SocketAddr = format!("127.0.0.1:{}", rem_addr.port()).parse().unwrap();

        let rem_term = http_raw_call(
            rem_connect,
            &format!(
                "POST /api/terminal/spawn HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nX-Corvus-Token: rem-tok\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}",
                rem_addr.port()
            ),
        )
        .await;
        assert!(rem_term.starts_with("HTTP/1.1 403 Forbidden"), "{rem_term}");

        let rem_open_url = http_raw_call(
            rem_connect,
            &format!(
                "POST /api/system/open-url HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nX-Corvus-Token: rem-tok\r\nContent-Type: application/json\r\nContent-Length: 29\r\nConnection: close\r\n\r\n{{\"url\":\"https://example.com\"}}",
                rem_addr.port()
            ),
        )
        .await;
        assert!(
            rem_open_url.starts_with("HTTP/1.1 403 Forbidden"),
            "{rem_open_url}"
        );

        rem_handle.abort();
    }
}
