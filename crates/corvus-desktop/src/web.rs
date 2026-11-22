//! Servidor Studio Web / PWA en 100% Rust puro para `corvus-desktop`.
//!
//! Permite utilizar la interfaz Senior de Corvus tanto en local (`127.0.0.1:7878`,
//! abriendo automáticamente una ventana de aplicación) como de forma remota conectándose
//! desde un cliente **Windows / macOS / otro dispositivo** hacia un **servidor Linux**
//! donde se ejecuta `corvusd` (`--bind 0.0.0.0:7878 --token <CLAVE>`).

use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail};
use corvus_core::{
    CapabilityProfile, GraphStats, IpcPayload, IpcRequest, MemoryNodeSummary, NetworkPolicy,
    SessionId,
};
use serde::{Deserialize, Serialize};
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
    save_settings_to, scan_directory_tree,
};

static WEB_TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);
static WEB_JOB_COUNTER: AtomicU64 = AtomicU64::new(0);

const STUDIO_HTML: &str = include_str!("studio_ui.html");

const PWA_MANIFEST: &str = r##"{
  "id": "/",
  "name": "Corvus ADE — Zero-Trust Studio",
  "short_name": "Corvus ADE",
  "start_url": "/",
  "display": "standalone",
  "display_override": ["window-controls-overlay", "standalone"],
  "background_color": "#090c14",
  "theme_color": "#38bdf8",
  "icons": [
    {
      "src": "/icon.svg",
      "sizes": "any",
      "type": "image/svg+xml",
      "purpose": "any maskable"
    }
  ]
}"##;

/// Logo vectorial oficial de Corvus ADE en formato SVG.
pub const STUDIO_ICON_SVG: &str = include_str!("../assets/corvus-logo.svg");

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

/// Estado instantáneo de un turno de agente ejecutándose en segundo plano.
#[derive(Debug, Clone, Serialize)]
pub struct PromptJobState {
    pub job_id: String,
    pub status: JobStatus,
    pub session_id: Option<SessionId>,
    #[serde(skip)]
    pub started_at: std::time::Instant,
    pub elapsed_ms: u64,
    pub response: Option<String>,
    pub iterations: Option<usize>,
    pub total_tokens: Option<usize>,
    pub tripped_breaker: Option<String>,
    pub error: Option<String>,
}

/// Petición JSON recibida en `POST /api/chat/prompt`.
#[derive(Debug, Deserialize)]
struct ChatPromptRequest {
    session_id: Option<SessionId>,
    repo_path: Option<PathBuf>,
    model: Option<String>,
    profile: Option<CapabilityProfile>,
    prompt: String,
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
    health: Option<corvus_core::HealthStatus>,
    sessions: Vec<corvus_core::SessionSummary>,
    workspace_root: String,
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

fn expand_first_level_dirs(root: &Path) -> HashSet<PathBuf> {
    let mut set = HashSet::new();
    set.insert(root.to_path_buf());
    if let Ok(entries) = std::fs::read_dir(root) {
        for entry in entries.flatten().take(24) {
            if entry.file_type().is_ok_and(|ft| ft.is_dir()) {
                set.insert(entry.path());
            }
        }
    }
    set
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

        return crate::webview_gtk::run_native_webview_window(
            crate::webview_gtk::NativeWindowConfig {
                title: "Corvus ADE — Entorno de Desarrollo Agéntico".to_string(),
                url,
                width: 1440,
                height: 900,
                icon_svg: STUDIO_ICON_SVG,
            },
        );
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
            .arg("--class=CorvusADE")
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

/// Instala el icono SVG oficial y el archivo `.desktop` dentro de `xdg_data_home`.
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

    let desktop_path = apps_dir.join("corvus-ade.desktop");
    let exe_display = exe_path.display();
    let entry = format!(
        "[Desktop Entry]\n\
         Type=Application\n\
         Version=1.0\n\
         Name=Corvus ADE\n\
         GenericName=Entorno de Desarrollo Agéntico\n\
         Comment=Entorno de Desarrollo Agéntico Zero-Trust\n\
         Exec=\"{exe_display}\" %F\n\
         Icon=corvus-ade\n\
         Terminal=false\n\
         Categories=Development;IDE;\n\
         StartupNotify=true\n\
         StartupWMClass=CorvusADE\n"
    );
    std::fs::write(&desktop_path, entry).with_context(|| {
        format!(
            "No se pudo escribir el lanzador .desktop en {}",
            desktop_path.display()
        )
    })?;

    Ok(desktop_path)
}

/// Instala el lanzador de escritorio `.desktop` y el icono SVG en el perfil de usuario actual.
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
    install_desktop_launcher_in(&data_home, &exe_path)
}

