//! Cliente IPC asíncrono sobre Unix Domain Socket para comunicarse con `corvusd`.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow};
use corvus_core::{
    AgentEventEnvelope, CapabilityProfile, CheckpointId, CheckpointInfo, DiffSummary, GraphStats,
    GraphView, HealthStatus, InboxProposal, InboxProposalStatus, IpcPayload, IpcRequest,
    IpcResponse, MemoryLayer, MemoryNodeSummary, NetworkPolicy, SecretMetadata, SessionId,
    SessionSummary, SystemOneMetrics, VaultSyncReport, default_socket_path,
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

/// Datos de entrada para crear un nodo en el Context Graph mediante IPC.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryAddInput {
    pub repo_path: Option<PathBuf>,
    pub global: bool,
    pub view: GraphView,
    pub layer: MemoryLayer,
    pub title: String,
    pub short_summary: String,
    pub body: String,
    pub tags: Vec<String>,
}

/// Resultado de una consulta al Context Graph junto con las vistas enrutadas.
#[derive(Debug, Clone, PartialEq)]
pub struct MemoryQueryOutcome {
    pub nodes: Vec<MemoryNodeSummary>,
    pub routed_views: Vec<GraphView>,
}

/// Resultado de aprobar o rechazar una propuesta del Inbox junto con las métricas de System-One.
#[derive(Debug, Clone, PartialEq)]
pub struct InboxDecisionOutcome {
    pub proposal: InboxProposal,
    pub promoted_node: Option<MemoryNodeSummary>,
    pub system1_metrics: SystemOneMetrics,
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

    /// Inserta un nuevo nodo en el Context Graph (memoria de proyecto o global).
    pub async fn memory_add(&self, input: MemoryAddInput) -> Result<MemoryNodeSummary> {
        let req = IpcRequest::MemoryAdd {
            repo_path: input.repo_path,
            global: input.global,
            view: input.view,
            layer: input.layer,
            title: input.title,
            short_summary: input.short_summary,
            body: input.body,
            tags: input.tags,
        };
        match self.send(&req).await? {
            IpcPayload::MemoryAdded { node } => Ok(node),
            other => Err(unexpected_payload("MemoryAdd", other)),
        }
    }

    /// Corrige un nodo existente creando su reemplazo causal e invalidando el anterior.
    pub async fn memory_correct(
        &self,
        repo_path: PathBuf,
        target_node_id: String,
        new_title: String,
        new_summary: String,
        new_body: String,
        reason: String,
    ) -> Result<(MemoryNodeSummary, String)> {
        let req = IpcRequest::MemoryCorrect {
            repo_path,
            target_node_id,
            new_title,
            new_summary,
            new_body,
            reason,
        };
        match self.send(&req).await? {
            IpcPayload::MemoryCorrected {
                new_node,
                superseded_id,
            } => Ok((new_node, superseded_id)),
            other => Err(unexpected_payload("MemoryCorrect", other)),
        }
    }

    /// Consulta el Context Graph mediante enrutamiento por vistas y PPR.
    pub async fn memory_query(
        &self,
        repo_path: PathBuf,
        query: String,
        views: Vec<GraphView>,
        max_nodes: Option<usize>,
        include_global: bool,
    ) -> Result<MemoryQueryOutcome> {
        let req = IpcRequest::MemoryQuery {
            repo_path,
            query,
            views,
            max_nodes,
            include_global,
        };
        match self.send(&req).await? {
            IpcPayload::MemoryQueryResult {
                nodes,
                routed_views,
            } => Ok(MemoryQueryOutcome {
                nodes,
                routed_views,
            }),
            other => Err(unexpected_payload("MemoryQuery", other)),
        }
    }

    /// Obtiene estadísticas agregadas del Context Graph y la bóveda Obsidian.
    pub async fn memory_stats(&self, repo_path: Option<PathBuf>) -> Result<GraphStats> {
        match self.send(&IpcRequest::MemoryStats { repo_path }).await? {
            IpcPayload::MemoryStats(stats) => Ok(stats),
            other => Err(unexpected_payload("MemoryStats", other)),
        }
    }

    /// Sincroniza bidireccionalmente el grafo SQLite con la bóveda Markdown Obsidian.
    pub async fn memory_sync_vault(&self) -> Result<VaultSyncReport> {
        match self.send(&IpcRequest::MemorySyncVault).await? {
            IpcPayload::VaultSynced(report) => Ok(report),
            other => Err(unexpected_payload("MemorySyncVault", other)),
        }
    }

    /// Lista las propuestas del Inbox filtradas opcionalmente por estado.
    pub async fn inbox_list(
        &self,
        status: Option<InboxProposalStatus>,
    ) -> Result<Vec<InboxProposal>> {
        match self.send(&IpcRequest::InboxList { status }).await? {
            IpcPayload::InboxProposals(proposals) => Ok(proposals),
            other => Err(unexpected_payload("InboxList", other)),
        }
    }

