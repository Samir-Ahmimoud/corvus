//! Cliente IPC asíncrono sobre Unix Domain Socket para comunicarse con `corvusd`.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow};
use corvus_core::{
    AgentEventEnvelope, ByoaPreset, ByoaPresetInfo, ByoaRunResult, CapabilityProfile,
    CdpTargetInfo, CheckpointId, CheckpointInfo, DagRunReport, DesignNodeSnapshot, DiffAnnotation,
    DiffSummary, EncryptedEnvelope, ExternalCommentResult, ExternalIssue, ExternalProvider,
    FanOutReport, FanOutSpec, GraphStats, GraphView, HealthStatus, InboxProposal,
    InboxProposalStatus, IpcPayload, IpcRequest, IpcResponse, MemoryLayer, MemoryNodeSummary,
    NetworkPolicy, PairedDeviceInfo, RemoteAlert, RemotePairingTicket, RemoteStatus,
    SecretMetadata, SessionId, SessionSummary, SkillExecOutput, SkillRecord, SkillStatus,
    SystemOneMetrics, VaultSyncReport, default_socket_path,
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

/// Resultado de instalar, descargar o generar desde el grafo una skill en cuarentena.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillInstallOutcome {
    pub skill: SkillRecord,
    pub proposal_id: Option<String>,
}

/// Resultado de aprobar o rechazar una skill junto con las métricas de System-One actualizadas.
#[derive(Debug, Clone, PartialEq)]
pub struct SkillDecideOutcome {
    pub skill: SkillRecord,
    pub system1_metrics: Option<SystemOneMetrics>,
}

