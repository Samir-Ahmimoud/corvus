//! Servidor IPC JSON-lines sobre Unix Domain Socket con validación `SO_PEERCRED`.

use std::fs::Permissions;
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use corvus_core::{CorvusError, IpcRequest, IpcResponse, Result};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::unix::OwnedWriteHalf;
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::watch;
use tokio::task::JoinSet;
use tracing::{debug, error, info, warn};

use crate::session::{DaemonState, handle_request};

/// Tamaño máximo permitido por línea JSON-lines entrante (16 MiB, soporta adjuntos base64).
const MAX_IPC_LINE_BYTES: usize = 16 * 1024 * 1024;

/// Tiempo de espera máximo para drenar conexiones activas durante el apagado.
const SHUTDOWN_DRAIN_TIMEOUT: Duration = Duration::from_secs(3);

/// Tiempo de espera al comprobar si un socket existente pertenece a otro `corvusd` activo.
const STALE_SOCKET_PROBE_TIMEOUT: Duration = Duration::from_millis(250);

/// Guardia RAII encargada de eliminar el archivo `.sock` al detenerse el servidor.
struct SocketGuard {
    path: PathBuf,
}

impl Drop for SocketGuard {
    fn drop(&mut self) {
        if let Err(err) = std::fs::remove_file(&self.path)
            && err.kind() != std::io::ErrorKind::NotFound
        {
            warn!(
                socket = %self.path.display(),
                "No se pudo eliminar el Unix socket al cerrar: {err}"
            );
        }
    }
}

/// Servidor IPC sobre Unix Domain Socket para el daemon `corvusd`.
///
/// Garantiza permisos privados (`0o700` en el directorio creado, `0o600` en el `.sock`),
/// limpieza segura de sockets huérfanos (*stale*), verificación de credenciales del kernel
/// (`SO_PEERCRED` con `geteuid()`) y apagado limpio con borrado del archivo `.sock`.
pub struct UnixIpcServer {
    state: Arc<DaemonState>,
    listener: UnixListener,
    _socket_guard: SocketGuard,
}

impl UnixIpcServer {
    /// Prepara el directorio padre, limpia sockets huérfanos y enlaza el `UnixListener`.
    pub async fn bind(state: Arc<DaemonState>) -> Result<Self> {
        let socket_path = state.socket_path().to_path_buf();

        if let Some(parent) = socket_path.parent()
            && !parent.as_os_str().is_empty()
        {
            ensure_private_parent_dir(parent)?;
        }

        check_and_clear_existing_socket(&socket_path).await?;

        let listener = UnixListener::bind(&socket_path).map_err(|e| {
            CorvusError::Ipc(format!(
                "No se pudo enlazar el socket Unix '{}': {e}",
                socket_path.display()
            ))
        })?;
        let guard = SocketGuard {
            path: socket_path.clone(),
        };

        std::fs::set_permissions(&socket_path, Permissions::from_mode(0o600)).map_err(|e| {
            CorvusError::Ipc(format!(
                "No se pudieron aplicar permisos 0o600 a '{}': {e}",
                socket_path.display()
            ))
        })?;

        info!(socket = %socket_path.display(), "Servidor IPC Unix escuchando");
        Ok(Self {
            state,
            listener,
            _socket_guard: guard,
        })
    }

    /// Ruta del archivo `.sock` enlazado por este servidor.
    #[must_use]
    #[allow(dead_code)]
    pub fn socket_path(&self) -> &Path {
        &self._socket_guard.path
    }

    /// Ejecuta el bucle de aceptación hasta recibir la señal de apagado limpio.
    pub async fn run(self) -> Result<()> {
        let Self {
            state,
            listener,
            _socket_guard,
        } = self;

        let mut shutdown_rx = state.subscribe_shutdown();
        // SAFETY: `geteuid(2)` es una llamada POSIX sin estado ni precondiciones de memoria.
        let expected_uid = unsafe { libc::geteuid() };
        let mut tasks = JoinSet::new();

        if !*shutdown_rx.borrow() {
            loop {
                while let Some(joined) = tasks.try_join_next() {
                    if let Err(err) = joined {
                        error!("Tarea de conexión IPC finalizó con error: {err}");
                    }
                }

                tokio::select! {
                    changed = shutdown_rx.changed() => {
                        if changed.is_err() || *shutdown_rx.borrow() {
                            info!("Señal de apagado recibida; deteniendo aceptación de conexiones IPC");
                            break;
                        }
                    }
                    accepted = listener.accept() => {
                        match accepted {
                            Ok((stream, _addr)) => {
                                match stream.peer_cred() {
                                    Ok(cred) if cred.uid() == expected_uid => {
                                        let state_clone = Arc::clone(&state);
                                        let conn_shutdown = state.subscribe_shutdown();
                                        tasks.spawn(async move {
                                            handle_client_connection(stream, state_clone, conn_shutdown).await;
                                        });
                                    }
                                    Ok(cred) => {
                                        warn!(
                                            peer_uid = cred.uid(),
                                            expected_uid,
                                            peer_pid = ?cred.pid(),
                                            "Conexión IPC rechazada por seguridad: UID distinto al propietario del daemon (SO_PEERCRED)"
                                        );
                                        drop(stream);
                                    }
                                    Err(err) => {
                                        warn!("No se pudo leer SO_PEERCRED de la conexión entrante; cerrando socket: {err}");
                                        drop(stream);
                                    }
                                }
                            }
                            Err(err) => {
                                error!("Error aceptando conexión IPC en Unix socket: {err}");
                            }
                        }
                    }
                }
            }
        }

        drop(listener);

        let drain = tokio::time::timeout(SHUTDOWN_DRAIN_TIMEOUT, async {
            while let Some(res) = tasks.join_next().await {
                if let Err(err) = res {
                    error!("Tarea IPC abortada durante el apagado: {err}");
                }
            }
        })
        .await;

        if drain.is_err() {
            warn!("Tiempo de espera agotado drenando conexiones IPC; cerrando restantes");
            tasks.abort_all();
            while tasks.join_next().await.is_some() {}
        }

        drop(_socket_guard);
        info!("UnixIpcServer detenido limpiamente");
        Ok(())
    }
}

fn ensure_private_parent_dir(parent: &Path) -> Result<()> {
    use std::os::unix::fs::MetadataExt;

    match std::fs::symlink_metadata(parent) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(CorvusError::Ipc(format!(
                    "La ruta padre del socket '{}' existe y no es un directorio seguro",
                    parent.display()
                )));
            }
            // SAFETY: `geteuid(2)` es una llamada POSIX sin estado ni precondiciones de memoria.
            let expected_uid = unsafe { libc::geteuid() };
            if meta.uid() != expected_uid {
                return Err(CorvusError::PolicyDenied(format!(
                    "El directorio padre del socket '{}' pertenece al UID {} (se esperaba {expected_uid})",
                    parent.display(),
                    meta.uid()
                )));
            }
            std::fs::set_permissions(parent, Permissions::from_mode(0o700))?;
            Ok(())
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(parent)?;
            std::fs::set_permissions(parent, Permissions::from_mode(0o700))?;
            Ok(())
        }
        Err(err) => Err(CorvusError::Io(err)),
    }
}

async fn check_and_clear_existing_socket(socket_path: &Path) -> Result<()> {
    let meta = match std::fs::symlink_metadata(socket_path) {
        Ok(m) => m,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(CorvusError::Io(err)),
    };

    if !meta.file_type().is_socket() {
        return Err(CorvusError::Ipc(format!(
            "La ruta '{}' ya existe y no es un Unix Domain Socket",
            socket_path.display()
        )));
    }

    match tokio::time::timeout(STALE_SOCKET_PROBE_TIMEOUT, UnixStream::connect(socket_path)).await {
        Ok(Ok(_stream)) => Err(CorvusError::Ipc(format!(
            "Ya hay otro daemon corvusd activo escuchando en '{}'",
            socket_path.display()
        ))),
        Ok(Err(err))
            if matches!(
                err.kind(),
                std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::NotFound
            ) =>
        {
            warn!(
                socket = %socket_path.display(),
                "Eliminando socket Unix huérfano previo antes de enlazar"
            );
            match std::fs::remove_file(socket_path) {
                Ok(()) => Ok(()),
                Err(rm_err) if rm_err.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(rm_err) => Err(CorvusError::Io(rm_err)),
            }
        }
        Ok(Err(err)) => Err(CorvusError::Ipc(format!(
            "No se pudo comprobar si existe otro daemon en '{}': {err}",
            socket_path.display()
        ))),
        Err(_) => Err(CorvusError::Ipc(format!(
            "Tiempo de espera agotado sondeando el socket existente '{}' (posible daemon activo)",
            socket_path.display()
        ))),
    }
}

async fn handle_client_connection(
    stream: UnixStream,
    state: Arc<DaemonState>,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);

    loop {
        if *shutdown_rx.borrow() {
            break;
        }

        let line_opt = tokio::select! {
            res = read_line_bounded(&mut reader, MAX_IPC_LINE_BYTES) => {
                match res {
                    Ok(opt) => opt,
                    Err(LineReadError::TooLarge) => {
                        let resp = IpcResponse::err(
                            "config_error",
                            format!(
                                "La petición IPC supera el límite máximo permitido de {MAX_IPC_LINE_BYTES} bytes"
                            ),
                        );
                        let _ = write_json_line(&mut write_half, &resp).await;
                        break;
                    }
                    Err(LineReadError::Io(err)) => {
                        debug!("Conexión IPC cerrada o con error de lectura: {err}");
                        break;
                    }
                }
            }
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    break;
                }
                continue;
            }
        };

        let Some(line) = line_opt else {
            break;
        };

        if line.trim().is_empty() {
            continue;
        }

        let (response, is_shutdown) = match serde_json::from_str::<IpcRequest>(&line) {
            Ok(req) => {
                let shutdown_req = matches!(req, IpcRequest::Shutdown);
                let resp = handle_request(&state, req).await;
                (resp, shutdown_req)
            }
            Err(err) => (
                IpcResponse::err("config_error", format!("JSON IPC inválido: {err}")),
                false,
            ),
        };

        if let Err(err) = write_json_line(&mut write_half, &response).await {
            debug!("Error enviando respuesta IPC al cliente: {err}");
            break;
        }

        if is_shutdown {
            break;
        }
    }
}

enum LineReadError {
    TooLarge,
    Io(std::io::Error),
}

async fn read_line_bounded<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    max_bytes: usize,
) -> std::result::Result<Option<String>, LineReadError> {
    let mut buf = Vec::new();
    loop {
        let available = reader.fill_buf().await.map_err(LineReadError::Io)?;
        if available.is_empty() {
            if buf.is_empty() {
                return Ok(None);
            }
            let text = String::from_utf8(buf).map_err(|e| {
                LineReadError::Io(std::io::Error::new(std::io::ErrorKind::InvalidData, e))
            })?;
            return Ok(Some(text));
        }

        if let Some(newline_pos) = available.iter().position(|&b| b == b'\n') {
            let take = newline_pos + 1;
            if buf.len().saturating_add(take) > max_bytes {
                reader.consume(take);
                return Err(LineReadError::TooLarge);
            }
            buf.extend_from_slice(&available[..newline_pos]);
            reader.consume(take);
            if buf.ends_with(b"\r") {
                buf.pop();
            }
            let text = String::from_utf8(buf).map_err(|e| {
                LineReadError::Io(std::io::Error::new(std::io::ErrorKind::InvalidData, e))
            })?;
            return Ok(Some(text));
        }

        let len = available.len();
        if buf.len().saturating_add(len) > max_bytes {
            reader.consume(len);
            return Err(LineReadError::TooLarge);
        }
        buf.extend_from_slice(available);
        reader.consume(len);
    }
}

