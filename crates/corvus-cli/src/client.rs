//! Cliente IPC asíncrono sobre Unix Domain Socket para comunicarse con `corvusd`.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow};
use corvus_core::{
    AgentEventEnvelope, CapabilityProfile, CheckpointId, CheckpointInfo, DiffSummary, HealthStatus,
    IpcPayload, IpcRequest, IpcResponse, NetworkPolicy, SecretMetadata, SessionId, SessionSummary,
    default_socket_path,
};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tracing::debug;

/// Resultado detallado devuelto tras completar un turno de prompt en una sesión.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptOutcome {
    pub session_id: SessionId,
    pub response: String,
    pub iterations: usize,
    pub total_tokens: usize,
    pub tripped_breaker: Option<String>,
    pub diff: DiffSummary,
}

/// Cliente JSON-lines sobre Unix Domain Socket para el daemon `corvusd`.
#[derive(Debug, Clone)]
pub struct IpcClient {
    socket_path: PathBuf,
}

impl IpcClient {
    /// Crea un nuevo cliente apuntando a una ruta de socket concreta.
    #[must_use]
    pub fn new(socket_path: impl Into<PathBuf>) -> Self {
        Self {
            socket_path: socket_path.into(),
        }
    }

    /// Crea un cliente apuntando al socket local por defecto de `corvusd`.
    #[allow(dead_code)]
    #[must_use]
    pub fn default_local() -> Self {
        Self::new(default_socket_path())
    }

    /// Devuelve la ruta del Unix Domain Socket configurado.
    #[must_use]
    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    /// Envía una petición `IpcRequest` a `corvusd` y espera la respuesta `IpcPayload`.
    pub async fn send(&self, req: &IpcRequest) -> Result<IpcPayload> {
        debug!(socket = %self.socket_path.display(), "Conectando con corvusd por IPC");
        let stream = match UnixStream::connect(&self.socket_path).await {
            Ok(stream) => stream,
            Err(err)
                if matches!(
                    err.kind(),
                    ErrorKind::ConnectionRefused | ErrorKind::NotFound
                ) =>
            {
                return Err(anyhow!(
                    "No se pudo conectar con `corvusd` en {} ({err}). Ejecuta `corvus daemon start` o inicia `corvusd` primero.",
                    self.socket_path.display()
                ));
            }
            Err(err) => {
                return Err(anyhow!(
                    "Error conectando al socket IPC {}: {err}",
                    self.socket_path.display()
                ));
            }
        };

        let (reader, mut writer) = stream.into_split();
        let mut encoded = serde_json::to_string(req)
            .context("Error serializando petición IPC hacia `corvusd`")?;
        encoded.push('\n');

        writer
            .write_all(encoded.as_bytes())
            .await
            .context("Error escribiendo petición IPC hacia `corvusd`")?;
        writer
            .flush()
            .await
            .context("Error haciendo flush del stream IPC hacia `corvusd`")?;

        let mut buf_reader = BufReader::new(reader);
        let mut response_line = String::new();
        let bytes_read = buf_reader
            .read_line(&mut response_line)
            .await
            .context("Error leyendo respuesta IPC desde `corvusd`")?;

        if bytes_read == 0 {
            return Err(anyhow!(
                "`corvusd` cerró la conexión IPC sin enviar respuesta ({})",
                self.socket_path.display()
            ));
        }

        let response: IpcResponse = serde_json::from_str(response_line.trim_end())
            .context("Error deserializando respuesta JSON-lines de `corvusd`")?;

        match response {
            IpcResponse::Ok { payload } => Ok(payload),
            IpcResponse::Err { code, message } => Err(anyhow!("[{code}] {message}")),
        }
    }

    /// Comprueba conectividad básica (`Ping` -> `Pong`).
    pub async fn ping(&self) -> Result<()> {
        match self.send(&IpcRequest::Ping).await? {
            IpcPayload::Pong => Ok(()),
            other => Err(unexpected_payload("Ping", other)),
        }
    }

    /// Obtiene el estado de salud actual del daemon `corvusd`.
    pub async fn health(&self) -> Result<HealthStatus> {
        match self.send(&IpcRequest::Health).await? {
            IpcPayload::Health(status) => Ok(status),
            other => Err(unexpected_payload("Health", other)),
        }
    }

    /// Lista todas las sesiones conocidas por `corvusd`.
    pub async fn list_sessions(&self) -> Result<Vec<SessionSummary>> {
        match self.send(&IpcRequest::ListSessions).await? {
            IpcPayload::Sessions(sessions) => Ok(sessions),
            other => Err(unexpected_payload("ListSessions", other)),
        }
    }

