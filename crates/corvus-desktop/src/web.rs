//! Servidor Studio Web / PWA en 100% Rust puro para `corvus-desktop`.
//!
//! Permite utilizar la interfaz Senior de Corvus tanto en local (`127.0.0.1:7878`,
//! abriendo automáticamente una ventana de aplicación) como de forma remota conectándose
//! desde un cliente **Windows / macOS / otro dispositivo** hacia un **servidor Linux**
//! donde se ejecuta `corvusd` (`--bind 0.0.0.0:7878 --token <CLAVE>`).

use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow};
use corvus_core::{
    CapabilityProfile, GraphStats, IpcPayload, IpcRequest, MemoryNodeSummary, NetworkPolicy,
    SessionId,
};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use crate::daemon::{DaemonBootStatus, ensure_corvusd_running, stop_corvusd};
use crate::ipc::send_ipc_request;
use crate::voice::{
    ActiveRecording, VoiceDiagnostics, VoiceSettings, probe_voice_environment,
    synthesize_with_piper, transcribe_wav,
};
use crate::workspace::{
    DesktopSettings, EditorLanguage, FileTreeEntry, NewWorkspaceSpec, create_workspace,
    default_desktop_config_path, load_settings_from, save_settings_to, scan_directory_tree,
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

/// Configuración de lanzamiento del servidor Studio Web/Remoto.
#[derive(Debug, Clone)]
pub struct StudioServerConfig {
    pub bind_addr: SocketAddr,
    pub socket_path: PathBuf,
    pub default_model: String,
    pub auto_start_daemon: bool,
    pub auth_token: Option<String>,
    pub open_browser: bool,
    pub initial_workspace: Option<PathBuf>,
}

struct StudioContext {
    socket_path: PathBuf,
    config_path: PathBuf,
    auto_start_daemon: bool,
    auth_token: Option<String>,
    workspace_root: Mutex<PathBuf>,
    initial_file: Mutex<Option<PathBuf>>,
    settings: Mutex<DesktopSettings>,
    active_recording: Mutex<Option<ActiveRecording>>,
    jobs: Mutex<HashMap<String, PromptJobState>>,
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

/// Inicia el servidor HTTP/REST de Corvus Studio y devuelve la dirección local real y el `JoinHandle`.
pub async fn spawn_studio_server(
    cfg: StudioServerConfig,
) -> Result<(SocketAddr, tokio::task::JoinHandle<()>)> {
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
    let workspace_root = if let Some(target) = cfg.initial_workspace.as_ref() {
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

    if cfg.auto_start_daemon {
        let _ = ensure_corvusd_running(&cfg.socket_path).await;
    }

    let ctx = Arc::new(StudioContext {
        socket_path: cfg.socket_path,
        config_path,
        auto_start_daemon: cfg.auto_start_daemon,
        auth_token: cfg.auth_token.filter(|t| !t.trim().is_empty()),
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

    Ok((local_addr, handle))
}

/// Ejecuta el servidor Studio en primer plano (abriendo navegador si corresponde).
pub async fn run_studio_blocking(cfg: StudioServerConfig) -> Result<()> {
    let open_browser = cfg.open_browser;
    let token_for_url = cfg.auth_token.clone();
    let (addr, handle) = spawn_studio_server(cfg).await?;

    let display_host = if addr.ip().is_unspecified() {
        "127.0.0.1".to_string()
    } else {
        addr.ip().to_string()
    };
    let url = match token_for_url.as_deref() {
        Some(tok) if !tok.is_empty() => {
            format!("http://{display_host}:{}/?token={tok}", addr.port())
        }
        _ => format!("http://{display_host}:{}/", addr.port()),
    };

    println!("================================================================");
    println!(" Corvus ADE — Senior Web & Remote Studio activo");
    println!(" URL Local:   {url}");
    if addr.ip().is_unspecified() {
        println!(
            " Acceso desde Windows / Red: http://<IP-DE-ESTE-SERVIDOR>:{}/",
            addr.port()
        );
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
        404 => "Not Found",
        500 => "Internal Server Error",
        _ => "OK",
    };
    let header = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(header.as_bytes()).await?;
    stream.write_all(body).await?;
    stream.flush().await?;
    Ok(())
}

fn is_authorized(req: &ParsedHttpRequest, expected: Option<&str>) -> bool {
    let Some(expected_tok) = expected else {
        return true;
    };
    if let Some(hdr) = req.headers.get("x-corvus-token")
        && hdr == expected_tok
    {
        return true;
    }
    if let Some(qtok) = req.query.get("token")
        && qtok == expected_tok
    {
        return true;
    }
    false
}

async fn handle_connection(mut stream: TcpStream, ctx: Arc<StudioContext>) -> Result<()> {
    let Some(req) = read_http_request(&mut stream).await? else {
        return Ok(());
    };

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

    if !is_authorized(&req, ctx.auth_token.as_deref()) {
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
            ("POST", "/api/settings") => handle_api_save_settings(&ctx, &req),
            ("GET", "/api/fs/tree") => handle_api_fs_tree(&ctx, &req),
            ("GET", "/api/fs/read") => handle_api_fs_read(&req),
            ("POST", "/api/fs/write") => handle_api_fs_write(&req),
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

fn handle_api_save_settings(
    ctx: &StudioContext,
    req: &ParsedHttpRequest,
) -> Result<(u16, &'static str, Vec<u8>)> {
    let updated: DesktopSettings = serde_json::from_slice(&req.body)?;
    save_settings_to(&ctx.config_path, &updated)?;
    *ctx.settings.lock().expect("lock settings") = updated;
    Ok((
        200,
        "application/json; charset=utf-8",
        br#"{"ok":true}"#.to_vec(),
    ))
}

fn handle_api_fs_tree(
    ctx: &StudioContext,
    req: &ParsedHttpRequest,
) -> Result<(u16, &'static str, Vec<u8>)> {
    let path = req
        .query
        .get("path")
        .map(PathBuf::from)
        .unwrap_or_else(|| ctx.workspace_root.lock().expect("lock ws").clone());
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

fn handle_api_fs_read(req: &ParsedHttpRequest) -> Result<(u16, &'static str, Vec<u8>)> {
    let raw_path = req
        .query
        .get("path")
        .ok_or_else(|| anyhow!("Parámetro 'path' requerido"))?;
    let path = Path::new(raw_path);
    let content = std::fs::read_to_string(path)
        .with_context(|| format!("No se pudo leer '{}'", path.display()))?;
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("archivo")
        .to_string();
    let language = EditorLanguage::from_path(path).label().to_string();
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

fn handle_api_fs_write(req: &ParsedHttpRequest) -> Result<(u16, &'static str, Vec<u8>)> {
    let payload: FileWriteRequest = serde_json::from_slice(&req.body)?;
    let path = PathBuf::from(payload.path.trim());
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
        std::fs::write(&tmp_wav, &wav_bytes)?;
        let res = transcribe_wav(&tmp_wav, &voice);
        let _ = std::fs::remove_file(&tmp_wav);
        res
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
        synthesize_with_piper(&parsed.text, &voice, &wav_path)?;
        let bytes = std::fs::read(&wav_path)?;
        let _ = std::fs::remove_file(&wav_path);
        Ok(bytes)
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

        let (addr, handle) = spawn_studio_server(StudioServerConfig {
            bind_addr: "127.0.0.1:0".parse().unwrap(),
            socket_path: sock_path,
            default_model: "gemma4:e4b-it-qat".to_string(),
            auto_start_daemon: false,
            auth_token: Some("secret-win-token".to_string()),
            open_browser: false,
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

        let (addr, handle) = spawn_studio_server(StudioServerConfig {
            bind_addr: "127.0.0.1:0".parse().unwrap(),
            socket_path: sock_path,
            default_model: "gemma4:e4b-it-qat".to_string(),
            auto_start_daemon: false,
            auth_token: Some("job-tok".to_string()),
            open_browser: false,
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
}