/// Resultado de enviar anotaciones de diff al agente para su revisión automática.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffReviewOutcome {
    pub session_id: SessionId,
    pub annotations_resolved: usize,
    pub response: String,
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

    async fn send_skill_install(&self, op: &str, req: &IpcRequest) -> Result<SkillInstallOutcome> {
        match self.send(req).await? {
            IpcPayload::SkillInstalled { skill, proposal_id } => Ok(SkillInstallOutcome {
                skill: *skill,
                proposal_id,
            }),
            other => Err(unexpected_payload(op, other)),
        }
    }

    /// Lista las skills registradas filtradas opcionalmente por estado.
    pub async fn skill_list(&self, status: Option<SkillStatus>) -> Result<Vec<SkillRecord>> {
        match self.send(&IpcRequest::SkillList { status }).await? {
            IpcPayload::Skills(skills) => Ok(skills),
            other => Err(unexpected_payload("SkillList", other)),
        }
    }

    /// Instala una skill local en cuarentena tras escanear su manifiesto e instrucciones.
    pub async fn skill_install_local(&self, source_dir: PathBuf) -> Result<SkillInstallOutcome> {
        let req = IpcRequest::SkillInstallLocal { source_dir };
        self.send_skill_install("SkillInstallLocal", &req).await
    }

    /// Descarga una skill remota verificando SHA-256 y lista blanca de hosts.
    pub async fn skill_download(
        &self,
        url: String,
        expected_sha256: String,
        allow_hosts: Vec<String>,
    ) -> Result<SkillInstallOutcome> {
        let req = IpcRequest::SkillDownload {
            url,
            expected_sha256,
            allow_hosts,
        };
        self.send_skill_install("SkillDownload", &req).await
    }

    /// Ejecuta una auditoría estática bajo demanda sobre una skill instalada.
    pub async fn skill_audit(&self, name: String) -> Result<SkillRecord> {
        match self.send(&IpcRequest::SkillAudit { name }).await? {
            IpcPayload::SkillAudited { skill } => Ok(*skill),
            other => Err(unexpected_payload("SkillAudit", other)),
        }
    }

    /// Aprueba o rechaza una skill en el registro Zero-Trust.
    pub async fn skill_decide(
        &self,
        name: String,
        approve: bool,
        note: Option<String>,
    ) -> Result<SkillDecideOutcome> {
        let req = IpcRequest::SkillDecide {
            name,
            approve,
            note,
        };
        match self.send(&req).await? {
            IpcPayload::SkillDecided {
                skill,
                system1_metrics,
            } => Ok(SkillDecideOutcome {
                skill: *skill,
                system1_metrics,
            }),
            other => Err(unexpected_payload("SkillDecide", other)),
        }
    }

    /// Ejecuta una skill activa de forma aislada (`wasmtime`, `bwrap` o `prompt_only`).
    pub async fn skill_run(
        &self,
        name: String,
        input: String,
        session_id: Option<SessionId>,
    ) -> Result<SkillExecOutput> {
        let req = IpcRequest::SkillRun {
            name,
            input,
            session_id,
        };
        match self.send(&req).await? {
            IpcPayload::SkillExecuted(output) => Ok(*output),
            other => Err(unexpected_payload("SkillRun", other)),
        }
    }

    /// Genera un borrador de skill en cuarentena a partir del Context Graph del proyecto.
    pub async fn skill_draft(
        &self,
        repo_path: PathBuf,
        skill_name: String,
        query: String,
    ) -> Result<SkillInstallOutcome> {
        let req = IpcRequest::SkillDraftFromGraph {
            repo_path,
            skill_name,
            query,
        };
        self.send_skill_install("SkillDraftFromGraph", &req).await
    }

    /// Lista los adaptadores BYOA soportados y su disponibilidad en el host.
    pub async fn byoa_presets(&self) -> Result<Vec<ByoaPresetInfo>> {
        match self.send(&IpcRequest::ByoaPresets).await? {
            IpcPayload::ByoaPresets(presets) => Ok(presets),
            other => Err(unexpected_payload("ByoaPresets", other)),
        }
    }

    /// Ejecuta un agente BYOA sobre PTY + `bwrap` dentro del worktree de la sesión.
    pub async fn byoa_run(
        &self,
        session_id: SessionId,
        preset: ByoaPreset,
        prompt: String,
        timeout_secs: Option<u64>,
    ) -> Result<ByoaRunResult> {
        let req = IpcRequest::ByoaRun {
            session_id,
            preset,
            prompt,
            timeout_secs,
        };
        match self.send(&req).await? {
            IpcPayload::ByoaCompleted(result) => Ok(*result),
            other => Err(unexpected_payload("ByoaRun", other)),
        }
    }

    /// Lanza una carrera paralela Fan-Out ("Best-of-N") sobre múltiples worktrees.
    pub async fn fanout_run(&self, spec: FanOutSpec) -> Result<FanOutReport> {
        let req = IpcRequest::FanOutRun {
            spec: Box::new(spec),
        };
        match self.send(&req).await? {
            IpcPayload::FanOutCompleted(report) => Ok(*report),
            other => Err(unexpected_payload("FanOutRun", other)),
        }
    }

    /// Ejecuta un pipeline DAG declarativo en TOML sobre una sesión existente.
    pub async fn dag_run(
        &self,
        session_id: SessionId,
        pipeline_toml: String,
    ) -> Result<DagRunReport> {
        let req = IpcRequest::DagRun {
            session_id,
            pipeline_toml,
        };
        match self.send(&req).await? {
            IpcPayload::DagCompleted(report) => Ok(*report),
            other => Err(unexpected_payload("DagRun", other)),
        }
    }

    /// Añade una anotación humana en línea sobre una línea del diff de una sesión.
    pub async fn diff_annotate(
        &self,
        session_id: SessionId,
        file_path: String,
        line: u32,
        comment: String,
    ) -> Result<DiffAnnotation> {
        let req = IpcRequest::DiffAnnotate {
            session_id,
            file_path,
            line,
            comment,
        };
        match self.send(&req).await? {
            IpcPayload::DiffAnnotationAdded(annotation) => Ok(*annotation),
            other => Err(unexpected_payload("DiffAnnotate", other)),
        }
    }

    /// Lista las anotaciones del diff de una sesión (todas o solo pendientes).
    pub async fn diff_annotations(
        &self,
        session_id: SessionId,
        unresolved_only: bool,
    ) -> Result<Vec<DiffAnnotation>> {
        let req = IpcRequest::DiffAnnotationsList {
            session_id,
            unresolved_only,
        };
        match self.send(&req).await? {
            IpcPayload::DiffAnnotations(annotations) => Ok(annotations),
            other => Err(unexpected_payload("DiffAnnotationsList", other)),
        }
    }

    /// Envía las anotaciones pendientes del diff al agente para corregir el worktree.
    pub async fn diff_review_send(&self, session_id: SessionId) -> Result<DiffReviewOutcome> {
        match self
            .send(&IpcRequest::DiffReviewSend { session_id })
            .await?
        {
            IpcPayload::DiffReviewCompleted {
                session_id,
                annotations_resolved,
                response,
                diff,
            } => Ok(DiffReviewOutcome {
                session_id,
                annotations_resolved,
                response,
                diff: *diff,
            }),
            other => Err(unexpected_payload("DiffReviewSend", other)),
        }
    }

    /// Reenvía una línea JSON-RPC 2.0 MCP hacia `corvusd` devolviendo la respuesta opcional.
    pub async fn mcp_request(&self, raw_json: String) -> Result<Option<String>> {
        match self.send(&IpcRequest::McpRequest { raw_json }).await? {
            IpcPayload::McpResponse { raw_json } => Ok(raw_json),
            other => Err(unexpected_payload("McpRequest", other)),
        }
    }

    /// Descubre pestañas y objetivos Chrome DevTools Protocol (CDP) en una URL HTTP.
    pub async fn design_targets(&self, cdp_http_url: String) -> Result<Vec<CdpTargetInfo>> {
        match self
            .send(&IpcRequest::DesignTargets { cdp_http_url })
            .await?
        {
            IpcPayload::DesignTargets(targets) => Ok(targets),
            other => Err(unexpected_payload("DesignTargets", other)),
        }
    }

    /// Captura un nodo DOM y sus estilos computados vía CDP, enviándolo opcionalmente a una sesión.
    pub async fn design_inspect(
        &self,
        cdp_ws_url: String,
        selector: String,
        session_id: Option<SessionId>,
        instruction: Option<String>,
    ) -> Result<(DesignNodeSnapshot, Option<String>)> {
        let req = IpcRequest::DesignInspect {
            cdp_ws_url,
            selector,
            session_id,
            instruction,
        };
        match self.send(&req).await? {
            IpcPayload::DesignInspected {
                snapshot,
                prompt_response,
            } => Ok((*snapshot, prompt_response)),
            other => Err(unexpected_payload("DesignInspect", other)),
        }
    }

    /// Lista incidencias de un proveedor externo (`github` o `linear`) usando secretos de la bóveda.
    pub async fn connector_list_issues(
        &self,
        provider: ExternalProvider,
        target: String,
        secret_name: String,
        api_base_url: Option<String>,
        limit: Option<usize>,
    ) -> Result<Vec<ExternalIssue>> {
        let req = IpcRequest::ConnectorListIssues {
            provider,
            target,
            secret_name,
            api_base_url,
            limit,
        };
        match self.send(&req).await? {
            IpcPayload::ExternalIssues(issues) => Ok(issues),
            other => Err(unexpected_payload("ConnectorListIssues", other)),
        }
    }

    /// Obtiene el detalle normalizado de una incidencia externa sin exponer credenciales.
    pub async fn connector_fetch_issue(
        &self,
        provider: ExternalProvider,
        target: String,
        issue_id: String,
        secret_name: String,
        api_base_url: Option<String>,
    ) -> Result<ExternalIssue> {
        let req = IpcRequest::ConnectorFetchIssue {
            provider,
            target,
            issue_id,
            secret_name,
            api_base_url,
        };
        match self.send(&req).await? {
            IpcPayload::ExternalIssue(issue) => Ok(*issue),
            other => Err(unexpected_payload("ConnectorFetchIssue", other)),
        }
    }

    /// Publica un comentario en una incidencia externa mediante el proxy egress secretless.
    pub async fn connector_comment(
        &self,
        provider: ExternalProvider,
        target: String,
        issue_id: String,
        body: String,
        secret_name: String,
        api_base_url: Option<String>,
    ) -> Result<ExternalCommentResult> {
        let req = IpcRequest::ConnectorComment {
            provider,
            target,
            issue_id,
            body,
            secret_name,
            api_base_url,
        };
        match self.send(&req).await? {
            IpcPayload::ExternalCommented(result) => Ok(*result),
            other => Err(unexpected_payload("ConnectorComment", other)),
        }
    }

    /// Consulta el estado del subsistema remoto E2EE y su gateway TCP opcional.
    pub async fn remote_status(&self) -> Result<RemoteStatus> {
        match self.send(&IpcRequest::RemoteStatus).await? {
            IpcPayload::RemoteStatus(status) => Ok(*status),
            other => Err(unexpected_payload("RemoteStatus", other)),
        }
    }

    /// Genera un ticket temporal de emparejamiento E2EE para vincular un dispositivo móvil.
    pub async fn remote_start_pairing(&self, ttl_secs: Option<u64>) -> Result<RemotePairingTicket> {
        match self
            .send(&IpcRequest::RemoteStartPairing { ttl_secs })
            .await?
        {
            IpcPayload::RemotePairingStarted(ticket) => Ok(*ticket),
            other => Err(unexpected_payload("RemoteStartPairing", other)),
        }
    }

    /// Completa el emparejamiento de un dispositivo móvil verificando el código y clave pública.
    pub async fn remote_complete_pairing(
        &self,
        pairing_code: String,
        device_name: String,
        device_pubkey_b64: String,
    ) -> Result<PairedDeviceInfo> {
        let req = IpcRequest::RemoteCompletePairing {
            pairing_code,
            device_name,
            device_pubkey_b64,
        };
        match self.send(&req).await? {
            IpcPayload::RemoteDevicePaired(device) => Ok(*device),
            other => Err(unexpected_payload("RemoteCompletePairing", other)),
        }
    }

    /// Lista los dispositivos remotos emparejados en `corvusd`.
    pub async fn remote_list_devices(&self) -> Result<Vec<PairedDeviceInfo>> {
        match self.send(&IpcRequest::RemoteListDevices).await? {
            IpcPayload::RemoteDevices(devices) => Ok(devices),
            other => Err(unexpected_payload("RemoteListDevices", other)),
        }
    }

    /// Revoca el acceso de un dispositivo remoto emparejado.
    pub async fn remote_revoke_device(&self, device_id: String) -> Result<String> {
        match self
            .send(&IpcRequest::RemoteRevokeDevice { device_id })
            .await?
        {
            IpcPayload::RemoteDeviceRevoked { device_id } => Ok(device_id),
            other => Err(unexpected_payload("RemoteRevokeDevice", other)),
        }
    }

    /// Lista las alertas sanitizadas emitidas hacia dispositivos remotos emparejados.
    pub async fn remote_list_alerts(&self) -> Result<Vec<RemoteAlert>> {
        match self.send(&IpcRequest::RemoteListAlerts).await? {
            IpcPayload::RemoteAlerts(alerts) => Ok(alerts),
            other => Err(unexpected_payload("RemoteListAlerts", other)),
        }
    }

    /// Envía un sobre cifrado E2EE a `corvusd` para su descifrado, ejecución y respuesta cifrada.
    #[allow(dead_code)]
    pub async fn remote_process_envelope(
        &self,
        envelope: EncryptedEnvelope,
    ) -> Result<EncryptedEnvelope> {
        let req = IpcRequest::RemoteProcessEnvelope {
            envelope: Box::new(envelope),
        };
        match self.send(&req).await? {
            IpcPayload::RemoteEnvelopeReply(reply) => Ok(*reply),
            other => Err(unexpected_payload("RemoteProcessEnvelope", other)),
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

    #[tokio::test]
    async fn hito3_skills_byoa_fanout_dag_diff_and_mcp_roundtrip_works() {
        use corvus_core::{
            DagStepKind, DagStepResult, DagStepStatus, FanOutCandidateResult, FanOutCandidateSpec,
            SkillExecutionMode, SkillManifest, SkillPermissions, SkillScanFinding, SkillScanReport,
            SkillScanSeverity, SkillScanVerdict,
        };

        let tmp = TempDir::new().unwrap();
        let sock = tmp.path().join("hito3.sock");
        let session_id = SessionId::new();
        let repo_path = PathBuf::from("/tmp/repo-hito3");

        let _server = spawn_mock_server(sock.clone(), move |req| async move {
            let now = Utc::now();
            let make_skill = |name: &str, status: SkillStatus| SkillRecord {
                manifest: SkillManifest {
                    name: name.to_string(),
                    version: "0.1.0".to_string(),
                    description: "Audita crates Rust".to_string(),
                    author: Some("corvus".to_string()),
                    execution_mode: SkillExecutionMode::Wasm,
                    entrypoint: Some("plugin.wasm".to_string()),
                    sha256: Some("abc123".to_string()),
                    source_url: None,
                    permissions: SkillPermissions::default(),
                    tags: vec!["rust".to_string()],
                },
                instructions_md: "# Instrucciones".to_string(),
                sha256: "abc123".to_string(),
                status,
                scan_report: SkillScanReport {
                    verdict: SkillScanVerdict::Safe,
                    risk_score: 12,
                    findings: vec![SkillScanFinding {
                        code: "OK_01".to_string(),
                        severity: SkillScanSeverity::Info,
                        message: "Sin inyecciones".to_string(),
                    }],
                },
                install_dir: PathBuf::from(format!("/tmp/skills/{name}")),
                installed_at: now,
                updated_at: now,
            };

            match req {
                IpcRequest::SkillList { status } => {
                    let st = status.unwrap_or(SkillStatus::Active);
                    IpcResponse::ok(IpcPayload::Skills(vec![make_skill("rust-audit", st)]))
                }
                IpcRequest::SkillInstallLocal { .. } => {
                    IpcResponse::ok(IpcPayload::SkillInstalled {
                        skill: Box::new(make_skill("local-skill", SkillStatus::Quarantined)),
                        proposal_id: Some("prop-skill-1".to_string()),
                    })
                }
                IpcRequest::SkillDownload {
                    expected_sha256, ..
                } => {
                    let mut sk = make_skill("remote-skill", SkillStatus::Quarantined);
                    sk.sha256 = expected_sha256;
                    IpcResponse::ok(IpcPayload::SkillInstalled {
                        skill: Box::new(sk),
                        proposal_id: Some("prop-skill-2".to_string()),
                    })
                }
                IpcRequest::SkillAudit { name } => IpcResponse::ok(IpcPayload::SkillAudited {
                    skill: Box::new(make_skill(&name, SkillStatus::Quarantined)),
                }),
                IpcRequest::SkillDecide { name, approve, .. } => {
                    let st = if approve {
                        SkillStatus::Active
                    } else {
                        SkillStatus::Rejected
                    };
                    IpcResponse::ok(IpcPayload::SkillDecided {
                        skill: Box::new(make_skill(&name, st)),
                        system1_metrics: Some(SystemOneMetrics {
                            total_decisions: 5,
                            labeled_examples: 5,
                            accuracy: 0.8,
                            brier_score: 0.14,
                            model_version: 2,
                            last_trained_at: Some(now),
                        }),
                    })
                }
                IpcRequest::SkillRun { name, input, .. } => {
                    IpcResponse::ok(IpcPayload::SkillExecuted(Box::new(SkillExecOutput {
                        skill_name: name,
                        mode: SkillExecutionMode::Wasm,
                        output: format!("exec:{input}"),
                        exit_code: 0,
                        fuel_consumed: Some(4200),
                        duration_ms: 15,
                    })))
                }
                IpcRequest::SkillDraftFromGraph { skill_name, .. } => {
                    IpcResponse::ok(IpcPayload::SkillInstalled {
                        skill: Box::new(make_skill(&skill_name, SkillStatus::Quarantined)),
                        proposal_id: None,
                    })
                }
                IpcRequest::ByoaPresets => {
                    IpcResponse::ok(IpcPayload::ByoaPresets(vec![ByoaPresetInfo {
                        id: "claude".to_string(),
                        display_name: "Claude Code".to_string(),
                        binary: "claude".to_string(),
                        available_on_host: true,
                        description: "CLI oficial".to_string(),
                    }]))
                }
                IpcRequest::ByoaRun {
                    session_id,
                    preset,
                    prompt,
                    ..
                } => IpcResponse::ok(IpcPayload::ByoaCompleted(Box::new(ByoaRunResult {
                    preset: preset.to_string(),
                    session_id,
                    exit_code: 0,
                    output: format!("byoa:{prompt}"),
                    timed_out: false,
                    duration_ms: 120,
                    diff: DiffSummary::default(),
                }))),
                IpcRequest::FanOutRun { spec } => {
                    IpcResponse::ok(IpcPayload::FanOutCompleted(Box::new(FanOutReport {
                        run_id: "fanout-01".to_string(),
                        prompt: spec.prompt,
                        winner_label: Some(spec.candidates[0].label.clone()),
                        candidates: vec![FanOutCandidateResult {
                            label: spec.candidates[0].label.clone(),
                            session_id,
                            branch_name: "corvus/fanout-01".to_string(),
                            worktree_path: PathBuf::from("/tmp/wt-fanout"),
                            backend: spec.candidates[0].model.clone(),
                            success: true,
                            final_response: "parche listo".to_string(),
                            total_tokens: 210,
                            duration_ms: 450,
                            verify_exit_code: Some(0),
                            verify_output: Some("ok".to_string()),
                            diff: DiffSummary::default(),
                            score: 100,
                            error: None,
                        }],
                        total_duration_ms: 460,
                    })))
                }
                IpcRequest::DagRun { session_id, .. } => {
                    IpcResponse::ok(IpcPayload::DagCompleted(Box::new(DagRunReport {
                        run_id: "dag-01".to_string(),
                        pipeline_name: "verify-flow".to_string(),
                        session_id,
                        succeeded: true,
                        execution_order: vec!["build".to_string()],
                        steps: vec![DagStepResult {
                            step_id: "build".to_string(),
                            kind: DagStepKind::SandboxCommand,
                            status: DagStepStatus::Succeeded,
                            checkpoint_id: Some(CheckpointId::new("0002-dag")),
                            output: "build ok".to_string(),
                            exit_code: Some(0),
                            duration_ms: 88,
                            error: None,
                        }],
                        total_duration_ms: 90,
                    })))
                }
                IpcRequest::DiffAnnotate {
                    session_id,
                    file_path,
                    line,
                    comment,
                } => IpcResponse::ok(IpcPayload::DiffAnnotationAdded(Box::new(DiffAnnotation {
                    id: "ann-1".to_string(),
                    session_id,
                    file_path,
                    line,
                    comment,
                    resolved: false,
                    created_at: now,
                }))),
                IpcRequest::DiffAnnotationsList {
                    session_id,
                    unresolved_only,
                } => IpcResponse::ok(IpcPayload::DiffAnnotations(vec![DiffAnnotation {
                    id: "ann-1".to_string(),
                    session_id,
                    file_path: "src/lib.rs".to_string(),
                    line: 12,
                    comment: "Añadir test".to_string(),
                    resolved: !unresolved_only,
                    created_at: now,
                }])),
                IpcRequest::DiffReviewSend { session_id } => {
                    IpcResponse::ok(IpcPayload::DiffReviewCompleted {
                        session_id,
                        annotations_resolved: 1,
                        response: "Corregido según anotación".to_string(),
                        diff: Box::new(DiffSummary {
                            files: vec![],
                            total_additions: 4,
                            total_deletions: 1,
                            unified_patch: String::new(),
                        }),
                    })
                }
                IpcRequest::McpRequest { raw_json } => {
                    if raw_json.contains("notifications/initialized") {
                        IpcResponse::ok(IpcPayload::McpResponse { raw_json: None })
                    } else {
                        IpcResponse::ok(IpcPayload::McpResponse {
                            raw_json: Some(r#"{"jsonrpc":"2.0","id":1,"result":{}}"#.to_string()),
                        })
                    }
                }
                other => IpcResponse::err("UNHANDLED", format!("{other:?}")),
            }
        })
        .await;

        let client = IpcClient::new(sock);

        let skills = client
            .skill_list(Some(SkillStatus::Quarantined))
            .await
            .expect("skill_list");
        assert_eq!(skills.len(), 1);
        assert_eq!(skills[0].status, SkillStatus::Quarantined);

        let installed = client
            .skill_install_local(PathBuf::from("/tmp/my-skill"))
            .await
            .expect("skill_install_local");
        assert_eq!(installed.skill.manifest.name, "local-skill");
        assert_eq!(installed.proposal_id.as_deref(), Some("prop-skill-1"));

        let downloaded = client
            .skill_download(
                "https://example.com/skill.tar.gz".to_string(),
                "deadbeef".to_string(),
                vec!["example.com".to_string()],
            )
            .await
            .expect("skill_download");
        assert_eq!(downloaded.skill.sha256, "deadbeef");

        let audited = client
            .skill_audit("rust-audit".to_string())
            .await
            .expect("skill_audit");
        assert_eq!(audited.scan_report.risk_score, 12);

        let decided = client
            .skill_decide("rust-audit".to_string(), true, Some("ok".to_string()))
            .await
            .expect("skill_decide");
        assert_eq!(decided.skill.status, SkillStatus::Active);
        assert_eq!(decided.system1_metrics.unwrap().labeled_examples, 5);

        let exec_out = client
            .skill_run(
                "rust-audit".to_string(),
                "check".to_string(),
                Some(session_id),
            )
            .await
            .expect("skill_run");
        assert_eq!(exec_out.output, "exec:check");
        assert_eq!(exec_out.fuel_consumed, Some(4200));

        let drafted = client
            .skill_draft(
                repo_path.clone(),
                "auto-clippy".to_string(),
                "clippy lints".to_string(),
            )
            .await
            .expect("skill_draft");
        assert_eq!(drafted.skill.manifest.name, "auto-clippy");
        assert_eq!(drafted.proposal_id, None);

        let presets = client.byoa_presets().await.expect("byoa_presets");
        assert_eq!(presets.len(), 1);
        assert_eq!(presets[0].id, "claude");

        let byoa_res = client
            .byoa_run(
                session_id,
                ByoaPreset::Custom {
                    binary: "my-cli".to_string(),
                    extra_args: vec!["--fast".to_string()],
                },
                "corrige".to_string(),
                Some(30),
            )
            .await
            .expect("byoa_run");
        assert_eq!(byoa_res.preset, "custom:my-cli");
        assert_eq!(byoa_res.output, "byoa:corrige");

        let fanout = client
            .fanout_run(FanOutSpec {
                repo_path,
                prompt: "mejora test".to_string(),
                candidates: vec![FanOutCandidateSpec {
                    label: "fast".to_string(),
                    model: "gemma4:e4b-it-qat".to_string(),
                    profile: CapabilityProfile::LocalCompact,
                    byoa_preset: None,
                }],
                network_policy: NetworkPolicy::DenyAll,
                verify_command: Some(vec!["cargo".to_string(), "test".to_string()]),
                cleanup_worktrees: true,
            })
            .await
            .expect("fanout_run");
        assert_eq!(fanout.winner_label.as_deref(), Some("fast"));

        let dag = client
            .dag_run(session_id, "name = \"verify-flow\"\nsteps = []".to_string())
            .await
            .expect("dag_run");
        assert!(dag.succeeded);
        assert_eq!(dag.pipeline_name, "verify-flow");

        let ann = client
            .diff_annotate(
                session_id,
                "src/lib.rs".to_string(),
                12,
                "Añadir test".to_string(),
            )
            .await
            .expect("diff_annotate");
        assert_eq!(ann.id, "ann-1");
        assert!(!ann.resolved);

        let anns = client
            .diff_annotations(session_id, true)
            .await
            .expect("diff_annotations");
        assert_eq!(anns.len(), 1);
        assert!(!anns[0].resolved);

        let review = client
            .diff_review_send(session_id)
            .await
            .expect("diff_review_send");
        assert_eq!(review.annotations_resolved, 1);
        assert_eq!(review.diff.total_additions, 4);

        let mcp_resp = client
            .mcp_request(r#"{"jsonrpc":"2.0","id":1,"method":"initialize"}"#.to_string())
            .await
            .expect("mcp_request");
        assert!(mcp_resp.unwrap().contains("\"id\":1"));

        let mcp_notif = client
            .mcp_request(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#.to_string())
            .await
            .expect("mcp_notification");
        assert_eq!(mcp_notif, None);
    }

    #[tokio::test]
    async fn hito4_design_connectors_and_remote_roundtrip_works() {
        use corvus_core::{DomBoxModel, RemoteAlertSeverity};

        let tmp = TempDir::new().unwrap();
        let sock = tmp.path().join("hito4.sock");
        let session_id = SessionId::new();

        let _server = spawn_mock_server(sock.clone(), move |req| async move {
            let now = Utc::now();
            let sample_issue = ExternalIssue {
                provider: ExternalProvider::GitHub,
                id: "42".to_string(),
                number_or_key: "#42".to_string(),
                title: "Corregir diseño del botón".to_string(),
                body: "El contraste es insuficiente".to_string(),
                state: "open".to_string(),
                url: "https://github.com/org/repo/issues/42".to_string(),
                labels: vec!["ui".to_string(), "a11y".to_string()],
                author: Some("alice".to_string()),
            };

            match req {
                IpcRequest::DesignTargets { cdp_http_url } => {
                    IpcResponse::ok(IpcPayload::DesignTargets(vec![CdpTargetInfo {
                        id: "tab-1".to_string(),
                        title: "App Local".to_string(),
                        url: cdp_http_url,
                        target_type: "page".to_string(),
                        websocket_debugger_url: Some(
                            "ws://127.0.0.1:9222/devtools/page/tab-1".to_string(),
                        ),
                    }]))
                }
                IpcRequest::DesignInspect {
                    selector,
                    session_id,
                    instruction,
                    ..
                } => IpcResponse::ok(IpcPayload::DesignInspected {
                    snapshot: Box::new(DesignNodeSnapshot {
                        page_url: "http://127.0.0.1:3000".to_string(),
                        page_title: "App Local".to_string(),
                        selector,
                        tag_name: "button".to_string(),
                        outer_html: "<button class=\"primary\">Enviar</button>".to_string(),
                        computed_styles: vec![(
                            "color".to_string(),
                            "rgb(255, 255, 255)".to_string(),
                        )],
                        bounding_box: Some(DomBoxModel {
                            x: 10,
                            y: 20,
                            width: 120,
                            height: 40,
                        }),
                        captured_at: now,
                    }),
                    prompt_response: session_id
                        .map(|sid| format!("sesion={sid}; {}", instruction.unwrap_or_default())),
                }),
                IpcRequest::ConnectorListIssues { limit, .. } => {
                    let mut issues = vec![sample_issue];
                    if let Some(max) = limit {
                        issues.truncate(max);
                    }
                    IpcResponse::ok(IpcPayload::ExternalIssues(issues))
                }
                IpcRequest::ConnectorFetchIssue { issue_id, .. } => {
                    let mut issue = sample_issue;
                    issue.id = issue_id;
                    IpcResponse::ok(IpcPayload::ExternalIssue(Box::new(issue)))
                }
                IpcRequest::ConnectorComment {
                    provider, issue_id, ..
                } => IpcResponse::ok(IpcPayload::ExternalCommented(Box::new(
                    ExternalCommentResult {
                        provider,
                        issue_ref: issue_id,
                        comment_id: "c-900".to_string(),
                        url: Some(
                            "https://github.com/org/repo/issues/42#issuecomment-900".to_string(),
                        ),
                    },
                ))),
                IpcRequest::RemoteStatus => {
                    IpcResponse::ok(IpcPayload::RemoteStatus(Box::new(RemoteStatus {
                        server_pubkey_b64: "c2VydmVyLXB1YmtleQ==".to_string(),
                        fingerprint_sha256: "sha256:abcd1234".to_string(),
                        gateway_bind: Some("127.0.0.1:8787".to_string()),
                        paired_devices: 2,
                        active_devices: 1,
                        pending_alerts: 1,
                    })))
                }
                IpcRequest::RemoteStartPairing { .. } => IpcResponse::ok(
                    IpcPayload::RemotePairingStarted(Box::new(RemotePairingTicket {
                        pairing_code: "PAIR-7788".to_string(),
                        server_pubkey_b64: "c2VydmVyLXB1YmtleQ==".to_string(),
                        fingerprint_sha256: "sha256:abcd1234".to_string(),
                        pairing_uri: "corvus://pair?code=PAIR-7788".to_string(),
                        expires_at: now,
                    })),
                ),
                IpcRequest::RemoteCompletePairing {
                    device_name,
                    device_pubkey_b64,
                    ..
                } => IpcResponse::ok(IpcPayload::RemoteDevicePaired(Box::new(PairedDeviceInfo {
                    device_id: "dev-1".to_string(),
                    name: device_name,
                    public_key_b64: device_pubkey_b64,
                    paired_at: now,
                    last_seq: 0,
                    revoked: false,
                }))),
                IpcRequest::RemoteListDevices => {
                    IpcResponse::ok(IpcPayload::RemoteDevices(vec![PairedDeviceInfo {
                        device_id: "dev-1".to_string(),
                        name: "Pixel".to_string(),
                        public_key_b64: "ZGV2LXB1YmtleQ==".to_string(),
                        paired_at: now,
                        last_seq: 3,
                        revoked: false,
                    }]))
                }
                IpcRequest::RemoteRevokeDevice { device_id } => {
                    IpcResponse::ok(IpcPayload::RemoteDeviceRevoked { device_id })
                }
                IpcRequest::RemoteListAlerts => {
                    IpcResponse::ok(IpcPayload::RemoteAlerts(vec![RemoteAlert {
                        id: "alert-1".to_string(),
                        severity: RemoteAlertSeverity::Warning,
                        title: "Propuesta pendiente".to_string(),
                        summary: "Nueva regla candidata".to_string(),
                        proposal_id: Some("prop-5".to_string()),
                        created_at: now,
                    }]))
                }
                IpcRequest::RemoteProcessEnvelope { envelope } => {
                    let mut reply = *envelope;
                    reply.seq += 1;
                    reply.ciphertext_b64 = "cmVwbHk=".to_string();
                    IpcResponse::ok(IpcPayload::RemoteEnvelopeReply(Box::new(reply)))
                }
                other => IpcResponse::err("UNHANDLED", format!("{other:?}")),
            }
        })
        .await;

        let client = IpcClient::new(sock);

        let targets = client
            .design_targets("http://127.0.0.1:9222".to_string())
            .await
            .expect("design_targets");
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].id, "tab-1");

        let (snapshot, prompt_reply) = client
            .design_inspect(
                "ws://127.0.0.1:9222/devtools/page/tab-1".to_string(),
                "button.primary".to_string(),
                Some(session_id),
                Some("mejora contraste".to_string()),
            )
            .await
            .expect("design_inspect");
        assert_eq!(snapshot.tag_name, "button");
        assert_eq!(snapshot.bounding_box.unwrap().width, 120);
        assert!(prompt_reply.unwrap().contains("mejora contraste"));

        let issues = client
            .connector_list_issues(
                ExternalProvider::GitHub,
                "org/repo".to_string(),
                "GITHUB_TOKEN".to_string(),
                None,
                Some(5),
            )
            .await
            .expect("connector_list_issues");
        assert_eq!(issues.len(), 1);
        assert_eq!(issues[0].number_or_key, "#42");

        let fetched = client
            .connector_fetch_issue(
                ExternalProvider::GitHub,
                "org/repo".to_string(),
                "42".to_string(),
                "GITHUB_TOKEN".to_string(),
                None,
            )
            .await
            .expect("connector_fetch_issue");
        assert_eq!(fetched.id, "42");

        let commented = client
            .connector_comment(
                ExternalProvider::GitHub,
                "org/repo".to_string(),
                "42".to_string(),
                "Arreglado".to_string(),
                "GITHUB_TOKEN".to_string(),
                None,
            )
            .await
            .expect("connector_comment");
        assert_eq!(commented.comment_id, "c-900");

        let remote_st = client.remote_status().await.expect("remote_status");
        assert_eq!(remote_st.gateway_bind.as_deref(), Some("127.0.0.1:8787"));
        assert_eq!(remote_st.active_devices, 1);

        let ticket = client
            .remote_start_pairing(Some(300))
            .await
            .expect("remote_start_pairing");
        assert_eq!(ticket.pairing_code, "PAIR-7788");

        let paired = client
            .remote_complete_pairing(
                "PAIR-7788".to_string(),
                "Pixel".to_string(),
                "ZGV2LXB1YmtleQ==".to_string(),
            )
            .await
            .expect("remote_complete_pairing");
        assert_eq!(paired.device_id, "dev-1");
        assert!(!paired.revoked);

        let devices = client
            .remote_list_devices()
            .await
            .expect("remote_list_devices");
        assert_eq!(devices.len(), 1);
        assert_eq!(devices[0].last_seq, 3);

        let revoked = client
            .remote_revoke_device("dev-1".to_string())
            .await
            .expect("remote_revoke_device");
        assert_eq!(revoked, "dev-1");

        let alerts = client
            .remote_list_alerts()
            .await
            .expect("remote_list_alerts");
        assert_eq!(alerts.len(), 1);
        assert_eq!(alerts[0].id, "alert-1");
        assert_eq!(alerts[0].severity, RemoteAlertSeverity::Warning);

        let reply = client
            .remote_process_envelope(EncryptedEnvelope {
                device_id: "dev-1".to_string(),
                seq: 4,
                nonce_b64: "bm9uY2U=".to_string(),
                ciphertext_b64: "Y2lwaGVy".to_string(),
                sender_pubkey_b64: "ZGV2LXB1YmtleQ==".to_string(),
            })
            .await
            .expect("remote_process_envelope");
        assert_eq!(reply.seq, 5);
        assert_eq!(reply.ciphertext_b64, "cmVwbHk=");
    }
}