    /// Crea una nueva sesión aislada con worktree Git y política de red.
    pub async fn create_session(
        &self,
        repo_path: PathBuf,
        branch_name: Option<String>,
        model: String,
        profile: CapabilityProfile,
        network_policy: NetworkPolicy,
    ) -> Result<SessionSummary> {
        let req = IpcRequest::CreateSession {
            repo_path,
            branch_name,
            model,
            profile,
            network_policy,
        };
        match self.send(&req).await? {
            IpcPayload::SessionCreated(summary) => Ok(summary),
            other => Err(unexpected_payload("CreateSession", other)),
        }
    }

    /// Envía un prompt a una sesión activa y devuelve la respuesta y el diff actualizado.
    pub async fn send_prompt(
        &self,
        session_id: SessionId,
        prompt: String,
    ) -> Result<PromptOutcome> {
        let req = IpcRequest::SendPrompt { session_id, prompt };
        match self.send(&req).await? {
            IpcPayload::PromptCompleted {
                session_id,
                response,
                iterations,
                total_tokens,
                tripped_breaker,
                diff,
            } => Ok(PromptOutcome {
                session_id,
                response,
                iterations,
                total_tokens,
                tripped_breaker,
                diff,
            }),
            other => Err(unexpected_payload("SendPrompt", other)),
        }
    }

    /// Obtiene el resumen de diff actual del worktree de la sesión.
    pub async fn get_diff(&self, session_id: SessionId) -> Result<DiffSummary> {
        match self.send(&IpcRequest::GetDiff { session_id }).await? {
            IpcPayload::Diff(diff) => Ok(diff),
            other => Err(unexpected_payload("GetDiff", other)),
        }
    }

    /// Lista los checkpoints sombra disponibles en la sesión.
    pub async fn list_checkpoints(&self, session_id: SessionId) -> Result<Vec<CheckpointInfo>> {
        match self
            .send(&IpcRequest::ListCheckpoints { session_id })
            .await?
        {
            IpcPayload::Checkpoints(checkpoints) => Ok(checkpoints),
            other => Err(unexpected_payload("ListCheckpoints", other)),
        }
    }

    /// Revierte el worktree de una sesión al checkpoint sombra indicado.
    pub async fn rollback(
        &self,
        session_id: SessionId,
        checkpoint_id: CheckpointId,
    ) -> Result<(SessionId, CheckpointId)> {
        let req = IpcRequest::Rollback {
            session_id,
            checkpoint_id,
        };
        match self.send(&req).await? {
            IpcPayload::RolledBack {
                session_id,
                checkpoint_id,
            } => Ok((session_id, checkpoint_id)),
            other => Err(unexpected_payload("Rollback", other)),
        }
    }

    /// Obtiene el historial de eventos de una sesión.
    pub async fn get_events(
        &self,
        session_id: SessionId,
        limit: Option<usize>,
    ) -> Result<Vec<AgentEventEnvelope>> {
        let req = IpcRequest::GetEvents { session_id, limit };
        match self.send(&req).await? {
            IpcPayload::Events(events) => Ok(events),
            other => Err(unexpected_payload("GetEvents", other)),
        }
    }

    /// Cierra una sesión y opcionalmente elimina su worktree asociado.
    pub async fn close_session(
        &self,
        session_id: SessionId,
        remove_worktree: bool,
    ) -> Result<SessionId> {
        let req = IpcRequest::CloseSession {
            session_id,
            remove_worktree,
        };
        match self.send(&req).await? {
            IpcPayload::SessionClosed { session_id } => Ok(session_id),
            other => Err(unexpected_payload("CloseSession", other)),
        }
    }

    /// Registra o actualiza un secreto en la bóveda secretless de `corvusd`.
    pub async fn vault_set(
        &self,
        name: String,
        value: String,
        allowed_hosts: Vec<String>,
    ) -> Result<SecretMetadata> {
        let req = IpcRequest::VaultSet {
            name,
            value,
            allowed_hosts,
        };
        match self.send(&req).await? {
            IpcPayload::VaultUpdated { metadata } => Ok(metadata),
            other => Err(unexpected_payload("VaultSet", other)),
        }
    }

    /// Lista los metadatos de secretos almacenados (sin valores sensibles).
    pub async fn vault_list(&self) -> Result<Vec<SecretMetadata>> {
        match self.send(&IpcRequest::VaultList).await? {
            IpcPayload::VaultEntries(entries) => Ok(entries),
            other => Err(unexpected_payload("VaultList", other)),
        }
    }