async fn write_json_line(writer: &mut OwnedWriteHalf, response: &IpcResponse) -> Result<()> {
    let mut encoded = serde_json::to_string(response)
        .map_err(|e| CorvusError::Ipc(format!("Error serializando IpcResponse: {e}")))?;
    encoded.push('\n');
    writer.write_all(encoded.as_bytes()).await?;
    writer.flush().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::fs;
    use std::net::SocketAddr;
    use std::process::Command;
    use std::sync::Mutex;

    use async_trait::async_trait;
    use corvus_core::{
        AgentEvent, CapabilityProfile, ChatRole, CheckpointId, CompiledLlmRequest, DagStepStatus,
        DomBoxModel, EncryptedEnvelope, ExternalProvider, FanOutCandidateSpec, FanOutSpec,
        GraphView, InboxProposalKind, InboxProposalStatus, IpcPayload, LlmProvider, LlmResponse,
        LlmUsage, MemoryLayer, MemoryNodeSummary, MemoryScope, ModelInfo, NetworkPolicy,
        RemoteAlertSeverity, RemoteCommand, RemoteReply, SessionStatus, SkillExecutionMode,
        SkillRecord, SkillScanVerdict, SkillStatus, ToolCallRequest,
    };
    use corvus_git::WorktreeManager;
    use corvus_remote::{IdentityKeypair, RemoteGateway, decrypt_envelope, encrypt_envelope};
    use corvus_sandbox::resolve_bwrap_binary_path;
    use futures_util::{SinkExt, StreamExt};
    use serde_json::{Value, json};
    use tempfile::TempDir;
    use tokio::io::AsyncReadExt;
    use tokio::net::{TcpListener, TcpStream};
    use tokio_tungstenite::{accept_async, tungstenite::Message};

    use crate::session::DaemonRemoteHandler;

    struct MockLlmProvider {
        responses: Mutex<VecDeque<Result<LlmResponse>>>,
        recorded: Mutex<Vec<CompiledLlmRequest>>,
    }

    impl MockLlmProvider {
        fn new(responses: Vec<Result<LlmResponse>>) -> Self {
            Self {
                responses: Mutex::new(VecDeque::from(responses)),
                recorded: Mutex::new(Vec::new()),
            }
        }

        fn recorded_requests(&self) -> Vec<CompiledLlmRequest> {
            self.recorded.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl LlmProvider for MockLlmProvider {
        async fn chat(&self, req: CompiledLlmRequest) -> Result<LlmResponse> {
            self.recorded.lock().unwrap().push(req);
            self.responses
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| Err(CorvusError::Llm("Sin respuestas mock".to_string())))
        }

        async fn list_models(&self) -> Result<Vec<ModelInfo>> {
            Ok(vec![ModelInfo {
                name: "mock-coder:7b".to_string(),
                size_bytes: Some(4_000_000_000),
                parameter_size: Some("7B".to_string()),
                context_length: Some(8192),
                suggested_profile: CapabilityProfile::LocalCompact,
            }])
        }

        fn provider_name(&self) -> &'static str {
            "mock"
        }
    }

    fn git(cwd: &Path, args: &[&str]) {
        let out = Command::new("git")
            .arg("-C")
            .arg(cwd)
            .args(args)
            .env("LC_ALL", "C")
            .env("GIT_TERMINAL_PROMPT", "0")
            .output()
            .expect("debe ejecutar git");
        assert!(
            out.status.success(),
            "git {:?} falló: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn init_git_repo() -> TempDir {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        git(root, &["init"]);
        git(root, &["config", "user.name", "Corvus Daemon Test"]);
        git(root, &["config", "user.email", "daemon-test@corvus.local"]);
        fs::write(root.join("README.md"), "# Test Repo\n").unwrap();
        git(root, &["add", "."]);
        git(root, &["commit", "-m", "initial commit"]);
        dir
    }

    async fn send_ipc(
        reader: &mut BufReader<tokio::net::unix::OwnedReadHalf>,
        writer: &mut OwnedWriteHalf,
        req: &IpcRequest,
    ) -> (IpcResponse, String) {
        let mut line = serde_json::to_string(req).unwrap();
        line.push('\n');
        writer.write_all(line.as_bytes()).await.unwrap();
        writer.flush().await.unwrap();

        let mut resp_line = String::new();
        let n = reader.read_line(&mut resp_line).await.unwrap();
        assert!(n > 0, "el servidor cerró la conexión sin responder");
        let parsed: IpcResponse = serde_json::from_str(resp_line.trim_end()).unwrap();
        (parsed, resp_line)
    }

    #[tokio::test]
    async fn ipc_server_end_to_end_lifecycle_and_security() {
        let tmp = TempDir::new().unwrap();
        let repo = init_git_repo();
        let sock_dir = tmp.path().join("run");
        let sock_path = sock_dir.join("corvusd.sock");
        let db_path = tmp.path().join("db/corvusd.db");

        // Simular socket huérfano previo: crear y soltar listener sin borrar .sock.
        fs::create_dir_all(&sock_dir).unwrap();
        fs::set_permissions(&sock_dir, Permissions::from_mode(0o700)).unwrap();
        {
            let _stale_listener = std::os::unix::net::UnixListener::bind(&sock_path).unwrap();
        }
        assert!(sock_path.exists());

        let mock_llm = Arc::new(MockLlmProvider::new(vec![
            Ok(LlmResponse {
                content: r#"<tool_call>{"name": "write_file", "arguments": {"path": "src/hello.txt", "content": "hola desde corvusd\n"}}</tool_call>"#.to_string(),
                thinking: None,
                tool_calls: vec![],
                usage: LlmUsage {
                    prompt_tokens: 50,
                    completion_tokens: 20,
                    total_tokens: 70,
                },
                raw_finish_reason: Some("stop".to_string()),
            }),
            Ok(LlmResponse {
                content: "Archivo src/hello.txt creado.".to_string(),
                thinking: None,
                tool_calls: vec![],
                usage: LlmUsage {
                    prompt_tokens: 80,
                    completion_tokens: 15,
                    total_tokens: 95,
                },
                raw_finish_reason: Some("stop".to_string()),
            }),
            // Segunda llamada SendPrompt en la misma sesión (verifica historial conversacional).
            Ok(LlmResponse {
                content: "Recuerdo que creamos src/hello.txt.".to_string(),
                thinking: None,
                tool_calls: vec![],
                usage: LlmUsage {
                    prompt_tokens: 90,
                    completion_tokens: 10,
                    total_tokens: 100,
                },
                raw_finish_reason: Some("stop".to_string()),
            }),
        ]));

        let state = Arc::new(
            DaemonState::with_provider(
                &db_path,
                &sock_path,
                "http://127.0.0.1:11434",
                mock_llm.clone(),
            )
            .unwrap(),
        );

        let server = UnixIpcServer::bind(Arc::clone(&state))
            .await
            .expect("debe limpiar socket huérfano y enlazar");

        // Verificar permisos estrictos 0o600 del socket.
        let sock_mode = fs::metadata(&sock_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(sock_mode, 0o600);

        let server_task = tokio::spawn(server.run());

        // Verificar que otro daemon no puede robar un socket ya activo.
        let duplicate_err = UnixIpcServer::bind(Arc::clone(&state))
            .await
            .err()
            .expect("debe rechazar doble bind sobre socket activo");
        assert!(matches!(duplicate_err, CorvusError::Ipc(_)));
        assert!(sock_path.exists());

        let stream = UnixStream::connect(&sock_path).await.unwrap();
        let (read_half, mut write_half) = stream.into_split();
        let mut reader = BufReader::new(read_half);

        // 1. Ping.
        let (resp, _) = send_ipc(&mut reader, &mut write_half, &IpcRequest::Ping).await;
        assert_eq!(resp, IpcResponse::ok(IpcPayload::Pong));

        // 2. Health.
        let (resp, _) = send_ipc(&mut reader, &mut write_half, &IpcRequest::Health).await;
        match resp {
            IpcResponse::Ok {
                payload: IpcPayload::Health(health),
            } => {
                assert!(health.git_available);
                assert!(health.ollama_reachable);
                assert_eq!(health.active_sessions, 0);
                assert_eq!(health.socket_path, sock_path);
            }
            other => panic!("respuesta inesperada en Health: {other:?}"),
        }

        // 3. VaultSet + VaultList: el valor secreto real nunca se expone por IPC.
        let secret_val = "ghp_super_secret_token_do_not_leak";
        let (resp, raw_vault_set) = send_ipc(
            &mut reader,
            &mut write_half,
            &IpcRequest::VaultSet {
                name: "GITHUB_TOKEN".to_string(),
                value: secret_val.to_string(),
                allowed_hosts: vec!["api.github.com".to_string()],
            },
        )
        .await;
        assert!(!raw_vault_set.contains(secret_val));
        let placeholder = match resp {
            IpcResponse::Ok {
                payload: IpcPayload::VaultUpdated { metadata },
            } => {
                assert_eq!(metadata.name, "GITHUB_TOKEN");
                assert!(metadata.placeholder.starts_with("CORVUS_SECRET_"));
                assert_eq!(metadata.allowed_hosts, vec!["api.github.com".to_string()]);
                metadata.placeholder
            }
            other => panic!("respuesta inesperada en VaultSet: {other:?}"),
        };

        let (resp, raw_vault_list) =
            send_ipc(&mut reader, &mut write_half, &IpcRequest::VaultList).await;
        assert!(!raw_vault_list.contains(secret_val));
        match resp {
            IpcResponse::Ok {
                payload: IpcPayload::VaultEntries(entries),
            } => {
                assert_eq!(entries.len(), 1);
                assert_eq!(entries[0].placeholder, placeholder);
            }
            other => panic!("respuesta inesperada en VaultList: {other:?}"),
        }

        // 4. CreateSession sobre el repositorio Git temporal.
        let (resp, _) = send_ipc(
            &mut reader,
            &mut write_half,
            &IpcRequest::CreateSession {
                repo_path: repo.path().to_path_buf(),
                branch_name: None,
                model: "mock-coder:7b".to_string(),
                profile: CapabilityProfile::LocalCompact,
                network_policy: NetworkPolicy::DenyAll,
            },
        )
        .await;
        let session = match resp {
            IpcResponse::Ok {
                payload: IpcPayload::SessionCreated(s),
            } => s,
            other => panic!("respuesta inesperada en CreateSession: {other:?}"),
        };
        assert_eq!(session.status, SessionStatus::Active);
        assert!(session.worktree_path.exists());

        // 5. Primer SendPrompt: escribe src/hello.txt y crea checkpoint automático pre-write_file.
        let (resp, _) = send_ipc(
            &mut reader,
            &mut write_half,
            &IpcRequest::SendPrompt {
                session_id: session.session_id,
                prompt: "Crea src/hello.txt".to_string(),
            },
        )
        .await;
        match resp {
            IpcResponse::Ok {
                payload:
                    IpcPayload::PromptCompleted {
                        session_id,
                        response,
                        iterations,
                        total_tokens,
                        tripped_breaker,
                        diff,
                    },
            } => {
                assert_eq!(session_id, session.session_id);
                assert_eq!(response, "Archivo src/hello.txt creado.");
                assert_eq!(iterations, 2);
                assert_eq!(total_tokens, 165);
                assert!(tripped_breaker.is_none());
                assert_eq!(diff.files.len(), 1);
                assert_eq!(diff.files[0].path, "src/hello.txt");
            }
            other => panic!("respuesta inesperada en SendPrompt 1: {other:?}"),
        }
        assert!(session.worktree_path.join("src/hello.txt").exists());

        // 6. Segundo SendPrompt: debe incluir el historial del primer turno.
        let (resp, _) = send_ipc(
            &mut reader,
            &mut write_half,
            &IpcRequest::SendPrompt {
                session_id: session.session_id,
                prompt: "¿Qué archivo creaste?".to_string(),
            },
        )
        .await;
        match resp {
            IpcResponse::Ok {
                payload: IpcPayload::PromptCompleted { response, .. },
            } => {
                assert_eq!(response, "Recuerdo que creamos src/hello.txt.");
            }
            other => panic!("respuesta inesperada en SendPrompt 2: {other:?}"),
        }

        let recorded = mock_llm.recorded_requests();
        assert_eq!(recorded.len(), 3);
        let third_req = &recorded[2];
        assert!(
            third_req
                .messages
                .iter()
                .any(|m| { m.role == ChatRole::User && m.content == "Crea src/hello.txt" })
        );
        assert!(third_req.messages.iter().any(|m| {
            m.role == ChatRole::Assistant && m.content == "Archivo src/hello.txt creado."
        }));

        // 7. GetDiff.
        let (resp, _) = send_ipc(
            &mut reader,
            &mut write_half,
            &IpcRequest::GetDiff {
                session_id: session.session_id,
            },
        )
        .await;
        match resp {
            IpcResponse::Ok {
                payload: IpcPayload::Diff(diff),
            } => {
                assert_eq!(diff.files.len(), 1);
                assert_eq!(diff.files[0].path, "src/hello.txt");
            }
            other => panic!("respuesta inesperada en GetDiff: {other:?}"),
        }

        // 8. ListCheckpoints: init + pre-write_file.
        let (resp, _) = send_ipc(
            &mut reader,
            &mut write_half,
            &IpcRequest::ListCheckpoints {
                session_id: session.session_id,
            },
        )
        .await;
        let checkpoints = match resp {
            IpcResponse::Ok {
                payload: IpcPayload::Checkpoints(cps),
            } => cps,
            other => panic!("respuesta inesperada en ListCheckpoints: {other:?}"),
        };
        assert_eq!(checkpoints.len(), 2);
        assert_eq!(checkpoints[0].id, CheckpointId::new("0001-init"));
        assert_eq!(checkpoints[1].id, CheckpointId::new("0002-pre-write_file"));

        // 9. Rollback a init: src/hello.txt debe desaparecer.
        let (resp, _) = send_ipc(
            &mut reader,
            &mut write_half,
            &IpcRequest::Rollback {
                session_id: session.session_id,
                checkpoint_id: CheckpointId::new("init"),
            },
        )
        .await;
        assert_eq!(
            resp,
            IpcResponse::ok(IpcPayload::RolledBack {
                session_id: session.session_id,
                checkpoint_id: CheckpointId::new("0001-init"),
            })
        );
        assert!(!session.worktree_path.join("src/hello.txt").exists());

        // 10. GetEvents: comprobar trazabilidad completa.
        let (resp, _) = send_ipc(
            &mut reader,
            &mut write_half,
            &IpcRequest::GetEvents {
                session_id: session.session_id,
                limit: None,
            },
        )
        .await;
        let events = match resp {
            IpcResponse::Ok {
                payload: IpcPayload::Events(evs),
            } => evs,
            other => panic!("respuesta inesperada en GetEvents: {other:?}"),
        };
        assert!(
            events
                .iter()
                .any(|e| matches!(e.event, AgentEvent::SessionCreated { .. }))
        );
        assert!(
            events
                .iter()
                .any(|e| matches!(e.event, AgentEvent::WorktreePrepared { .. }))
        );
        assert!(events.iter().any(|e| matches!(
            &e.event,
            AgentEvent::CheckpointCreated { label, .. } if label == "pre-write_file"
        )));
        assert!(
            events
                .iter()
                .any(|e| matches!(e.event, AgentEvent::PromptSubmitted { .. }))
        );
        assert!(
            events
                .iter()
                .any(|e| matches!(e.event, AgentEvent::ToolCallCompleted { success: true, .. }))
        );
        assert!(
            events
                .iter()
                .any(|e| matches!(e.event, AgentEvent::DiffUpdated { .. }))
        );
        assert!(
            events
                .iter()
                .any(|e| matches!(e.event, AgentEvent::CheckpointRolledBack { .. }))
        );

        // 11. CloseSession eliminando el worktree y rechazando prompts posteriores.
        let (resp, _) = send_ipc(
            &mut reader,
            &mut write_half,
            &IpcRequest::CloseSession {
                session_id: session.session_id,
                remove_worktree: true,
            },
        )
        .await;
        assert_eq!(
            resp,
            IpcResponse::ok(IpcPayload::SessionClosed {
                session_id: session.session_id,
            })
        );
        assert!(!session.worktree_path.exists());

        let (closed_err, _) = send_ipc(
            &mut reader,
            &mut write_half,
            &IpcRequest::SendPrompt {
                session_id: session.session_id,
                prompt: "Otro prompt".to_string(),
            },
        )
        .await;
        assert!(matches!(
            closed_err,
            IpcResponse::Err { code, .. } if code == "policy_denied"
        ));

        // 12. Petición JSON inválida no tumba la conexión y devuelve config_error.
        write_half.write_all(b"{json_invalido}\n").await.unwrap();
        write_half.flush().await.unwrap();
        let mut bad_line = String::new();
        reader.read_line(&mut bad_line).await.unwrap();
        let bad_resp: IpcResponse = serde_json::from_str(bad_line.trim_end()).unwrap();
        assert!(matches!(
            bad_resp,
            IpcResponse::Err { code, .. } if code == "config_error"
        ));

        // 13. Shutdown: responde ShuttingDown y borra el archivo .sock.
        let (resp, _) = send_ipc(&mut reader, &mut write_half, &IpcRequest::Shutdown).await;
        assert_eq!(resp, IpcResponse::ok(IpcPayload::ShuttingDown));

        server_task.await.unwrap().unwrap();
        assert!(!sock_path.exists());
    }

    #[tokio::test]
    async fn daemon_loads_project_policy_and_restores_status_on_llm_error() {
        let tmp = TempDir::new().unwrap();
        let repo = init_git_repo();
        fs::write(
            repo.path().join(".corvus-policy.toml"),
            r#"
[sandbox.network]
mode = "allowlist"
hosts = ["crates.io"]

[circuit_breaker]
max_iterations = 1
"#,
        )
        .unwrap();

        let sock_path = tmp.path().join("private/corvusd.sock");
        let db_path = tmp.path().join("corvusd.db");

        // Respuesta 1 dispara loop con read_file -> max_iterations=1 corta antes del turno 2;
        // la segunda petición SendPrompt recibe el error del LLM.
        let mock_llm = Arc::new(MockLlmProvider::new(vec![
            Ok(LlmResponse {
                content: String::new(),
                thinking: None,
                tool_calls: vec![ToolCallRequest {
                    id: "c1".to_string(),
                    name: "read_file".to_string(),
                    arguments: json!({ "path": "README.md" }),
                }],
                usage: LlmUsage {
                    prompt_tokens: 10,
                    completion_tokens: 5,
                    total_tokens: 15,
                },
                raw_finish_reason: None,
            }),
            Err(CorvusError::Llm("Ollama desconectado".to_string())),
        ]));

        let state = Arc::new(
            DaemonState::with_provider(&db_path, &sock_path, "http://127.0.0.1:11434", mock_llm)
                .unwrap(),
        );
        let server = UnixIpcServer::bind(Arc::clone(&state)).await.unwrap();
        let sock_dir_mode = fs::metadata(sock_path.parent().unwrap())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(sock_dir_mode, 0o700);

        let server_task = tokio::spawn(server.run());
        let stream = UnixStream::connect(&sock_path).await.unwrap();
        let (read_half, mut write_half) = stream.into_split();
        let mut reader = BufReader::new(read_half);

        let (created_resp, _) = send_ipc(
            &mut reader,
            &mut write_half,
            &IpcRequest::CreateSession {
                repo_path: repo.path().to_path_buf(),
                branch_name: Some("feat/policy-test".to_string()),
                model: "mock".to_string(),
                profile: CapabilityProfile::Frontier,
                network_policy: NetworkPolicy::DenyAll,
            },
        )
        .await;
        let session = match created_resp {
            IpcResponse::Ok {
                payload: IpcPayload::SessionCreated(s),
            } => s,
            other => panic!("esperaba SessionCreated, obtenido: {other:?}"),
        };
        assert_eq!(
            session.network_policy,
            NetworkPolicy::Allowlist(vec!["crates.io".to_string()])
        );

        // Prompt 1: dispara circuit breaker de max_iterations = 1 desde .corvus-policy.toml.
        let (prompt1_resp, _) = send_ipc(
            &mut reader,
            &mut write_half,
            &IpcRequest::SendPrompt {
                session_id: session.session_id,
                prompt: "Lee README".to_string(),
            },
        )
        .await;
        match prompt1_resp {
            IpcResponse::Ok {
                payload:
                    IpcPayload::PromptCompleted {
                        tripped_breaker,
                        iterations,
                        ..
                    },
            } => {
                assert_eq!(iterations, 1);
                assert!(tripped_breaker.is_some());
            }
            other => panic!("respuesta inesperada en Prompt 1: {other:?}"),
        }

        // Prompt 2: falla el LLM -> debe devolver llm_error y restaurar estado Error (no quedar Busy).
        let (prompt2_resp, _) = send_ipc(
            &mut reader,
            &mut write_half,
            &IpcRequest::SendPrompt {
                session_id: session.session_id,
                prompt: "Segundo intento".to_string(),
            },
        )
        .await;
        assert!(matches!(
            prompt2_resp,
            IpcResponse::Err { code, .. } if code == "llm_error"
        ));

        let stored = state
            .store()
            .get_session(session.session_id)
            .unwrap()
            .unwrap();
        assert_eq!(stored.status, SessionStatus::Error);

        let _ = send_ipc(&mut reader, &mut write_half, &IpcRequest::Shutdown).await;
        server_task.await.unwrap().unwrap();
    }

    fn collect_md_files(root: &Path, out: &mut Vec<PathBuf>) {
        if let Ok(entries) = fs::read_dir(root) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    collect_md_files(&path, out);
                } else if path.extension().and_then(|e| e.to_str()) == Some("md") {
                    out.push(path);
                }
            }
        }
    }

    #[tokio::test]
    async fn ipc_memory_graph_inbox_system1_and_vault_sync_end_to_end() {
        let tmp = TempDir::new().unwrap();
        let repo = init_git_repo();
        let sock_path = tmp.path().join("run/corvusd.sock");
        let db_path = tmp.path().join("db/corvusd.db");
        let vault_path = tmp.path().join("obsidian-vault");

        let mock_llm = Arc::new(MockLlmProvider::new(vec![Ok(LlmResponse {
            content: "Usaremos thiserror en crates de librería.".to_string(),
            thinking: None,
            tool_calls: vec![],
            usage: LlmUsage {
                prompt_tokens: 45,
                completion_tokens: 12,
                total_tokens: 57,
            },
            raw_finish_reason: Some("stop".to_string()),
        })]));

        let state = Arc::new(
            DaemonState::with_vault_and_provider(
                &db_path,
                &vault_path,
                &sock_path,
                "http://127.0.0.1:11434",
                mock_llm.clone(),
            )
            .unwrap(),
        );
        let server = UnixIpcServer::bind(Arc::clone(&state)).await.unwrap();
        let server_task = tokio::spawn(server.run());

        let stream = UnixStream::connect(&sock_path).await.unwrap();
        let (read_half, mut write_half) = stream.into_split();
        let mut reader = BufReader::new(read_half);

        // 1. MemoryAdd: insertar memoria del proyecto con cuerpo extenso.
        let (resp, _) = send_ipc(
            &mut reader,
            &mut write_half,
            &IpcRequest::MemoryAdd {
                repo_path: Some(repo.path().to_path_buf()),
                global: false,
                view: GraphView::Semantic,
                layer: MemoryLayer::Semantic,
                title: "Convención de errores Rust".to_string(),
                short_summary: "Usar thiserror para errores de librería".to_string(),
                body: "DETALLE_FRONTIER_SOLAMENTE: Implementar enums tipados con thiserror."
                    .to_string(),
                tags: vec!["rust".to_string(), "errores".to_string()],
            },
        )
        .await;
        let added_node = match resp {
            IpcResponse::Ok {
                payload: IpcPayload::MemoryAdded { node },
            } => node,
            other => panic!("esperaba MemoryAdded, obtenido: {other:?}"),
        };
        assert_eq!(added_node.title, "Convención de errores Rust");

        // Verificar MemoryQuery con enrutamiento automático System-One (views vacío).
        let (resp, _) = send_ipc(
            &mut reader,
            &mut write_half,
            &IpcRequest::MemoryQuery {
                repo_path: repo.path().to_path_buf(),
                query: "convención de errores Rust con thiserror".to_string(),
                views: vec![],
                max_nodes: Some(4),
                include_global: true,
            },
        )
        .await;
        match resp {
            IpcResponse::Ok {
                payload:
                    IpcPayload::MemoryQueryResult {
                        nodes,
                        routed_views,
                    },
            } => {
                assert!(!routed_views.is_empty());
                assert!(nodes.iter().any(|n| n.id == added_node.id));
            }
            other => panic!("esperaba MemoryQueryResult, obtenido: {other:?}"),
        }

        // 2. CreateSession (LocalCompact) y SendPrompt con marcador "Recuerda siempre...".
        let (resp, _) = send_ipc(
            &mut reader,
            &mut write_half,
            &IpcRequest::CreateSession {
                repo_path: repo.path().to_path_buf(),
                branch_name: None,
                model: "mock-coder:7b".to_string(),
                profile: CapabilityProfile::LocalCompact,
                network_policy: NetworkPolicy::DenyAll,
            },
        )
        .await;
        let session = match resp {
            IpcResponse::Ok {
                payload: IpcPayload::SessionCreated(s),
            } => s,
            other => panic!("esperaba SessionCreated, obtenido: {other:?}"),
        };

        let (resp, _) = send_ipc(
            &mut reader,
            &mut write_half,
            &IpcRequest::SendPrompt {
                session_id: session.session_id,
                prompt: "Recuerda siempre usar thiserror para errores en crates Rust".to_string(),
            },
        )
        .await;
        assert!(matches!(
            resp,
            IpcResponse::Ok {
                payload: IpcPayload::PromptCompleted { .. }
            }
        ));

        // Comprobar inyección de memoria resumida (sin body) en CompiledLlmRequest.
        let recorded = mock_llm.recorded_requests();
        assert_eq!(recorded.len(), 1);
        let sys_content = &recorded[0].messages[0].content;
        assert!(sys_content.contains("Convención de errores Rust"));
        assert!(sys_content.contains("Usar thiserror para errores de librería"));
        assert!(!sys_content.contains("DETALLE_FRONTIER_SOLAMENTE"));

        // Comprobar eventos de memoria y creación de propuesta en GetEvents.
        let (resp, _) = send_ipc(
            &mut reader,
            &mut write_half,
            &IpcRequest::GetEvents {
                session_id: session.session_id,
                limit: None,
            },
        )
        .await;
        let events = match resp {
            IpcResponse::Ok {
                payload: IpcPayload::Events(evs),
            } => evs,
            other => panic!("esperaba Events, obtenido: {other:?}"),
        };
        assert!(events.iter().any(|e| matches!(
            &e.event,
            AgentEvent::MemoryRetrieved {
                nodes_count,
                views,
                used_summaries_only: true,
            } if *nodes_count >= 1 && !views.is_empty()
        )));
        assert!(events.iter().any(|e| matches!(
            e.event,
            AgentEvent::MemoryRecorded {
                layer: MemoryLayer::Episodic,
                is_global: false,
                ..
            }
        )));
        assert!(events.iter().any(|e| matches!(
            &e.event,
            AgentEvent::InboxProposalCreated {
                kind: InboxProposalKind::CandidateRule,
                ..
            }
        )));

        // 3. InboxList + InboxDecide(approve = true): promueve a Global y entrena System-One.
        let (resp, _) = send_ipc(
            &mut reader,
            &mut write_half,
            &IpcRequest::InboxList {
                status: Some(InboxProposalStatus::Pending),
            },
        )
        .await;
        let proposals = match resp {
            IpcResponse::Ok {
                payload: IpcPayload::InboxProposals(list),
            } => list,
            other => panic!("esperaba InboxProposals, obtenido: {other:?}"),
        };
        assert_eq!(proposals.len(), 1);
        let proposal = &proposals[0];
        assert_eq!(proposal.kind, InboxProposalKind::CandidateRule);
        assert!(matches!(
            proposal.recommended_action.as_str(),
            "approve" | "review" | "reject"
        ));
        assert!(proposal.confidence > 0.0 && proposal.confidence <= 1.0);

        let (resp, _) = send_ipc(
            &mut reader,
            &mut write_half,
            &IpcRequest::InboxDecide {
                proposal_id: proposal.id.clone(),
                approve: true,
                note: Some("Aprobada por IPC".to_string()),
            },
        )
        .await;
        match resp {
            IpcResponse::Ok {
                payload:
                    IpcPayload::InboxDecided {
                        proposal: decided,
                        promoted_node,
                        system1_metrics,
                    },
            } => {
                assert_eq!(decided.status, InboxProposalStatus::Approved);
                let promoted = promoted_node.expect("debe promover nodo Global");
                assert_eq!(promoted.scope, MemoryScope::Global);
                assert!(system1_metrics.labeled_examples >= 1);
                assert!(system1_metrics.model_version >= 1);
            }
            other => panic!("esperaba InboxDecided, obtenido: {other:?}"),
        }

        // Verificar SystemOneStatus y SystemOneTrain.
        let (resp, _) = send_ipc(&mut reader, &mut write_half, &IpcRequest::SystemOneStatus).await;
        match resp {
            IpcResponse::Ok {
                payload: IpcPayload::SystemOneMetrics(m),
            } => assert!(m.labeled_examples >= 1),
            other => panic!("esperaba SystemOneMetrics, obtenido: {other:?}"),
        }
        let (resp, _) = send_ipc(&mut reader, &mut write_half, &IpcRequest::SystemOneTrain).await;
        assert!(matches!(
            resp,
            IpcResponse::Ok {
                payload: IpcPayload::SystemOneMetrics(_)
            }
        ));

        // 4. MemoryCorrect + MemoryStats + MemorySyncVault: genera .md en bóveda Obsidian.
        let (resp, _) = send_ipc(
            &mut reader,
            &mut write_half,
            &IpcRequest::MemoryCorrect {
                repo_path: repo.path().to_path_buf(),
                target_node_id: added_node.id.clone(),
                new_title: "Convención de errores Rust v2".to_string(),
                new_summary: "Usar thiserror en librerías y anyhow en binarios".to_string(),
                new_body: "Regla actualizada para distinguir librerías y CLIs.".to_string(),
                reason: "Aclarar uso en binarios".to_string(),
            },
        )
        .await;
        match resp {
            IpcResponse::Ok {
                payload:
                    IpcPayload::MemoryCorrected {
                        new_node,
                        superseded_id,
                    },
            } => {
                assert_eq!(superseded_id, added_node.id);
                assert_eq!(new_node.title, "Convención de errores Rust v2");
            }
            other => panic!("esperaba MemoryCorrected, obtenido: {other:?}"),
        }

        let (resp, _) = send_ipc(
            &mut reader,
            &mut write_half,
            &IpcRequest::MemoryStats {
                repo_path: Some(repo.path().to_path_buf()),
            },
        )
        .await;
        match resp {
            IpcResponse::Ok {
                payload: IpcPayload::MemoryStats(stats),
            } => {
                assert!(stats.superseded_nodes >= 1);
                assert!(stats.global_nodes >= 1);
                assert!(stats.active_nodes >= 1);
                assert_eq!(stats.vault_path, vault_path);
            }
            other => panic!("esperaba MemoryStats, obtenido: {other:?}"),
        }

        let (resp, _) = send_ipc(&mut reader, &mut write_half, &IpcRequest::MemorySyncVault).await;
        match resp {
            IpcResponse::Ok {
                payload: IpcPayload::VaultSynced(report),
            } => {
                assert!(report.exported_files >= 1);
                assert_eq!(report.vault_path, vault_path);
            }
            other => panic!("esperaba VaultSynced, obtenido: {other:?}"),
        }

        let mut md_files = Vec::new();
        collect_md_files(&vault_path, &mut md_files);
        assert!(
            !md_files.is_empty(),
            "debe exportar archivos .md a la bóveda Obsidian"
        );
        assert!(
            md_files
                .iter()
                .any(|p| p.to_string_lossy().contains("global")),
            "debe existir al menos una nota .md en global/: {md_files:?}"
        );

        let _ = send_ipc(&mut reader, &mut write_half, &IpcRequest::Shutdown).await;
        server_task.await.unwrap().unwrap();
    }

    async fn spawn_test_ipc_server(
        tmp: &Path,
        mock_llm: Arc<MockLlmProvider>,
    ) -> (
        Arc<DaemonState>,
        tokio::task::JoinHandle<Result<()>>,
        BufReader<tokio::net::unix::OwnedReadHalf>,
        OwnedWriteHalf,
    ) {
        let sock_path = tmp.join("run/corvusd.sock");
        let db_path = tmp.join("db/corvusd.db");
        let vault_path = tmp.join("vault");
        let state = Arc::new(
            DaemonState::with_vault_and_provider(
                &db_path,
                &vault_path,
                &sock_path,
                "http://127.0.0.1:11434",
                mock_llm,
            )
            .unwrap(),
        );
        let server = UnixIpcServer::bind(Arc::clone(&state)).await.unwrap();
        let server_task = tokio::spawn(server.run());
        let stream = UnixStream::connect(&sock_path).await.unwrap();
        let (read_half, write_half) = stream.into_split();
        (state, server_task, BufReader::new(read_half), write_half)
    }

    fn echo_wasm_bytes() -> Vec<u8> {
        wat::parse_str(
            r#"
            (module
              (memory (export "memory") 1)
              (global $heap (mut i32) (i32.const 1024))
              (data (i32.const 0) "ok:")

              (func $alloc (export "alloc") (param $size i32) (result i32)
                (local $ptr i32)
                (local.set $ptr (global.get $heap))
                (global.set $heap (i32.add (global.get $heap) (local.get $size)))
                (local.get $ptr)
              )

              (func (export "run") (param $ptr i32) (param $len i32) (result i64)
                (local $out_ptr i32)
                (local $i i32)
                (local $total_len i32)
                (local.set $total_len (i32.add (i32.const 3) (local.get $len)))
                (local.set $out_ptr (call $alloc (local.get $total_len)))
                (i32.store8 (local.get $out_ptr) (i32.load8_u (i32.const 0)))
                (i32.store8 (i32.add (local.get $out_ptr) (i32.const 1)) (i32.load8_u (i32.const 1)))
                (i32.store8 (i32.add (local.get $out_ptr) (i32.const 2)) (i32.load8_u (i32.const 2)))
                (local.set $i (i32.const 0))
                (block $break
                  (loop $copy
                    (br_if $break (i32.ge_u (local.get $i) (local.get $len)))
                    (i32.store8
                      (i32.add (i32.add (local.get $out_ptr) (i32.const 3)) (local.get $i))
                      (i32.load8_u (i32.add (local.get $ptr) (local.get $i)))
                    )
                    (local.set $i (i32.add (local.get $i) (i32.const 1)))
                    (br $copy)
                  )
                )
                (i64.or
                  (i64.shl (i64.extend_i32_u (local.get $out_ptr)) (i64.const 32))
                  (i64.extend_i32_u (local.get $total_len))
                )
              )
            )
            "#,
        )
        .expect("WAT de eco UTF-8 debe compilar")
    }

    #[tokio::test]
    async fn ipc_skill_install_inbox_decide_and_wasm_run() {
        let tmp = TempDir::new().unwrap();
        let mock_llm = Arc::new(MockLlmProvider::new(vec![]));
        let (state, server_task, mut reader, mut write_half) =
            spawn_test_ipc_server(tmp.path(), mock_llm).await;

        let skill_src = tmp.path().join("echo-wasm-src");
        fs::create_dir_all(&skill_src).unwrap();
        fs::write(
            skill_src.join("skill.toml"),
            r#"
name = "echo-wasm"
version = "0.1.0"
description = "Skill WASM determinista de eco"
execution_mode = "wasm"
entrypoint = "echo.wasm"
"#,
        )
        .unwrap();
        fs::write(
            skill_src.join("SKILL.md"),
            "# Echo WASM\nEjecución aislada con fuel limitado.\n",
        )
        .unwrap();
        fs::write(skill_src.join("echo.wasm"), echo_wasm_bytes()).unwrap();

        // 1. Instalar localmente -> queda en Quarantined y propone al Inbox.
        let (resp, _) = send_ipc(
            &mut reader,
            &mut write_half,
            &IpcRequest::SkillInstallLocal {
                source_dir: skill_src,
            },
        )
        .await;
        let expected_proposal_id = match resp {
            IpcResponse::Ok {
                payload: IpcPayload::SkillInstalled { skill, proposal_id },
            } => {
                assert_eq!(skill.manifest.name, "echo-wasm");
                assert_eq!(skill.status, SkillStatus::Quarantined);
                assert_eq!(skill.scan_report.verdict, SkillScanVerdict::Safe);
                proposal_id.expect("debe crear propuesta CandidateSkill en Inbox")
            }
            other => panic!("esperaba SkillInstalled, obtenido: {other:?}"),
        };

        // En cuarentena no puede ejecutarse.
        let (quarantined_err, _) = send_ipc(
            &mut reader,
            &mut write_half,
            &IpcRequest::SkillRun {
                name: "echo-wasm".to_string(),
                input: "bloqueado".to_string(),
                session_id: None,
            },
        )
        .await;
        assert!(matches!(
            quarantined_err,
            IpcResponse::Err { code, .. } if code == "policy_denied"
        ));

        // 2. Aparece en InboxList.
        let (resp, _) = send_ipc(
            &mut reader,
            &mut write_half,
            &IpcRequest::InboxList {
                status: Some(InboxProposalStatus::Pending),
            },
        )
        .await;
        match resp {
            IpcResponse::Ok {
                payload: IpcPayload::InboxProposals(list),
            } => {
                assert!(list.iter().any(|p| {
                    p.id == expected_proposal_id
                        && p.kind == InboxProposalKind::CandidateSkill
                        && p.source_node_id.as_deref() == Some("skill:echo-wasm")
                }));
            }
            other => panic!("esperaba InboxProposals, obtenido: {other:?}"),
        }

        // 3. InboxDecide(approve: true) -> promueve a Global y activa la skill.
        let (resp, _) = send_ipc(
            &mut reader,
            &mut write_half,
            &IpcRequest::InboxDecide {
                proposal_id: expected_proposal_id,
                approve: true,
                note: Some("Aprobada en test IPC".to_string()),
            },
        )
        .await;
        match resp {
            IpcResponse::Ok {
                payload:
                    IpcPayload::InboxDecided {
                        proposal,
                        promoted_node,
                        system1_metrics,
                    },
            } => {
                assert_eq!(proposal.status, InboxProposalStatus::Approved);
                let global = promoted_node.expect("debe promover a memoria Global");
                assert_eq!(global.scope, MemoryScope::Global);
                assert!(system1_metrics.labeled_examples >= 1);
            }
            other => panic!("esperaba InboxDecided, obtenido: {other:?}"),
        }

        // Verificar que la skill pasó a Active en el registro.
        let (resp, _) = send_ipc(
            &mut reader,
            &mut write_half,
            &IpcRequest::SkillList {
                status: Some(SkillStatus::Active),
            },
        )
        .await;
        match resp {
            IpcResponse::Ok {
                payload: IpcPayload::Skills(skills),
            } => {
                assert_eq!(skills.len(), 1);
                assert_eq!(skills[0].manifest.name, "echo-wasm");
                assert_eq!(skills[0].status, SkillStatus::Active);
            }
            other => panic!("esperaba Skills activas, obtenido: {other:?}"),
        }
        assert_eq!(
            state
                .skills()
                .get_record("echo-wasm")
                .unwrap()
                .unwrap()
                .status,
            SkillStatus::Active
        );

        // 4. SkillRun -> ejecuta WASM y consume fuel > 0.
        let (resp, _) = send_ipc(
            &mut reader,
            &mut write_half,
            &IpcRequest::SkillRun {
                name: "echo-wasm".to_string(),
                input: "hito3".to_string(),
                session_id: None,
            },
        )
        .await;
        match resp {
            IpcResponse::Ok {
                payload: IpcPayload::SkillExecuted(out),
            } => {
                assert_eq!(out.skill_name, "echo-wasm");
                assert_eq!(out.mode, SkillExecutionMode::Wasm);
                assert_eq!(out.exit_code, 0);
                assert_eq!(out.output, "ok:hito3");
                assert!(out.fuel_consumed.is_some_and(|fuel| fuel > 0));
            }
            other => panic!("esperaba SkillExecuted, obtenido: {other:?}"),
        }

        let _ = send_ipc(&mut reader, &mut write_half, &IpcRequest::Shutdown).await;
        server_task.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn ipc_diff_annotate_list_and_review_send() {
        let tmp = TempDir::new().unwrap();
        let repo = init_git_repo();
        let mock_llm = Arc::new(MockLlmProvider::new(vec![
            Ok(LlmResponse {
                content: r#"<tool_call>{"name": "write_file", "arguments": {"path": "src/lib.rs", "content": "pub fn answer() -> i32 { 1 }\n"}}</tool_call>"#.to_string(),
                thinking: None,
                tool_calls: vec![],
                usage: LlmUsage {
                    prompt_tokens: 40,
                    completion_tokens: 15,
                    total_tokens: 55,
                },
                raw_finish_reason: Some("stop".to_string()),
            }),
            Ok(LlmResponse {
                content: "Archivo src/lib.rs creado.".to_string(),
                thinking: None,
                tool_calls: vec![],
                usage: LlmUsage {
                    prompt_tokens: 55,
                    completion_tokens: 10,
                    total_tokens: 65,
                },
                raw_finish_reason: Some("stop".to_string()),
            }),
            Ok(LlmResponse {
                content: r#"<tool_call>{"name": "write_file", "arguments": {"path": "src/lib.rs", "content": "pub fn answer() -> i32 { 42 }\n"}}</tool_call>"#.to_string(),
                thinking: None,
                tool_calls: vec![],
                usage: LlmUsage {
                    prompt_tokens: 70,
                    completion_tokens: 18,
                    total_tokens: 88,
                },
                raw_finish_reason: Some("stop".to_string()),
            }),
            Ok(LlmResponse {
                content: "Anotaciones aplicadas en src/lib.rs.".to_string(),
                thinking: None,
                tool_calls: vec![],
                usage: LlmUsage {
                    prompt_tokens: 85,
                    completion_tokens: 12,
                    total_tokens: 97,
                },
                raw_finish_reason: Some("stop".to_string()),
            }),
        ]));
        let (_state, server_task, mut reader, mut write_half) =
            spawn_test_ipc_server(tmp.path(), mock_llm.clone()).await;

        let (resp, _) = send_ipc(
            &mut reader,
            &mut write_half,
            &IpcRequest::CreateSession {
                repo_path: repo.path().to_path_buf(),
                branch_name: None,
                model: "mock-coder:7b".to_string(),
                profile: CapabilityProfile::LocalCompact,
                network_policy: NetworkPolicy::DenyAll,
            },
        )
        .await;
        let session = match resp {
            IpcResponse::Ok {
                payload: IpcPayload::SessionCreated(s),
            } => s,
            other => panic!("esperaba SessionCreated, obtenido: {other:?}"),
        };

        let (resp, _) = send_ipc(
            &mut reader,
            &mut write_half,
            &IpcRequest::SendPrompt {
                session_id: session.session_id,
                prompt: "Crea src/lib.rs".to_string(),
            },
        )
        .await;
        assert!(matches!(
            resp,
            IpcResponse::Ok {
                payload: IpcPayload::PromptCompleted { .. }
            }
        ));

        // Validación de línea >= 1.
        let (bad_ann, _) = send_ipc(
            &mut reader,
            &mut write_half,
            &IpcRequest::DiffAnnotate {
                session_id: session.session_id,
                file_path: "src/lib.rs".to_string(),
                line: 0,
                comment: "Inválida".to_string(),
            },
        )
        .await;
        assert!(matches!(
            bad_ann,
            IpcResponse::Err { code, .. } if code == "config_error"
        ));

        // Registrar 2 anotaciones sobre src/lib.rs.
        for comment in ["Devolver 42 en lugar de 1", "Mantener firma pública"] {
            let (resp, _) = send_ipc(
                &mut reader,
                &mut write_half,
                &IpcRequest::DiffAnnotate {
                    session_id: session.session_id,
                    file_path: "src/lib.rs".to_string(),
                    line: 1,
                    comment: comment.to_string(),
                },
            )
            .await;
            match resp {
                IpcResponse::Ok {
                    payload: IpcPayload::DiffAnnotationAdded(ann),
                } => {
                    assert_eq!(ann.session_id, session.session_id);
                    assert_eq!(ann.file_path, "src/lib.rs");
                    assert_eq!(ann.line, 1);
                    assert!(!ann.resolved);
                }
                other => panic!("esperaba DiffAnnotationAdded, obtenido: {other:?}"),
            }
        }

        let (resp, _) = send_ipc(
            &mut reader,
            &mut write_half,
            &IpcRequest::DiffAnnotationsList {
                session_id: session.session_id,
                unresolved_only: true,
            },
        )
        .await;
        match resp {
            IpcResponse::Ok {
                payload: IpcPayload::DiffAnnotations(list),
            } => {
                assert_eq!(list.len(), 2);
                assert!(list.iter().all(|a| !a.resolved));
            }
            other => panic!("esperaba DiffAnnotations, obtenido: {other:?}"),
        }

        // Enviar revisión agrupada -> ejecuta prompt y marca ambas anotaciones como resueltas.
        let (resp, _) = send_ipc(
            &mut reader,
            &mut write_half,
            &IpcRequest::DiffReviewSend {
                session_id: session.session_id,
            },
        )
        .await;
        match resp {
            IpcResponse::Ok {
                payload:
                    IpcPayload::DiffReviewCompleted {
                        session_id,
                        annotations_resolved,
                        response,
                        diff,
                    },
            } => {
                assert_eq!(session_id, session.session_id);
                assert_eq!(annotations_resolved, 2);
                assert_eq!(response, "Anotaciones aplicadas en src/lib.rs.");
                assert!(diff.files.iter().any(|f| f.path == "src/lib.rs"));
            }
            other => panic!("esperaba DiffReviewCompleted, obtenido: {other:?}"),
        }

        let recorded = mock_llm.recorded_requests();
        assert_eq!(recorded.len(), 4);
        let review_user_msg = recorded[2]
            .messages
            .iter()
            .rfind(|m| m.role == ChatRole::User)
            .expect("debe incluir mensaje de usuario con revisión agrupada");
        assert!(review_user_msg.content.contains("### `src/lib.rs`"));
        assert!(
            review_user_msg
                .content
                .contains("Línea 1: Devolver 42 en lugar de 1")
        );
        assert!(
            review_user_msg
                .content
                .contains("Línea 1: Mantener firma pública")
        );

        let (resp, _) = send_ipc(
            &mut reader,
            &mut write_half,
            &IpcRequest::DiffAnnotationsList {
                session_id: session.session_id,
                unresolved_only: true,
            },
        )
        .await;
        match resp {
            IpcResponse::Ok {
                payload: IpcPayload::DiffAnnotations(pending),
            } => assert!(pending.is_empty()),
            other => panic!("esperaba DiffAnnotations vacío, obtenido: {other:?}"),
        }

        let (resp, _) = send_ipc(
            &mut reader,
            &mut write_half,
            &IpcRequest::DiffAnnotationsList {
                session_id: session.session_id,
                unresolved_only: false,
            },
        )
        .await;
        match resp {
            IpcResponse::Ok {
                payload: IpcPayload::DiffAnnotations(all),
            } => {
                assert_eq!(all.len(), 2);
                assert!(all.iter().all(|a| a.resolved));
            }
            other => panic!("esperaba DiffAnnotations resueltas, obtenido: {other:?}"),
        }

        let (empty_review, _) = send_ipc(
            &mut reader,
            &mut write_half,
            &IpcRequest::DiffReviewSend {
                session_id: session.session_id,
            },
        )
        .await;
        assert!(matches!(
            empty_review,
            IpcResponse::Err { code, .. } if code == "config_error"
        ));

        let (resp, _) = send_ipc(
            &mut reader,
            &mut write_half,
            &IpcRequest::GetEvents {
                session_id: session.session_id,
                limit: None,
            },
        )
        .await;
        match resp {
            IpcResponse::Ok {
                payload: IpcPayload::Events(events),
            } => {
                assert!(events.iter().any(|e| matches!(
                    &e.event,
                    AgentEvent::DiffAnnotated { file_path, line }
                        if file_path == "src/lib.rs" && *line == 1
                )));
            }
            other => panic!("esperaba Events, obtenido: {other:?}"),
        }

        let _ = send_ipc(&mut reader, &mut write_half, &IpcRequest::Shutdown).await;
        server_task.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn ipc_dag_run_and_fanout_run_over_git_repo() {
        assert!(
            resolve_bwrap_binary_path().is_some(),
            "bubblewrap (bwrap) debe estar disponible para DagRun y FanOutRun"
        );

        let tmp = TempDir::new().unwrap();
        let repo = init_git_repo();
        let mock_llm = Arc::new(MockLlmProvider::new(vec![
            Ok(LlmResponse {
                content: "Candidato A completado".to_string(),
                thinking: None,
                tool_calls: vec![],
                usage: LlmUsage {
                    prompt_tokens: 30,
                    completion_tokens: 10,
                    total_tokens: 40,
                },
                raw_finish_reason: Some("stop".to_string()),
            }),
            Ok(LlmResponse {
                content: "Candidato B completado".to_string(),
                thinking: None,
                tool_calls: vec![],
                usage: LlmUsage {
                    prompt_tokens: 30,
                    completion_tokens: 10,
                    total_tokens: 40,
                },
                raw_finish_reason: Some("stop".to_string()),
            }),
        ]));
        let (_state, server_task, mut reader, mut write_half) =
            spawn_test_ipc_server(tmp.path(), mock_llm.clone()).await;

        let (resp, _) = send_ipc(
            &mut reader,
            &mut write_half,
            &IpcRequest::CreateSession {
                repo_path: repo.path().to_path_buf(),
                branch_name: None,
                model: "mock-coder:7b".to_string(),
                profile: CapabilityProfile::LocalCompact,
                network_policy: NetworkPolicy::DenyAll,
            },
        )
        .await;
        let session = match resp {
            IpcResponse::Ok {
                payload: IpcPayload::SessionCreated(s),
            } => s,
            other => panic!("esperaba SessionCreated, obtenido: {other:?}"),
        };

        // 1. DagRun con pasos sandbox_command encadenados por interpolación.
        let pipeline_toml = r#"
name = "verify-hito3"
description = "Pipeline DAG de verificación en sandbox"

[[steps]]
id = "build"
kind = "sandbox_command"
command = "/bin/sh"
args = ["-c", "echo token-hito3"]

[[steps]]
id = "verify"
kind = "sandbox_command"
depends_on = ["build"]
command = "/bin/sh"
args = ["-c", "echo ok:{{prev.build.output}}"]
"#;
        let (resp, _) = send_ipc(
            &mut reader,
            &mut write_half,
            &IpcRequest::DagRun {
                session_id: session.session_id,
                pipeline_toml: pipeline_toml.to_string(),
            },
        )
        .await;
        match resp {
            IpcResponse::Ok {
                payload: IpcPayload::DagCompleted(report),
            } => {
                assert!(report.succeeded);
                assert_eq!(report.pipeline_name, "verify-hito3");
                assert_eq!(report.session_id, session.session_id);
                assert_eq!(report.execution_order, vec!["build", "verify"]);
                assert_eq!(report.steps.len(), 2);
                assert!(
                    report
                        .steps
                        .iter()
                        .all(|s| s.status == DagStepStatus::Succeeded && s.checkpoint_id.is_some())
                );
                assert_eq!(report.steps[1].output, "ok:token-hito3");
            }
            other => panic!("esperaba DagCompleted, obtenido: {other:?}"),
        }

        let (resp, _) = send_ipc(
            &mut reader,
            &mut write_half,
            &IpcRequest::GetEvents {
                session_id: session.session_id,
                limit: None,
            },
        )
        .await;
        match resp {
            IpcResponse::Ok {
                payload: IpcPayload::Events(events),
            } => {
                let dag_events = events
                    .iter()
                    .filter(|e| {
                        matches!(
                            &e.event,
                            AgentEvent::DagStepFinished {
                                pipeline,
                                status: DagStepStatus::Succeeded,
                                ..
                            } if pipeline == "verify-hito3"
                        )
                    })
                    .count();
                assert_eq!(dag_events, 2);
            }
            other => panic!("esperaba Events del DAG, obtenido: {other:?}"),
        }

        // 2. Añadir memoria para comprobar su inyección en FanOutRun.
        let (resp, _) = send_ipc(
            &mut reader,
            &mut write_half,
            &IpcRequest::MemoryAdd {
                repo_path: Some(repo.path().to_path_buf()),
                global: false,
                view: GraphView::Semantic,
                layer: MemoryLayer::Semantic,
                title: "Regla FanOut".to_string(),
                short_summary: "MEMORIA_FANOUT_INYECTADA".to_string(),
                body: "Comprobar README.md antes de responder.".to_string(),
                tags: vec!["fanout".to_string()],
            },
        )
        .await;
        assert!(matches!(resp, IpcResponse::Ok { .. }));

        // 3. FanOutRun con 2 candidatos paralelos y limpieza automática de worktrees.
        let (resp, _) = send_ipc(
            &mut reader,
            &mut write_half,
            &IpcRequest::FanOutRun {
                spec: Box::new(FanOutSpec {
                    repo_path: repo.path().to_path_buf(),
                    prompt: "Aplica Regla FanOut sobre README.md".to_string(),
                    candidates: vec![
                        FanOutCandidateSpec {
                            label: "cand-1".to_string(),
                            model: "mock-a".to_string(),
                            profile: CapabilityProfile::LocalCompact,
                            byoa_preset: None,
                        },
                        FanOutCandidateSpec {
                            label: "cand-2".to_string(),
                            model: "mock-b".to_string(),
                            profile: CapabilityProfile::LocalCompact,
                            byoa_preset: None,
                        },
                    ],
                    network_policy: NetworkPolicy::DenyAll,
                    verify_command: Some(vec![
                        "/bin/sh".to_string(),
                        "-c".to_string(),
                        "test -f README.md".to_string(),
                    ]),
                    cleanup_worktrees: true,
                }),
            },
        )
        .await;
        match resp {
            IpcResponse::Ok {
                payload: IpcPayload::FanOutCompleted(report),
            } => {
                assert_eq!(report.candidates.len(), 2);
                assert!(
                    report
                        .candidates
                        .iter()
                        .all(|c| c.success && c.verify_exit_code == Some(0))
                );
                assert_eq!(report.winner_label.as_deref(), Some("cand-1"));
            }
            other => panic!("esperaba FanOutCompleted, obtenido: {other:?}"),
        }

        let recorded = mock_llm.recorded_requests();
        assert_eq!(recorded.len(), 2);
        assert!(
            recorded
                .iter()
                .all(|req| req.messages[0].content.contains("MEMORIA_FANOUT_INYECTADA"))
        );

        let worktrees = WorktreeManager::list_worktrees(repo.path()).unwrap();
        assert_eq!(
            worktrees.len(),
            1,
            "solo debe permanecer el worktree de la sesión principal tras limpiar FanOut"
        );

        let _ = send_ipc(&mut reader, &mut write_half, &IpcRequest::Shutdown).await;
        server_task.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn ipc_mcp_requests_over_unix_socket() {
        let tmp = TempDir::new().unwrap();
        let repo = init_git_repo();
        let mock_llm = Arc::new(MockLlmProvider::new(vec![]));
        let (_state, server_task, mut reader, mut write_half) =
            spawn_test_ipc_server(tmp.path(), mock_llm).await;

        // Preparar una skill activa y una memoria para consultarlas vía MCP.
        let skill_src = tmp.path().join("rust-guide-src");
        fs::create_dir_all(&skill_src).unwrap();
        fs::write(
            skill_src.join("skill.toml"),
            "name = \"rust-guide\"\nversion = \"0.1.0\"\ndescription = \"Guía limpia\"\n",
        )
        .unwrap();
        fs::write(
            skill_src.join("SKILL.md"),
            "# Rust Guide\nUsa Result tipado con thiserror.\n",
        )
        .unwrap();

        let (resp, _) = send_ipc(
            &mut reader,
            &mut write_half,
            &IpcRequest::SkillInstallLocal {
                source_dir: skill_src,
            },
        )
        .await;
        assert!(matches!(
            resp,
            IpcResponse::Ok {
                payload: IpcPayload::SkillInstalled { .. }
            }
        ));

        let (resp, _) = send_ipc(
            &mut reader,
            &mut write_half,
            &IpcRequest::SkillDecide {
                name: "rust-guide".to_string(),
                approve: true,
                note: Some("Activar para MCP".to_string()),
            },
        )
        .await;
        match resp {
            IpcResponse::Ok {
                payload:
                    IpcPayload::SkillDecided {
                        skill,
                        system1_metrics,
                    },
            } => {
                assert_eq!(skill.status, SkillStatus::Active);
                assert!(system1_metrics.is_some());
            }
            other => panic!("esperaba SkillDecided, obtenido: {other:?}"),
        }

        let (resp, _) = send_ipc(
            &mut reader,
            &mut write_half,
            &IpcRequest::MemoryAdd {
                repo_path: Some(repo.path().to_path_buf()),
                global: false,
                view: GraphView::Semantic,
                layer: MemoryLayer::Semantic,
                title: "Patrón MCP".to_string(),
                short_summary: "Responder JSON-RPC 2.0 sobre Unix socket".to_string(),
                body: "Mantener protocolo estándar MCP 2024-11-05.".to_string(),
                tags: vec!["mcp".to_string()],
            },
        )
        .await;
        assert!(matches!(resp, IpcResponse::Ok { .. }));

        // 1. initialize.
        let (resp, _) = send_ipc(
            &mut reader,
            &mut write_half,
            &IpcRequest::McpRequest {
                raw_json: r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#
                    .to_string(),
            },
        )
        .await;
        match resp {
            IpcResponse::Ok {
                payload: IpcPayload::McpResponse { raw_json },
            } => {
                let parsed: Value =
                    serde_json::from_str(&raw_json.expect("respuesta init")).unwrap();
                assert_eq!(parsed["id"], 1);
                assert_eq!(parsed["result"]["protocolVersion"], "2024-11-05");
                assert_eq!(parsed["result"]["serverInfo"]["name"], "corvus-mcp");
            }
            other => panic!("esperaba McpResponse initialize, obtenido: {other:?}"),
        }

        // 2. notifications/initialized -> raw_json: None.
        let (resp, _) = send_ipc(
            &mut reader,
            &mut write_half,
            &IpcRequest::McpRequest {
                raw_json: r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#.to_string(),
            },
        )
        .await;
        assert_eq!(
            resp,
            IpcResponse::ok(IpcPayload::McpResponse { raw_json: None })
        );

        // 3. tools/list.
        let (resp, _) = send_ipc(
            &mut reader,
            &mut write_half,
            &IpcRequest::McpRequest {
                raw_json: r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#.to_string(),
            },
        )
        .await;
        match resp {
            IpcResponse::Ok {
                payload: IpcPayload::McpResponse { raw_json },
            } => {
                let parsed: Value =
                    serde_json::from_str(&raw_json.expect("respuesta tools/list")).unwrap();
                let tools = parsed["result"]["tools"].as_array().unwrap();
                assert!(tools.iter().any(|t| t["name"] == "corvus_skill_list"));
                assert!(tools.iter().any(|t| t["name"] == "corvus_memory_query"));
            }
            other => panic!("esperaba McpResponse tools/list, obtenido: {other:?}"),
        }

        // 4. tools/call corvus_skill_list.
        let (resp, _) = send_ipc(
            &mut reader,
            &mut write_half,
            &IpcRequest::McpRequest {
                raw_json: json!({
                    "jsonrpc": "2.0",
                    "id": 3,
                    "method": "tools/call",
                    "params": {
                        "name": "corvus_skill_list",
                        "arguments": {}
                    }
                })
                .to_string(),
            },
        )
        .await;
        match resp {
            IpcResponse::Ok {
                payload: IpcPayload::McpResponse { raw_json },
            } => {
                let parsed: Value =
                    serde_json::from_str(&raw_json.expect("respuesta corvus_skill_list")).unwrap();
                assert_eq!(parsed["result"]["isError"], false);
                let text = parsed["result"]["content"][0]["text"].as_str().unwrap();
                let skills: Vec<SkillRecord> = serde_json::from_str(text).unwrap();
                assert!(
                    skills
                        .iter()
                        .any(|s| s.manifest.name == "rust-guide" && s.status == SkillStatus::Active)
                );
            }
            other => panic!("esperaba McpResponse corvus_skill_list, obtenido: {other:?}"),
        }

        // 5. tools/call corvus_memory_query.
        let (resp, _) = send_ipc(
            &mut reader,
            &mut write_half,
            &IpcRequest::McpRequest {
                raw_json: json!({
                    "jsonrpc": "2.0",
                    "id": 4,
                    "method": "tools/call",
                    "params": {
                        "name": "corvus_memory_query",
                        "arguments": {
                            "repo_path": repo.path(),
                            "query": "Patrón MCP JSON-RPC",
                            "max_nodes": 4
                        }
                    }
                })
                .to_string(),
            },
        )
        .await;
        match resp {
            IpcResponse::Ok {
                payload: IpcPayload::McpResponse { raw_json },
            } => {
                let parsed: Value =
                    serde_json::from_str(&raw_json.expect("respuesta corvus_memory_query"))
                        .unwrap();
                assert_eq!(parsed["result"]["isError"], false);
                let text = parsed["result"]["content"][0]["text"].as_str().unwrap();
                let nodes: Vec<MemoryNodeSummary> = serde_json::from_str(text).unwrap();
                assert!(nodes.iter().any(|n| n.title == "Patrón MCP"));
            }
            other => panic!("esperaba McpResponse corvus_memory_query, obtenido: {other:?}"),
        }

        let _ = send_ipc(&mut reader, &mut write_half, &IpcRequest::Shutdown).await;
        server_task.await.unwrap().unwrap();
    }

    async fn read_http_request_for_test(stream: &mut TcpStream) -> (String, String) {
        let mut buf = Vec::new();
        let mut tmp = [0u8; 4096];
        let header_end = loop {
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos;
            }
            let n = tokio::time::timeout(Duration::from_secs(5), stream.read(&mut tmp))
                .await
                .expect("timeout leyendo cabeceras HTTP")
                .expect("error leyendo cabeceras HTTP");
            assert!(n > 0, "EOF prematuro leyendo cabeceras HTTP");
            buf.extend_from_slice(&tmp[..n]);
        };

        let head = String::from_utf8_lossy(&buf[..header_end]).into_owned();
        let content_len = head
            .lines()
            .find_map(|line| {
                let (name, val) = line.split_once(':')?;
                if name.trim().eq_ignore_ascii_case("content-length") {
                    val.trim().parse::<usize>().ok()
                } else {
                    None
                }
            })
            .unwrap_or(0);

        let body_start = header_end + 4;
        while buf.len() < body_start + content_len {
            let n = tokio::time::timeout(Duration::from_secs(5), stream.read(&mut tmp))
                .await
                .expect("timeout leyendo cuerpo HTTP")
                .expect("error leyendo cuerpo HTTP");
            assert!(n > 0, "EOF prematuro leyendo cuerpo HTTP");
            buf.extend_from_slice(&tmp[..n]);
        }

        let body = String::from_utf8_lossy(&buf[body_start..body_start + content_len]).into_owned();
        (head, body)
    }

    async fn write_http_response_for_test(stream: &mut TcpStream, status: &str, body: &str) {
        let resp = format!(
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(resp.as_bytes()).await.unwrap();
        stream.flush().await.unwrap();
        let _ = stream.shutdown().await;
    }

    async fn post_http_json_for_test(addr: SocketAddr, path: &str, body: &[u8]) -> (u16, String) {
        let mut stream = TcpStream::connect(addr).await.unwrap();
        let head = format!(
            "POST {path} HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        stream.write_all(head.as_bytes()).await.unwrap();
        stream.write_all(body).await.unwrap();
        stream.flush().await.unwrap();

        let mut raw = Vec::new();
        stream.read_to_end(&mut raw).await.unwrap();
        let text = String::from_utf8_lossy(&raw).into_owned();
        let (headers, resp_body) = text
            .split_once("\r\n\r\n")
            .expect("respuesta HTTP debe contener separador de cabeceras");
        let status_code: u16 = headers
            .lines()
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
            .expect("debe incluir código HTTP")
            .parse()
            .expect("código HTTP numérico");
        (status_code, resp_body.to_string())
    }

    #[tokio::test]
    async fn ipc_design_targets_and_inspect_with_mock_cdp_and_prompt() {
        let tmp = TempDir::new().unwrap();
        let repo = init_git_repo();
        let mock_llm = Arc::new(MockLlmProvider::new(vec![Ok(LlmResponse {
            content: "Propuesta visual aplicada a #hero.".to_string(),
            thinking: None,
            tool_calls: vec![],
            usage: LlmUsage {
                prompt_tokens: 60,
                completion_tokens: 18,
                total_tokens: 78,
            },
            raw_finish_reason: Some("stop".to_string()),
        })]));
        let (_state, server_task, mut reader, mut write_half) =
            spawn_test_ipc_server(tmp.path(), mock_llm.clone()).await;

        let http_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let http_addr = http_listener.local_addr().unwrap();
        let ws_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ws_addr = ws_listener.local_addr().unwrap();

        let http_server = tokio::spawn(async move {
            let (mut stream, _) = http_listener.accept().await.unwrap();
            let (head, _) = read_http_request_for_test(&mut stream).await;
            assert!(head.starts_with("GET /json/list HTTP/1.1"));
            let body = json!([
                {
                    "id": "page-1",
                    "title": "Landing Corvus",
                    "url": "http://127.0.0.1:3000/",
                    "type": "page",
                    "webSocketDebuggerUrl": format!("ws://{ws_addr}/devtools/page/page-1")
                }
            ])
            .to_string();
            write_http_response_for_test(&mut stream, "200 OK", &body).await;
        });

        let ws_server = tokio::spawn(async move {
            let (stream, _) = ws_listener.accept().await.unwrap();
            let mut ws = accept_async(stream).await.unwrap();

            while let Some(Ok(msg)) = ws.next().await {
                if msg.is_close() {
                    break;
                }
                if !msg.is_text() {
                    continue;
                }
                let req: Value = serde_json::from_str(msg.to_text().unwrap()).unwrap();
                let id = req["id"].as_u64().unwrap();
                let method = req["method"].as_str().unwrap();

                let result = match method {
                    "DOM.enable" | "CSS.enable" => json!({}),
                    "Runtime.evaluate" => json!({
                        "result": {
                            "type": "string",
                            "value": "{\"url\":\"http://127.0.0.1:3000/\",\"title\":\"Landing Corvus\"}"
                        }
                    }),
                    "DOM.getDocument" => json!({ "root": { "nodeId": 1 } }),
                    "DOM.querySelector" => {
                        assert_eq!(req["params"]["selector"], "#hero");
                        json!({ "nodeId": 42 })
                    }
                    "DOM.describeNode" => json!({
                        "node": { "nodeId": 42, "nodeName": "SECTION", "localName": "section" }
                    }),
                    "DOM.getOuterHTML" => json!({
                        "outerHTML": "<section id=\"hero\" class=\"hero\"><h1>Corvus</h1></section>"
                    }),
                    "CSS.getComputedStyleForNode" => json!({
                        "computedStyle": [
                            { "name": "display", "value": "flex" },
                            { "name": "background-color", "value": "rgb(15, 23, 42)" },
                            { "name": "padding", "value": "32px" }
                        ]
                    }),
                    "DOM.getBoxModel" => json!({
                        "model": {
                            "content": [10.0, 20.0, 810.0, 20.0, 810.0, 320.0, 10.0, 320.0]
                        }
                    }),
                    other => panic!("comando CDP inesperado en test: {other}"),
                };

                ws.send(Message::text(
                    json!({ "id": id, "result": result }).to_string(),
                ))
                .await
                .unwrap();
            }
        });

        let (resp, _) = send_ipc(
            &mut reader,
            &mut write_half,
            &IpcRequest::DesignTargets {
                cdp_http_url: format!("http://{http_addr}"),
            },
        )
        .await;
        let ws_url = match resp {
            IpcResponse::Ok {
                payload: IpcPayload::DesignTargets(targets),
            } => {
                assert_eq!(targets.len(), 1);
                assert_eq!(targets[0].id, "page-1");
                targets[0]
                    .websocket_debugger_url
                    .clone()
                    .expect("debe incluir websocket_debugger_url")
            }
            other => panic!("esperaba DesignTargets, obtenido: {other:?}"),
        };

        // Validar rechazo si se envía --instruction sin session_id.
        let (missing_sid_resp, _) = send_ipc(
            &mut reader,
            &mut write_half,
            &IpcRequest::DesignInspect {
                cdp_ws_url: ws_url.clone(),
                selector: "#hero".to_string(),
                session_id: None,
                instruction: Some("Mejora contraste".to_string()),
            },
        )
        .await;
        assert!(matches!(
            missing_sid_resp,
            IpcResponse::Err { code, .. } if code == "config_error"
        ));

        let (resp, _) = send_ipc(
            &mut reader,
            &mut write_half,
            &IpcRequest::CreateSession {
                repo_path: repo.path().to_path_buf(),
                branch_name: None,
                model: "mock-coder:7b".to_string(),
                profile: CapabilityProfile::LocalCompact,
                network_policy: NetworkPolicy::DenyAll,
            },
        )
        .await;
        let session = match resp {
            IpcResponse::Ok {
                payload: IpcPayload::SessionCreated(s),
            } => s,
            other => panic!("esperaba SessionCreated, obtenido: {other:?}"),
        };

        let (resp, _) = send_ipc(
            &mut reader,
            &mut write_half,
            &IpcRequest::DesignInspect {
                cdp_ws_url: ws_url,
                selector: "#hero".to_string(),
                session_id: Some(session.session_id),
                instruction: Some("Añade contraste y padding".to_string()),
            },
        )
        .await;
        match resp {
            IpcResponse::Ok {
                payload:
                    IpcPayload::DesignInspected {
                        snapshot,
                        prompt_response,
                    },
            } => {
                assert_eq!(snapshot.selector, "#hero");
                assert_eq!(snapshot.page_url, "http://127.0.0.1:3000/");
                assert_eq!(snapshot.tag_name, "section");
                assert_eq!(
                    snapshot.bounding_box,
                    Some(DomBoxModel {
                        x: 10,
                        y: 20,
                        width: 800,
                        height: 300,
                    })
                );
                assert_eq!(
                    prompt_response.as_deref(),
                    Some("Propuesta visual aplicada a #hero.")
                );
            }
            other => panic!("esperaba DesignInspected, obtenido: {other:?}"),
        }

        let recorded = mock_llm.recorded_requests();
        assert_eq!(recorded.len(), 1);
        let user_prompt = recorded[0]
            .messages
            .iter()
            .rfind(|m| m.role == ChatRole::User)
            .unwrap();
        assert!(user_prompt.content.contains("#hero"));
        assert!(user_prompt.content.contains("Añade contraste y padding"));

        let (resp, _) = send_ipc(
            &mut reader,
            &mut write_half,
            &IpcRequest::GetEvents {
                session_id: session.session_id,
                limit: None,
            },
        )
        .await;
        match resp {
            IpcResponse::Ok {
                payload: IpcPayload::Events(events),
            } => {
                assert!(events.iter().any(|e| matches!(
                    &e.event,
                    AgentEvent::DesignContextCaptured { selector, page_url }
                        if selector == "#hero" && page_url == "http://127.0.0.1:3000/"
                )));
            }
            other => panic!("esperaba Events con DesignContextCaptured, obtenido: {other:?}"),
        }

        http_server.await.unwrap();
        ws_server.await.unwrap();

        let _ = send_ipc(&mut reader, &mut write_half, &IpcRequest::Shutdown).await;
        server_task.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn ipc_connector_github_secretless_list_fetch_comment() {
        let tmp = TempDir::new().unwrap();
        let mock_llm = Arc::new(MockLlmProvider::new(vec![]));
        let (_state, server_task, mut reader, mut write_half) =
            spawn_test_ipc_server(tmp.path(), mock_llm).await;

        let real_secret = "ghp_real_daemon_secret_token_98765";
        let (vault_resp, raw_vault_set) = send_ipc(
            &mut reader,
            &mut write_half,
            &IpcRequest::VaultSet {
                name: "GITHUB_TOKEN".to_string(),
                value: real_secret.to_string(),
                allowed_hosts: vec!["127.0.0.1".to_string()],
            },
        )
        .await;
        assert!(!raw_vault_set.contains(real_secret));
        let placeholder = match vault_resp {
            IpcResponse::Ok {
                payload: IpcPayload::VaultUpdated { metadata },
            } => metadata.placeholder,
            other => panic!("esperaba VaultUpdated, obtenido: {other:?}"),
        };

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let captured = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
        let captured_clone = Arc::clone(&captured);

        let github_server = tokio::spawn(async move {
            for _ in 0..4 {
                let (mut stream, _) = listener.accept().await.unwrap();
                let (head, body) = read_http_request_for_test(&mut stream).await;
                let first_line = head.lines().next().unwrap_or_default().to_string();
                captured_clone.lock().unwrap().push((head, body.clone()));

                if first_line.starts_with("GET /repos/acme/corvus/issues?") {
                    let resp_body = json!([
                        {
                            "id": 2001,
                            "number": 42,
                            "title": "Fallo en conector secretless",
                            "body": "Revisar cabecera Authorization",
                            "state": "open",
                            "html_url": "https://github.com/acme/corvus/issues/42",
                            "labels": [{ "name": "security" }],
                            "user": { "login": "alice" }
                        },
                        {
                            "id": 2002,
                            "number": 43,
                            "title": "PR ignorado",
                            "body": null,
                            "state": "open",
                            "html_url": "https://github.com/acme/corvus/pull/43",
                            "pull_request": { "url": "https://api.github.com/repos/acme/corvus/pulls/43" },
                            "labels": [],
                            "user": { "login": "bob" }
                        }
                    ])
                    .to_string();
                    write_http_response_for_test(&mut stream, "200 OK", &resp_body).await;
                } else if first_line.starts_with("GET /repos/acme/corvus/issues/42 ") {
                    let resp_body = json!({
                        "id": 2001,
                        "number": 42,
                        "title": "Fallo en conector secretless",
                        "body": "Detalle de incidencia #42",
                        "state": "open",
                        "html_url": "https://github.com/acme/corvus/issues/42",
                        "labels": [{ "name": "security" }],
                        "user": { "login": "alice" }
                    })
                    .to_string();
                    write_http_response_for_test(&mut stream, "200 OK", &resp_body).await;
                } else if first_line.starts_with("POST /repos/acme/corvus/issues/42/comments ") {
                    let req_json: Value = serde_json::from_str(&body).unwrap();
                    assert_eq!(req_json["body"], "Fix verificado desde corvusd");
                    let resp_body = json!({
                        "id": 7701,
                        "html_url": "https://github.com/acme/corvus/issues/42#issuecomment-7701"
                    })
                    .to_string();
                    write_http_response_for_test(&mut stream, "201 Created", &resp_body).await;
                } else if first_line.starts_with("GET /repos/acme/corvus/issues/404 ") {
                    write_http_response_for_test(
                        &mut stream,
                        "401 Unauthorized",
                        r#"{"message":"Bad credentials"}"#,
                    )
                    .await;
                } else {
                    write_http_response_for_test(&mut stream, "404 Not Found", "{}").await;
                }
            }
        });

        let base_url = format!("http://{addr}");

        let (list_resp, raw_list) = send_ipc(
            &mut reader,
            &mut write_half,
            &IpcRequest::ConnectorListIssues {
                provider: ExternalProvider::GitHub,
                target: "acme/corvus".to_string(),
                secret_name: "GITHUB_TOKEN".to_string(),
                api_base_url: Some(base_url.clone()),
                limit: Some(10),
            },
        )
        .await;
        assert!(!raw_list.contains(real_secret));
        match list_resp {
            IpcResponse::Ok {
                payload: IpcPayload::ExternalIssues(issues),
            } => {
                assert_eq!(issues.len(), 1);
                assert_eq!(issues[0].number_or_key, "42");
                assert_eq!(issues[0].title, "Fallo en conector secretless");
            }
            other => panic!("esperaba ExternalIssues, obtenido: {other:?}"),
        }

        let (fetch_resp, raw_fetch) = send_ipc(
            &mut reader,
            &mut write_half,
            &IpcRequest::ConnectorFetchIssue {
                provider: ExternalProvider::GitHub,
                target: "acme/corvus".to_string(),
                issue_id: "42".to_string(),
                secret_name: "GITHUB_TOKEN".to_string(),
                api_base_url: Some(base_url.clone()),
            },
        )
        .await;
        assert!(!raw_fetch.contains(real_secret));
        match fetch_resp {
            IpcResponse::Ok {
                payload: IpcPayload::ExternalIssue(issue),
            } => {
                assert_eq!(issue.number_or_key, "42");
                assert_eq!(issue.body, "Detalle de incidencia #42");
            }
            other => panic!("esperaba ExternalIssue, obtenido: {other:?}"),
        }

        let (comment_resp, raw_comment) = send_ipc(
            &mut reader,
            &mut write_half,
            &IpcRequest::ConnectorComment {
                provider: ExternalProvider::GitHub,
                target: "acme/corvus".to_string(),
                issue_id: "42".to_string(),
                body: "Fix verificado desde corvusd".to_string(),
                secret_name: "GITHUB_TOKEN".to_string(),
                api_base_url: Some(base_url.clone()),
            },
        )
        .await;
        assert!(!raw_comment.contains(real_secret));
        match comment_resp {
            IpcResponse::Ok {
                payload: IpcPayload::ExternalCommented(res),
            } => {
                assert_eq!(res.provider, ExternalProvider::GitHub);
                assert_eq!(res.issue_ref, "acme/corvus#42");
                assert_eq!(res.comment_id, "7701");
            }
            other => panic!("esperaba ExternalCommented, obtenido: {other:?}"),
        }

        // Error HTTP remoto (401) y error pre-flight por host no autorizado tampoco filtran secreto.
        let (http_err_resp, raw_http_err) = send_ipc(
            &mut reader,
            &mut write_half,
            &IpcRequest::ConnectorFetchIssue {
                provider: ExternalProvider::GitHub,
                target: "acme/corvus".to_string(),
                issue_id: "404".to_string(),
                secret_name: "GITHUB_TOKEN".to_string(),
                api_base_url: Some(base_url),
            },
        )
        .await;
        assert!(matches!(
            http_err_resp,
            IpcResponse::Err { code, .. } if code == "policy_denied"
        ));
        assert!(!raw_http_err.contains(real_secret));
        assert!(!raw_http_err.contains(&placeholder));

        let (host_err_resp, raw_host_err) = send_ipc(
            &mut reader,
            &mut write_half,
            &IpcRequest::ConnectorListIssues {
                provider: ExternalProvider::GitHub,
                target: "acme/corvus".to_string(),
                secret_name: "GITHUB_TOKEN".to_string(),
                api_base_url: Some("http://localhost:1".to_string()),
                limit: Some(5),
            },
        )
        .await;
        assert!(matches!(
            host_err_resp,
            IpcResponse::Err { code, .. } if code == "policy_denied"
        ));
        assert!(!raw_host_err.contains(real_secret));
        assert!(!raw_host_err.contains(&placeholder));

        github_server.await.unwrap();

        {
            let captured_reqs = captured.lock().unwrap();
            assert_eq!(captured_reqs.len(), 4);
            let expected_auth_value = format!("Bearer {real_secret}");
            for (head, _) in captured_reqs.iter() {
                assert!(
                    head.lines().any(|line| {
                        line.split_once(':').is_some_and(|(name, val)| {
                            name.trim().eq_ignore_ascii_case("authorization")
                                && val.trim() == expected_auth_value
                        })
                    }),
                    "el EgressProxy debe inyectar Authorization Bearer real: {head}"
                );
                assert!(
                    !head.contains(&placeholder),
                    "el placeholder nunca debe llegar al servidor externo: {head}"
                );
            }
        }

        let _ = send_ipc(&mut reader, &mut write_half, &IpcRequest::Shutdown).await;
        server_task.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn ipc_remote_pairing_alerts_and_e2ee_inbox_decision() {
        let tmp = TempDir::new().unwrap();
        let repo = init_git_repo();
        let mock_llm = Arc::new(MockLlmProvider::new(vec![]));
        let (_state, server_task, mut reader, mut write_half) =
            spawn_test_ipc_server(tmp.path(), mock_llm).await;

        // 1. MemoryAdd + MemoryCorrect generan propuesta en Inbox y alerta remota automática.
        let (resp, _) = send_ipc(
            &mut reader,
            &mut write_half,
            &IpcRequest::MemoryAdd {
                repo_path: Some(repo.path().to_path_buf()),
                global: false,
                view: GraphView::Semantic,
                layer: MemoryLayer::Semantic,
                title: "Cliente HTTP antiguo".to_string(),
                short_summary: "Usar cliente bloqueante".to_string(),
                body: "Patrón inicial a corregir.".to_string(),
                tags: vec!["http".to_string()],
            },
        )
        .await;
        let added_node = match resp {
            IpcResponse::Ok {
                payload: IpcPayload::MemoryAdded { node },
            } => node,
            other => panic!("esperaba MemoryAdded, obtenido: {other:?}"),
        };

        let (resp, _) = send_ipc(
            &mut reader,
            &mut write_half,
            &IpcRequest::MemoryCorrect {
                repo_path: repo.path().to_path_buf(),
                target_node_id: added_node.id,
                new_title: "Cliente HTTP async".to_string(),
                new_summary: "Usar cliente asíncrono rustls en Tokio".to_string(),
                new_body: "Evita bloquear el executor asíncrono.".to_string(),
                reason: "Mejor rendimiento y no bloqueo".to_string(),
            },
        )
        .await;
        assert!(matches!(
            resp,
            IpcResponse::Ok {
                payload: IpcPayload::MemoryCorrected { .. }
            }
        ));

        // 2. Verificar alerta automática en RemoteListAlerts.
        let (resp, _) = send_ipc(&mut reader, &mut write_half, &IpcRequest::RemoteListAlerts).await;
        let expected_proposal_id = match resp {
            IpcResponse::Ok {
                payload: IpcPayload::RemoteAlerts(alerts),
            } => {
                assert_eq!(alerts.len(), 1);
                assert_eq!(alerts[0].severity, RemoteAlertSeverity::Info);
                assert!(
                    alerts[0]
                        .title
                        .contains("Corrección de memoria: Cliente HTTP async")
                );
                alerts[0]
                    .proposal_id
                    .clone()
                    .expect("la alerta debe incluir proposal_id")
            }
            other => panic!("esperaba RemoteAlerts, obtenido: {other:?}"),
        };

        // 3. Completar emparejamiento remoto.
        let (resp, _) = send_ipc(
            &mut reader,
            &mut write_half,
            &IpcRequest::RemoteStartPairing {
                ttl_secs: Some(300),
            },
        )
        .await;
        let ticket = match resp {
            IpcResponse::Ok {
                payload: IpcPayload::RemotePairingStarted(ticket),
            } => *ticket,
            other => panic!("esperaba RemotePairingStarted, obtenido: {other:?}"),
        };

        let mobile = IdentityKeypair::generate();
        let (resp, _) = send_ipc(
            &mut reader,
            &mut write_half,
            &IpcRequest::RemoteCompletePairing {
                pairing_code: ticket.pairing_code,
                device_name: "Pixel 9".to_string(),
                device_pubkey_b64: mobile.public_key_b64(),
            },
        )
        .await;
        let device = match resp {
            IpcResponse::Ok {
                payload: IpcPayload::RemoteDevicePaired(dev),
            } => *dev,
            other => panic!("esperaba RemoteDevicePaired, obtenido: {other:?}"),
        };
        assert_eq!(device.name, "Pixel 9");
        assert!(!device.revoked);

        // 4. Enviar sobres cifrados E2EE: ListPendingInbox y DecideInbox(approve = true).
        let env_list = encrypt_envelope(
            &mobile,
            &ticket.server_pubkey_b64,
            &device.device_id,
            1,
            &serde_json::to_vec(&RemoteCommand::ListPendingInbox).unwrap(),
        )
        .unwrap();
        let (resp, _) = send_ipc(
            &mut reader,
            &mut write_half,
            &IpcRequest::RemoteProcessEnvelope {
                envelope: Box::new(env_list),
            },
        )
        .await;
        let reply_env_1 = match resp {
            IpcResponse::Ok {
                payload: IpcPayload::RemoteEnvelopeReply(env),
            } => *env,
            other => panic!("esperaba RemoteEnvelopeReply(ListPendingInbox), obtenido: {other:?}"),
        };
        let plain_1 = decrypt_envelope(&mobile, &ticket.server_pubkey_b64, &reply_env_1).unwrap();
        let reply_1: RemoteReply = serde_json::from_slice(&plain_1).unwrap();
        match reply_1 {
            RemoteReply::PendingInbox(items) => {
                assert!(items.iter().any(|i| i.id == expected_proposal_id));
            }
            other => panic!("esperaba RemoteReply::PendingInbox, obtenido: {other:?}"),
        }

        let env_decide = encrypt_envelope(
            &mobile,
            &ticket.server_pubkey_b64,
            &device.device_id,
            2,
            &serde_json::to_vec(&RemoteCommand::DecideInbox {
                proposal_id: expected_proposal_id.clone(),
                approve: true,
                note: Some("Aprobado por móvil E2EE".to_string()),
            })
            .unwrap(),
        )
        .unwrap();
        let (resp, _) = send_ipc(
            &mut reader,
            &mut write_half,
            &IpcRequest::RemoteProcessEnvelope {
                envelope: Box::new(env_decide),
            },
        )
        .await;
        let reply_env_2 = match resp {
            IpcResponse::Ok {
                payload: IpcPayload::RemoteEnvelopeReply(env),
            } => *env,
            other => panic!("esperaba RemoteEnvelopeReply(DecideInbox), obtenido: {other:?}"),
        };
        let plain_2 = decrypt_envelope(&mobile, &ticket.server_pubkey_b64, &reply_env_2).unwrap();
        let reply_2: RemoteReply = serde_json::from_slice(&plain_2).unwrap();
        assert_eq!(
            reply_2,
            RemoteReply::InboxDecided {
                proposal_id: expected_proposal_id.clone(),
                approved: true,
                status: "approved".to_string(),
            }
        );

        // 5. Confirmar que la propuesta quedó aprobada en el Inbox local.
        let (resp, _) = send_ipc(
            &mut reader,
            &mut write_half,
            &IpcRequest::InboxList {
                status: Some(InboxProposalStatus::Approved),
            },
        )
        .await;
        match resp {
            IpcResponse::Ok {
                payload: IpcPayload::InboxProposals(approved),
            } => {
                assert!(approved.iter().any(|p| p.id == expected_proposal_id));
            }
            other => panic!("esperaba InboxProposals aprobadas, obtenido: {other:?}"),
        }

        // 6. Revocar dispositivo y comprobar rechazo de sobres posteriores.
        let (resp, _) = send_ipc(
            &mut reader,
            &mut write_half,
            &IpcRequest::RemoteRevokeDevice {
                device_id: device.device_id.clone(),
            },
        )
        .await;
        assert_eq!(
            resp,
            IpcResponse::ok(IpcPayload::RemoteDeviceRevoked {
                device_id: device.device_id.clone(),
            })
        );

        let env_after_revoke = encrypt_envelope(
            &mobile,
            &ticket.server_pubkey_b64,
            &device.device_id,
            3,
            &serde_json::to_vec(&RemoteCommand::Ping).unwrap(),
        )
        .unwrap();
        let (revoked_resp, _) = send_ipc(
            &mut reader,
            &mut write_half,
            &IpcRequest::RemoteProcessEnvelope {
                envelope: Box::new(env_after_revoke),
            },
        )
        .await;
        assert!(matches!(
            revoked_resp,
            IpcResponse::Err { code, .. } if code == "policy_denied"
        ));

        let _ = send_ipc(&mut reader, &mut write_half, &IpcRequest::Shutdown).await;
        server_task.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn ipc_remote_gateway_http_e2ee_roundtrip() {
        let tmp = TempDir::new().unwrap();
        let mock_llm = Arc::new(MockLlmProvider::new(vec![]));
        let (state, server_task, mut reader, mut write_half) =
            spawn_test_ipc_server(tmp.path(), mock_llm).await;

        let gw = RemoteGateway::start(
            "127.0.0.1:0",
            Arc::clone(state.remote()),
            Arc::new(DaemonRemoteHandler(Arc::clone(&state))),
        )
        .await
        .expect("debe iniciar RemoteGateway HTTP");
        let gw_addr = gw.addr();
        state
            .set_remote_gateway_bind(Some(gw_addr.to_string()))
            .await;

        let (status_resp, _) =
            send_ipc(&mut reader, &mut write_half, &IpcRequest::RemoteStatus).await;
        match status_resp {
            IpcResponse::Ok {
                payload: IpcPayload::RemoteStatus(status),
            } => {
                assert_eq!(
                    status.gateway_bind.as_deref(),
                    Some(gw_addr.to_string().as_str())
                );
            }
            other => panic!("esperaba RemoteStatus, obtenido: {other:?}"),
        }

        let (resp, _) = send_ipc(
            &mut reader,
            &mut write_half,
            &IpcRequest::RemoteStartPairing {
                ttl_secs: Some(300),
            },
        )
        .await;
        let ticket = match resp {
            IpcResponse::Ok {
                payload: IpcPayload::RemotePairingStarted(t),
            } => *t,
            other => panic!("esperaba RemotePairingStarted, obtenido: {other:?}"),
        };

        let mobile = IdentityKeypair::generate();
        let (resp, _) = send_ipc(
            &mut reader,
            &mut write_half,
            &IpcRequest::RemoteCompletePairing {
                pairing_code: ticket.pairing_code,
                device_name: "Mobile HTTP".to_string(),
                device_pubkey_b64: mobile.public_key_b64(),
            },
        )
        .await;
        let device = match resp {
            IpcResponse::Ok {
                payload: IpcPayload::RemoteDevicePaired(dev),
            } => *dev,
            other => panic!("esperaba RemoteDevicePaired, obtenido: {other:?}"),
        };

        let ping_env = encrypt_envelope(
            &mobile,
            &ticket.server_pubkey_b64,
            &device.device_id,
            1,
            &serde_json::to_vec(&RemoteCommand::Ping).unwrap(),
        )
        .unwrap();
        let body = serde_json::to_vec(&ping_env).unwrap();
        let (status_code, resp_body) =
            post_http_json_for_test(gw_addr, "/v1/e2ee/command", &body).await;
        assert_eq!(status_code, 200, "respuesta inesperada: {resp_body}");

        let reply_env: EncryptedEnvelope = serde_json::from_str(&resp_body).unwrap();
        let plain = decrypt_envelope(&mobile, &ticket.server_pubkey_b64, &reply_env).unwrap();
        let reply: RemoteReply = serde_json::from_slice(&plain).unwrap();
        assert_eq!(
            reply,
            RemoteReply::Pong {
                server_version: env!("CARGO_PKG_VERSION").to_string(),
            }
        );

        gw.shutdown().await;
        let _ = send_ipc(&mut reader, &mut write_half, &IpcRequest::Shutdown).await;
        server_task.await.unwrap().unwrap();
    }

    #[test]
    fn ensure_private_parent_dir_enforces_0700_and_rejects_symlinks() {
        let tmp = TempDir::new().unwrap();
        let existing = tmp.path().join("sockdir");
        fs::create_dir_all(&existing).unwrap();
        fs::set_permissions(&existing, Permissions::from_mode(0o755)).unwrap();

        ensure_private_parent_dir(&existing).expect("debe endurecer directorio del mismo UID");
        let mode = fs::metadata(&existing).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);

        let link = tmp.path().join("socklink");
        std::os::unix::fs::symlink(&existing, &link).unwrap();
        assert!(ensure_private_parent_dir(&link).is_err());
    }
}