    /// Aprueba o rechaza una propuesta del Inbox y devuelve las métricas System-One actualizadas.
    pub async fn inbox_decide(
        &self,
        proposal_id: String,
        approve: bool,
        note: Option<String>,
    ) -> Result<InboxDecisionOutcome> {
        let req = IpcRequest::InboxDecide {
            proposal_id,
            approve,
            note,
        };
        match self.send(&req).await? {
            IpcPayload::InboxDecided {
                proposal,
                promoted_node,
                system1_metrics,
            } => Ok(InboxDecisionOutcome {
                proposal: *proposal,
                promoted_node: promoted_node.map(|node| *node),
                system1_metrics,
            }),
            other => Err(unexpected_payload("InboxDecide", other)),
        }
    }

    /// Consulta el estado y métricas calibradas actuales de System-One.
    pub async fn system1_status(&self) -> Result<SystemOneMetrics> {
        match self.send(&IpcRequest::SystemOneStatus).await? {
            IpcPayload::SystemOneMetrics(metrics) => Ok(metrics),
            other => Err(unexpected_payload("SystemOneStatus", other)),
        }
    }

    /// Reentrena el clasificador System-One local con los ejemplos etiquetados acumulados.
    pub async fn system1_train(&self) -> Result<SystemOneMetrics> {
        match self.send(&IpcRequest::SystemOneTrain).await? {
            IpcPayload::SystemOneMetrics(metrics) => Ok(metrics),
            other => Err(unexpected_payload("SystemOneTrain", other)),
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
    use corvus_core::{
        FileChangeStatus, FileDiffStat, InboxProposalKind, MemoryScope, ProjectId, SessionStatus,
    };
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

    #[tokio::test]
    async fn hito2_memory_inbox_and_system1_roundtrip_works() {
        let tmp = TempDir::new().unwrap();
        let sock = tmp.path().join("hito2.sock");
        let repo_path = PathBuf::from("/tmp/repo-hito2");
        let project_id = ProjectId::from_repo_path(&repo_path);
        let vault_path = tmp.path().join("vault");
        let vault_clone = vault_path.clone();

        let _server = spawn_mock_server(sock.clone(), move |req| {
            let vault_dir = vault_clone.clone();
            async move {
                let now = Utc::now();
                let sample_node = MemoryNodeSummary {
                    id: "node-123".to_string(),
                    scope: MemoryScope::Project(project_id),
                    view: GraphView::Semantic,
                    title: "Convención async".to_string(),
                    short_summary: "Usar tokio::sync en daemons".to_string(),
                    body: Some("Detalle completo".to_string()),
                    score: 0.91,
                    valid_from: now,
                    valid_to: None,
                };
                let sample_metrics = SystemOneMetrics {
                    total_decisions: 10,
                    labeled_examples: 8,
                    accuracy: 0.875,
                    brier_score: 0.12,
                    model_version: 3,
                    last_trained_at: Some(now),
                };

                match req {
                    IpcRequest::MemoryAdd { title, .. } => {
                        let mut node = sample_node;
                        node.title = title;
                        IpcResponse::ok(IpcPayload::MemoryAdded { node })
                    }
                    IpcRequest::MemoryCorrect {
                        target_node_id,
                        new_title,
                        ..
                    } => {
                        let mut node = sample_node;
                        node.id = "node-124".to_string();
                        node.title = new_title;
                        IpcResponse::ok(IpcPayload::MemoryCorrected {
                            new_node: node,
                            superseded_id: target_node_id,
                        })
                    }
                    IpcRequest::MemoryQuery { views, .. } => {
                        let routed_views = if views.is_empty() {
                            vec![GraphView::Semantic, GraphView::Causal]
                        } else {
                            views
                        };
                        IpcResponse::ok(IpcPayload::MemoryQueryResult {
                            nodes: vec![sample_node],
                            routed_views,
                        })
                    }
                    IpcRequest::MemoryStats { .. } => {
                        IpcResponse::ok(IpcPayload::MemoryStats(GraphStats {
                            total_nodes: 14,
                            active_nodes: 12,
                            superseded_nodes: 2,
                            total_edges: 9,
                            project_nodes: 10,
                            global_nodes: 4,
                            pending_inbox: 1,
                            vault_path: vault_dir,
                        }))
                    }
                    IpcRequest::MemorySyncVault => {
                        IpcResponse::ok(IpcPayload::VaultSynced(VaultSyncReport {
                            exported_files: 6,
                            imported_updates: 2,
                            vault_path: vault_dir,
                        }))
                    }
                    IpcRequest::InboxList { .. } => {
                        IpcResponse::ok(IpcPayload::InboxProposals(vec![InboxProposal {
                            id: "prop-001".to_string(),
                            kind: InboxProposalKind::PromoteToGlobal,
                            project_id: Some(project_id),
                            source_node_id: Some("node-123".to_string()),
                            title: "Preferir Result tipado".to_string(),
                            sanitized_summary: "Usar CorvusError en núcleo".to_string(),
                            sanitized_body: "Cuerpo sanitizado".to_string(),
                            rationale: "Repetido en 3 sesiones".to_string(),
                            recommended_action: "approve".to_string(),
                            confidence: 0.78,
                            status: InboxProposalStatus::Pending,
                            created_at: now,
                            decided_at: None,
                        }]))
                    }
                    IpcRequest::InboxDecide {
                        proposal_id,
                        approve,
                        ..
                    } => {
                        let proposal = InboxProposal {
                            id: proposal_id,
                            kind: InboxProposalKind::PromoteToGlobal,
                            project_id: Some(project_id),
                            source_node_id: Some("node-123".to_string()),
                            title: "Preferir Result tipado".to_string(),
                            sanitized_summary: "Usar CorvusError en núcleo".to_string(),
                            sanitized_body: "Cuerpo sanitizado".to_string(),
                            rationale: "Repetido en 3 sesiones".to_string(),
                            recommended_action: "approve".to_string(),
                            confidence: 0.78,
                            status: if approve {
                                InboxProposalStatus::Approved
                            } else {
                                InboxProposalStatus::Rejected
                            },
                            created_at: now,
                            decided_at: Some(now),
                        };
                        let promoted_node = approve.then(|| {
                            Box::new(MemoryNodeSummary {
                                id: "global-001".to_string(),
                                scope: MemoryScope::Global,
                                view: GraphView::Semantic,
                                title: "Preferir Result tipado".to_string(),
                                short_summary: "Usar CorvusError en núcleo".to_string(),
                                body: None,
                                score: 1.0,
                                valid_from: now,
                                valid_to: None,
                            })
                        });
                        let mut metrics = sample_metrics;
                        metrics.labeled_examples += 1;
                        IpcResponse::ok(IpcPayload::InboxDecided {
                            proposal: Box::new(proposal),
                            promoted_node,
                            system1_metrics: metrics,
                        })
                    }
                    IpcRequest::SystemOneStatus => {
                        IpcResponse::ok(IpcPayload::SystemOneMetrics(sample_metrics))
                    }
                    IpcRequest::SystemOneTrain => {
                        let mut metrics = sample_metrics;
                        metrics.model_version += 1;
                        IpcResponse::ok(IpcPayload::SystemOneMetrics(metrics))
                    }
                    other => IpcResponse::err("UNHANDLED", format!("{other:?}")),
                }
            }
        })
        .await;

        let client = IpcClient::new(sock);

        let added = client
            .memory_add(MemoryAddInput {
                repo_path: Some(repo_path.clone()),
                global: false,
                view: GraphView::Semantic,
                layer: MemoryLayer::Semantic,
                title: "Regla nueva".to_string(),
                short_summary: "Resumen corto".to_string(),
                body: "Cuerpo".to_string(),
                tags: vec!["rust".to_string()],
            })
            .await
            .expect("memory_add");
        assert_eq!(added.title, "Regla nueva");

        let (corrected, superseded_id) = client
            .memory_correct(
                repo_path.clone(),
                "node-123".to_string(),
                "Regla v2".to_string(),
                "Resumen v2".to_string(),
                "Cuerpo v2".to_string(),
                "Obsoleta".to_string(),
            )
            .await
            .expect("memory_correct");
        assert_eq!(corrected.id, "node-124");
        assert_eq!(superseded_id, "node-123");

        let query_res = client
            .memory_query(
                repo_path.clone(),
                "async".to_string(),
                vec![],
                Some(5),
                true,
            )
            .await
            .expect("memory_query");
        assert_eq!(query_res.nodes.len(), 1);
        assert_eq!(
            query_res.routed_views,
            vec![GraphView::Semantic, GraphView::Causal]
        );

        let stats = client
            .memory_stats(Some(repo_path))
            .await
            .expect("memory_stats");
        assert_eq!(stats.total_nodes, 14);
        assert_eq!(stats.pending_inbox, 1);
        assert_eq!(stats.vault_path, vault_path);

        let sync = client.memory_sync_vault().await.expect("memory_sync_vault");
        assert_eq!(sync.exported_files, 6);
        assert_eq!(sync.imported_updates, 2);

        let proposals = client
            .inbox_list(Some(InboxProposalStatus::Pending))
            .await
            .expect("inbox_list");
        assert_eq!(proposals.len(), 1);
        assert_eq!(proposals[0].id, "prop-001");

        let decision = client
            .inbox_decide("prop-001".to_string(), true, Some("ok".to_string()))
            .await
            .expect("inbox_decide");
        assert_eq!(decision.proposal.status, InboxProposalStatus::Approved);
        assert_eq!(
            decision.promoted_node.as_ref().map(|n| n.id.as_str()),
            Some("global-001")
        );
        assert_eq!(decision.system1_metrics.labeled_examples, 9);

        let status = client.system1_status().await.expect("system1_status");
        assert_eq!(status.labeled_examples, 8);
        assert_eq!(status.model_version, 3);

        let trained = client.system1_train().await.expect("system1_train");
        assert_eq!(trained.model_version, 4);
    }
}