    /// Solicita el apagado ordenado del daemon `corvusd`.
    pub async fn shutdown(&self) -> Result<()> {
        match self.send(&IpcRequest::Shutdown).await? {
            IpcPayload::ShuttingDown => Ok(()),
            other => Err(unexpected_payload("Shutdown", other)),
        }
    }
}

fn unexpected_payload(op: &str, payload: IpcPayload) -> anyhow::Error {
    anyhow!("Respuesta IPC inesperada para `{op}`: {payload:?}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use corvus_core::{FileChangeStatus, FileDiffStat, SessionStatus};
    use tempfile::TempDir;
    use tokio::net::UnixListener;

    async fn spawn_mock_server<F, Fut>(
        socket_path: PathBuf,
        handler: F,
    ) -> tokio::task::JoinHandle<()>
    where
        F: Fn(IpcRequest) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = IpcResponse> + Send,
    {
        let listener = UnixListener::bind(&socket_path).expect("bind unix socket de prueba");
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let (reader, mut writer) = stream.into_split();
                let mut lines = BufReader::new(reader);
                let mut raw = String::new();
                if lines.read_line(&mut raw).await.unwrap_or(0) == 0 {
                    continue;
                }
                let req: IpcRequest = serde_json::from_str(raw.trim()).expect("request válido");
                let resp = handler(req).await;
                let mut out = serde_json::to_string(&resp).expect("response válido");
                out.push('\n');
                let _ = writer.write_all(out.as_bytes()).await;
                let _ = writer.flush().await;
            }
        })
    }

    #[tokio::test]
    async fn send_returns_helpful_error_when_socket_missing() {
        let tmp = TempDir::new().unwrap();
        let sock = tmp.path().join("missing.sock");
        let client = IpcClient::new(sock);

        let err = client.ping().await.unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("corvus daemon start"));
        assert!(msg.contains("corvusd"));
    }

    #[tokio::test]
    async fn send_roundtrips_ok_and_error_responses() {
        let tmp = TempDir::new().unwrap();
        let sock = tmp.path().join("test.sock");
        let session_id = SessionId::new();

        let _server = spawn_mock_server(sock.clone(), move |req| async move {
            match req {
                IpcRequest::Ping => IpcResponse::ok(IpcPayload::Pong),
                IpcRequest::ListSessions => {
                    IpcResponse::ok(IpcPayload::Sessions(vec![SessionSummary {
                        session_id,
                        repo_path: PathBuf::from("/tmp/repo"),
                        worktree_path: PathBuf::from("/tmp/wt"),
                        branch_name: "corvus/test".to_string(),
                        model: "gemma4:e4b-it-qat".to_string(),
                        profile: CapabilityProfile::LocalCompact,
                        network_policy: NetworkPolicy::DenyAll,
                        status: SessionStatus::Active,
                        created_at: Utc::now(),
                    }]))
                }
                IpcRequest::SendPrompt { session_id, prompt } => {
                    IpcResponse::ok(IpcPayload::PromptCompleted {
                        session_id,
                        response: format!("eco: {prompt}"),
                        iterations: 2,
                        total_tokens: 340,
                        tripped_breaker: None,
                        diff: DiffSummary {
                            files: vec![FileDiffStat {
                                path: "src/lib.rs".to_string(),
                                status: FileChangeStatus::Modified,
                                additions: 3,
                                deletions: 1,
                            }],
                            total_additions: 3,
                            total_deletions: 1,
                            unified_patch: "@@ -1,1 +1,3 @@\n+hola\n".to_string(),
                        },
                    })
                }
                IpcRequest::Shutdown => {
                    IpcResponse::err("NOT_ALLOWED", "Apagado rechazado en test")
                }
                other => IpcResponse::err("UNHANDLED", format!("{other:?}")),
            }
        })
        .await;

        let client = IpcClient::new(sock);
        client.ping().await.expect("ping debe funcionar");

        let sessions = client.list_sessions().await.expect("list_sessions");
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].session_id, session_id);

        let outcome = client
            .send_prompt(session_id, "analiza".to_string())
            .await
            .expect("send_prompt");
        assert_eq!(outcome.response, "eco: analiza");
        assert_eq!(outcome.iterations, 2);
        assert_eq!(outcome.total_tokens, 340);
        assert_eq!(outcome.diff.total_additions, 3);

        let err = client.shutdown().await.unwrap_err();
        assert_eq!(err.to_string(), "[NOT_ALLOWED] Apagado rechazado en test");
    }
}