struct ParsedHttpRequest {
    method: String,
    path: String,
    query: HashMap<String, String>,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

async fn read_http_request(stream: &mut TcpStream) -> Result<Option<ParsedHttpRequest>> {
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
         X-Frame-Options: DENY\r\n\
         Referrer-Policy: no-referrer\r\n\
         Cross-Origin-Resource-Policy: same-origin\r\n\
         Content-Security-Policy: default-src 'self'; script-src 'self' 'unsafe-inline'; style-src 'self' 'unsafe-inline'; img-src 'self' data: blob:; media-src 'self' blob:; connect-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'self'\r\n\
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
    if ctx.is_loopback
        && let Some(host) = host_hdr
        && !is_loopback_host_header(host)
    {
        return Err("Cabecera Host rechazada por protección anti-DNS-Rebinding");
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
            return write_http_response(
                &mut stream,
                200,
                "text/html; charset=utf-8",
                STUDIO_HTML.as_bytes(),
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
        ("GET", "/sw.js") => {
            return write_http_response(
                &mut stream,
                200,
                "application/javascript; charset=utf-8",
                SERVICE_WORKER_JS.as_bytes(),
            )
            .await;
        }
        _ => {}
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

    let result: Result<(u16, &'static str, Vec<u8>)> =
        match (req.method.as_str(), req.path.as_str()) {
            ("GET", "/api/state") => handle_api_state(&ctx, &req).await,
            ("POST", "/api/chat/prompt") => handle_api_chat_prompt(Arc::clone(&ctx), &req),
            ("GET", "/api/jobs") => handle_api_job_status(&ctx, &req),
            ("POST", "/api/ipc") => handle_api_ipc(&ctx, &req).await,
            ("POST", "/api/daemon/ensure") => handle_api_daemon_ensure(&ctx).await,
            ("POST", "/api/daemon/stop") => handle_api_daemon_stop(&ctx).await,
            ("POST", "/api/desktop/install") => handle_api_desktop_install(),
            ("POST", "/api/dialog/open") => handle_api_dialog_open(&ctx, &req).await,
            ("POST", "/api/settings") => handle_api_save_settings(&ctx, &req),
            ("GET", "/api/fs/tree") => handle_api_fs_tree(&ctx, &req),
            ("GET", "/api/fs/read") => handle_api_fs_read(&ctx, &req),
            ("POST", "/api/fs/write") => handle_api_fs_write(&ctx, &req),
            ("POST", "/api/workspace/create") => handle_api_workspace_create(&ctx, &req).await,
            ("POST", "/api/voice/probe") => handle_api_voice_probe(&ctx),
            ("POST", "/api/voice/record/start") => handle_api_voice_record_start(&ctx),
            ("POST", "/api/voice/record/stop") => handle_api_voice_record_stop(&ctx).await,
            ("POST", "/api/voice/stt") => handle_api_voice_stt(&ctx, &req).await,
            ("POST", "/api/voice/tts") => handle_api_voice_tts(&ctx, &req).await,
            _ => Ok((
                404,
                "application/json; charset=utf-8",
                br#"{"error":"Ruta no encontrada"}"#.to_vec(),
            )),
        };

    match result {
        Ok((status, ctype, body)) => write_http_response(&mut stream, status, ctype, &body).await,
        Err(err) => {
            let msg = format!("{err:#}");
            write_http_response(
                &mut stream,
                500,
                "text/plain; charset=utf-8",
                msg.as_bytes(),
            )
            .await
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
    let health = match send_ipc_request(socket, &IpcRequest::Health).await {
        Ok(IpcPayload::Health(h)) => Some(h),
        _ => None,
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
        .expect("lock workspace_root")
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

    let (inbox_res, skills_res, nodes_res, stats_res, sys1_res, rem_res) = tokio::join!(
        send_ipc_request(socket, &req_inbox),
        send_ipc_request(socket, &req_skills),
        send_ipc_request(socket, &req_mem_query),
        send_ipc_request(socket, &req_mem_stats),
        send_ipc_request(socket, &req_sys1),
        send_ipc_request(socket, &req_remote),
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

    let expanded = expand_first_level_dirs(&workspace_root);
    let file_tree = scan_directory_tree(&workspace_root, &expanded, 240).unwrap_or_default();
    let initial_file = ctx
        .initial_file
        .lock()
        .expect("lock initial_file")
        .take()
        .map(|p| p.display().to_string());
    let settings = ctx.settings.lock().expect("lock settings").clone();
    let voice_diag = probe_voice_environment(&settings.voice);

    let snapshot = StudioStateSnapshot {
        boot_message,
        health,
        sessions,
        workspace_root: workspace_root.display().to_string(),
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

fn handle_api_chat_prompt(
    ctx: Arc<StudioContext>,
    req: &ParsedHttpRequest,
) -> Result<(u16, &'static str, Vec<u8>)> {
    let parsed: ChatPromptRequest =
        serde_json::from_slice(&req.body).context("Petición /api/chat/prompt inválida")?;
    let prompt_text = parsed.prompt.trim().to_string();
    if prompt_text.is_empty() {
        return Err(anyhow!("El prompt no puede estar vacío"));
    }

    let seq = WEB_JOB_COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let job_id = format!("job-{}-{nanos}-{seq}", std::process::id());

    let default_repo = ctx
        .workspace_root
        .lock()
        .expect("lock workspace_root")
        .clone();
    let default_model = ctx
        .settings
        .lock()
        .expect("lock settings")
        .default_model
        .clone();

    let repo_path = parsed.repo_path.unwrap_or(default_repo);
    let model = parsed
        .model
        .filter(|m| !m.trim().is_empty())
        .unwrap_or(default_model);
    let profile = parsed.profile.unwrap_or_default();

    {
        let mut jobs = ctx.jobs.lock().expect("lock jobs");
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
                elapsed_ms: 0,
                response: None,
                iterations: None,
                total_tokens: None,
                tripped_breaker: None,
                error: None,
            },
        );
    }

    let job_id_bg = job_id.clone();
    tokio::spawn(async move {
        let outcome = run_async_chat_prompt(
            Arc::clone(&ctx),
            &job_id_bg,
            parsed.session_id,
            repo_path,
            model,
            profile,
            prompt_text,
        )
        .await;

        let mut jobs = ctx.jobs.lock().expect("lock jobs");
        if let Some(job) = jobs.get_mut(&job_id_bg) {
            job.elapsed_ms =
                u64::try_from(job.started_at.elapsed().as_millis()).unwrap_or(u64::MAX);
            match outcome {
                Ok(done) => {
                    job.status = JobStatus::Done;
                    job.session_id = Some(done.session_id);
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
    session_id: SessionId,
    response: String,
    iterations: usize,
    total_tokens: usize,
    tripped_breaker: Option<String>,
}

async fn run_async_chat_prompt(
    ctx: Arc<StudioContext>,
    job_id: &str,
    requested_session: Option<SessionId>,
    repo_path: PathBuf,
    model: String,
    profile: CapabilityProfile,
    prompt: String,
) -> Result<PromptJobOutcome> {
    if ctx.auto_start_daemon {
        ensure_corvusd_running(&ctx.socket_path).await?;
    }

    let session_id = match requested_session {
        Some(id) => id,
        None => {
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
                    let mut jobs = ctx.jobs.lock().expect("lock jobs");
                    if let Some(job) = jobs.get_mut(job_id) {
                        job.session_id = Some(summary.session_id);
                    }
                    summary.session_id
                }
                other => {
                    return Err(anyhow!(
                        "Respuesta inesperada de corvusd al crear sesión: {other:?}"
                    ));
                }
            }
        }
    };

    let payload = send_ipc_request(
        &ctx.socket_path,
        &IpcRequest::SendPrompt { session_id, prompt },
    )
    .await?;

    match payload {
        IpcPayload::PromptCompleted {
            session_id,
            response,
            iterations,
            total_tokens,
            tripped_breaker,
            ..
        } => Ok(PromptJobOutcome {
            session_id,
            response,
            iterations,
            total_tokens,
            tripped_breaker,
        }),
        other => Err(anyhow!(
            "Respuesta inesperada de corvusd en SendPrompt: {other:?}"
        )),
    }
}

fn handle_api_job_status(
    ctx: &StudioContext,
    req: &ParsedHttpRequest,
) -> Result<(u16, &'static str, Vec<u8>)> {
    let job_id = req
        .query
        .get("id")
        .ok_or_else(|| anyhow!("Parámetro 'id' requerido"))?;
    let mut jobs = ctx.jobs.lock().expect("lock jobs");
    let Some(job) = jobs.get_mut(job_id) else {
        return Ok((
            404,
            "application/json; charset=utf-8",
            br#"{"error":"Job no encontrado"}"#.to_vec(),
        ));
    };
    if job.status == JobStatus::Running {
        job.elapsed_ms = u64::try_from(job.started_at.elapsed().as_millis()).unwrap_or(u64::MAX);
    }
    let body = serde_json::to_vec(job)?;
    Ok((200, "application/json; charset=utf-8", body))
}

async fn handle_api_ipc(
    ctx: &StudioContext,
    req: &ParsedHttpRequest,
) -> Result<(u16, &'static str, Vec<u8>)> {
    if ctx.auto_start_daemon {
        let _ = ensure_corvusd_running(&ctx.socket_path).await;
    }
    let parsed: IpcBridgeRequest =
        serde_json::from_slice(&req.body).context("JSON IPC inválido")?;
    let payload = send_ipc_request(&ctx.socket_path, &parsed.payload).await?;
    Ok((
        200,
        "application/json; charset=utf-8",
        serde_json::to_vec(&payload)?,
    ))
}

async fn handle_api_daemon_ensure(ctx: &StudioContext) -> Result<(u16, &'static str, Vec<u8>)> {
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
    stop_corvusd(&ctx.socket_path).await?;
    Ok((
        200,
        "application/json; charset=utf-8",
        br#"{"ok":true}"#.to_vec(),
    ))
}

fn handle_api_desktop_install() -> Result<(u16, &'static str, Vec<u8>)> {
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
        .expect("lock workspace_root")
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
                *ctx.workspace_root.lock().expect("lock ws") = canon;
            }
        } else if !is_folder
            && chosen.is_file()
            && let Some(parent) = chosen.parent().filter(|p| p.is_dir())
        {
            let ws_root = ctx.workspace_root.lock().expect("lock ws").clone();
            let canon_chosen = std::fs::canonicalize(chosen).unwrap_or_else(|_| chosen.clone());
            let canon_ws = std::fs::canonicalize(&ws_root).unwrap_or(ws_root);
            if !canon_chosen.starts_with(&canon_ws) {
                let canon_parent =
                    std::fs::canonicalize(parent).unwrap_or_else(|_| parent.to_path_buf());
                if is_allowed_workspace_dir(&canon_parent) {
                    *ctx.workspace_root.lock().expect("lock ws") = canon_parent;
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
    let mut updated: DesktopSettings = serde_json::from_slice(&req.body)?;
    if !ctx.is_loopback {
        // SEC-05: Un cliente remoto no puede sobreescribir binarios ni comandos ejecutables del host Linux.
        let current = ctx.settings.lock().expect("lock settings").clone();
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
    *ctx.settings.lock().expect("lock settings") = updated;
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
        if matches!(
            s.as_ref(),
            ".git" | ".ssh" | ".gnupg" | ".aws" | ".netrc" | "id_rsa" | "id_ed25519"
        ) {
            return true;
        }
    }
    if let Some(name) = rel.file_name().and_then(|n| n.to_str())
        && (matches!(
            name,
            "corvusd.db" | "graph.db" | "system1.db" | "skills.db" | "remote.db"
        ) || name.ends_with(".db-wal")
            || name.ends_with(".db-shm"))
    {
        return true;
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
    let raw = req.query.get("path").map(PathBuf::from);
    let path = match raw {
        Some(p) => {
            if !ctx.is_loopback {
                let current_root = ctx.workspace_root.lock().expect("lock ws").clone();
                let canon_root = std::fs::canonicalize(&current_root).unwrap_or(current_root);
                let canon_req = std::fs::canonicalize(&p)
                    .with_context(|| format!("El directorio '{}' no existe", p.display()))?;
                if !canon_req.starts_with(&canon_root) {
                    bail!("Acceso remoto restringido al workspace activo");
                }
                canon_req
            } else {
                let canon_req = std::fs::canonicalize(&p)
                    .with_context(|| format!("El directorio '{}' no existe", p.display()))?;
                if !is_allowed_workspace_dir(&canon_req) {
                    bail!("Directorio restringido por política de seguridad");
                }
                canon_req
            }
        }
        None => ctx.workspace_root.lock().expect("lock ws").clone(),
    };
    if !path.is_dir() {
        return Err(anyhow!("El directorio '{}' no existe", path.display()));
    }
    *ctx.workspace_root.lock().expect("lock ws") = path.clone();
    let expanded = expand_first_level_dirs(&path);
    let tree = scan_directory_tree(&path, &expanded, 240).unwrap_or_default();
    let body = serde_json::to_vec(&serde_json::json!({
        "workspace_root": path.display().to_string(),
        "file_tree": tree
    }))?;
    Ok((200, "application/json; charset=utf-8", body))
}

fn handle_api_fs_read(
    ctx: &StudioContext,
    req: &ParsedHttpRequest,
) -> Result<(u16, &'static str, Vec<u8>)> {
    let raw_path = req
        .query
        .get("path")
        .ok_or_else(|| anyhow!("Parámetro 'path' requerido"))?;
    let ws_root = ctx.workspace_root.lock().expect("lock ws").clone();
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
    let ws_root = ctx.workspace_root.lock().expect("lock ws").clone();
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
    #[derive(Deserialize)]
    struct CreateWsReq {
        parent_dir: String,
        name: String,
        init_git: bool,
        write_policy: bool,
    }
    let parsed: CreateWsReq = serde_json::from_slice(&req.body)?;
    let ws_path = create_workspace(&NewWorkspaceSpec {
        parent_dir: PathBuf::from(parsed.parent_dir),
        name: parsed.name,
        init_git: parsed.init_git,
        write_policy: parsed.write_policy,
    })?;
    *ctx.workspace_root.lock().expect("lock ws") = ws_path.clone();

    let model = ctx
        .settings
        .lock()
        .expect("lock settings")
        .default_model
        .clone();
    let _ = send_ipc_request(
        &ctx.socket_path,
        &IpcRequest::CreateSession {
            repo_path: ws_path.clone(),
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
            "workspace_root": ws_path.display().to_string()
        }))?,
    ))
}

fn handle_api_voice_probe(ctx: &StudioContext) -> Result<(u16, &'static str, Vec<u8>)> {
    let voice: VoiceSettings = ctx.settings.lock().expect("lock settings").voice.clone();
    let diag = probe_voice_environment(&voice);
    Ok((
        200,
        "application/json; charset=utf-8",
        serde_json::to_vec(&diag)?,
    ))
}

fn handle_api_voice_record_start(ctx: &StudioContext) -> Result<(u16, &'static str, Vec<u8>)> {
    let voice = ctx.settings.lock().expect("lock settings").voice.clone();
    let mut guard = ctx.active_recording.lock().expect("lock rec");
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
        .expect("lock rec")
        .take()
        .ok_or_else(|| anyhow!("No había grabación activa en el servidor"))?;
    let voice = ctx.settings.lock().expect("lock settings").voice.clone();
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
    let voice = ctx.settings.lock().expect("lock settings").voice.clone();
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
    let voice = ctx.settings.lock().expect("lock settings").voice.clone();
    let wav_bytes = tokio::task::spawn_blocking(move || -> Result<Vec<u8>> {
        let wav_path = next_web_temp_wav("corvus-studio-tts");
        let _guard = TempFileGuard(wav_path.clone());
        synthesize_with_piper(&parsed.text, &voice, &wav_path)?;
        Ok(std::fs::read(&wav_path)?)
    })
    .await??;

    Ok((200, "audio/wav", wav_bytes))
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

        let second_state_resp = http_raw_call(
            addr,
            "GET /api/state HTTP/1.1\r\nHost: 127.0.0.1\r\nX-Corvus-Token: secret-win-token\r\nConnection: close\r\n\r\n",
        )
        .await;
        assert!(second_state_resp.contains("\"initial_file\":null"));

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

        assert!(desktop_file.is_file());
        let entry = std::fs::read_to_string(&desktop_file).expect("leer .desktop");
        assert!(entry.contains("Name=Corvus ADE"));
        assert!(entry.contains("StartupWMClass=CorvusADE"));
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
}
