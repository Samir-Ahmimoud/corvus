//! Orquestación de sesiones, ejecutor con checkpoints automáticos y despacho de peticiones IPC.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use chrono::Utc;
use corvus_core::{
    AgentEvent, AgentEventEnvelope, AgentRunRequest, CorvusError, HealthStatus, IpcPayload,
    IpcRequest, IpcResponse, LlmProvider, NetworkPolicy, ProjectPolicy, Result, SandboxProvider,
    SessionId, SessionStatus, SessionSummary, ToolCallRequest,
};
use corvus_git::{CheckpointManager, WorktreeManager, is_git_available};
use corvus_llm::{
    NativeAgentLoop, OllamaProvider, ToolExecutor, WorktreeToolExecutor, default_tools,
};
use corvus_sandbox::{LinuxBwrapSandbox, SecretVault};
use tokio::sync::{RwLock, mpsc, watch};
use tracing::{debug, info, warn};

use crate::storage::EventStore;

/// Tiempo máximo de espera al comprobar la disponibilidad de Ollama en `Health`.
const OLLAMA_HEALTH_TIMEOUT: Duration = Duration::from_secs(2);

/// Reglas base del agente nativo sobre el worktree aislado.
const DEFAULT_SYSTEM_RULES: &str = "Eres corvus, un agente de ingeniería de software seguro operando sobre un Git worktree aislado. Usa las herramientas disponibles para inspeccionar archivos, aplicar cambios y verificar resultados en el sandbox antes de responder.";

/// Estado compartido del daemon `corvusd`.
pub struct DaemonState {
    store: EventStore,
    vault: Arc<RwLock<SecretVault>>,
    sandbox: Arc<LinuxBwrapSandbox>,
    ollama: Arc<OllamaProvider>,
    llm_provider: Arc<dyn LlmProvider>,
    socket_path: PathBuf,
    shutdown_tx: watch::Sender<bool>,
}

impl DaemonState {
    /// Crea el estado del daemon usando SQLite en `db_path`, socket Unix y Ollama en `ollama_url`.
    pub fn new(
        db_path: impl AsRef<Path>,
        socket_path: impl Into<PathBuf>,
        ollama_url: impl Into<String>,
    ) -> Result<Self> {
        let store = EventStore::open(db_path.as_ref())?;
        let ollama = Arc::new(OllamaProvider::new(ollama_url));
        let llm_provider: Arc<dyn LlmProvider> = ollama.clone();
        Ok(Self::build(store, socket_path.into(), ollama, llm_provider))
    }

    /// Crea el estado del daemon inyectando un [`LlmProvider`] personalizado (útil para tests).
    #[allow(dead_code)]
    pub fn with_provider(
        db_path: impl AsRef<Path>,
        socket_path: impl Into<PathBuf>,
        ollama_url: impl Into<String>,
        provider: Arc<dyn LlmProvider>,
    ) -> Result<Self> {
        let store = EventStore::open(db_path.as_ref())?;
        let ollama = Arc::new(OllamaProvider::new(ollama_url));
        Ok(Self::build(store, socket_path.into(), ollama, provider))
    }

    /// Crea el estado del daemon a partir de un [`EventStore`] ya abierto y un [`LlmProvider`].
    #[allow(dead_code)]
    pub fn with_store_and_provider(
        store: EventStore,
        socket_path: impl Into<PathBuf>,
        ollama_url: impl Into<String>,
        provider: Arc<dyn LlmProvider>,
    ) -> Self {
        let ollama = Arc::new(OllamaProvider::new(ollama_url));
        Self::build(store, socket_path.into(), ollama, provider)
    }

    fn build(
        store: EventStore,
        socket_path: PathBuf,
        ollama: Arc<OllamaProvider>,
        llm_provider: Arc<dyn LlmProvider>,
    ) -> Self {
        let vault = Arc::new(RwLock::new(SecretVault::new()));
        let sandbox = Arc::new(LinuxBwrapSandbox::with_vault(Arc::clone(&vault)));
        let (shutdown_tx, _shutdown_rx) = watch::channel(false);

        Self {
            store,
            vault,
            sandbox,
            ollama,
            llm_provider,
            socket_path,
            shutdown_tx,
        }
    }

    /// Devuelve un receptor para observar la señal de apagado limpio.
    #[must_use]
    pub fn subscribe_shutdown(&self) -> watch::Receiver<bool> {
        self.shutdown_tx.subscribe()
    }

    /// Activa el apagado limpio del daemon.
    pub fn trigger_shutdown(&self) {
        let _ = self.shutdown_tx.send(true);
    }

    /// Ruta del Unix Domain Socket configurada para este daemon.
    #[must_use]
    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    /// Referencia al almacén persistente de eventos y sesiones.
    #[must_use]
    #[allow(dead_code)]
    pub fn store(&self) -> &EventStore {
        &self.store
    }

    /// Referencia a la bóveda *secretless* en memoria.
    #[must_use]
    #[allow(dead_code)]
    pub fn vault(&self) -> &Arc<RwLock<SecretVault>> {
        &self.vault
    }

    /// Referencia al proveedor de sandbox Linux.
    #[must_use]
    #[allow(dead_code)]
    pub fn sandbox(&self) -> &Arc<LinuxBwrapSandbox> {
        &self.sandbox
    }

    /// Referencia al cliente de Ollama configurado.
    #[must_use]
    #[allow(dead_code)]
    pub fn ollama(&self) -> &Arc<OllamaProvider> {
        &self.ollama
    }
}

/// Ejecutor de herramientas que crea un checkpoint Git sombra automático antes de
/// acciones potencialmente mutantes (`write_file` y `run_in_sandbox`).
pub struct CheckpointToolExecutor {
    inner: WorktreeToolExecutor,
    session_id: SessionId,
    worktree_path: PathBuf,
    store: EventStore,
    event_tx: Option<mpsc::Sender<AgentEvent>>,
}

impl CheckpointToolExecutor {
    /// Envuelve un [`WorktreeToolExecutor`] con creación automática de checkpoints sombra.
    #[must_use]
    pub fn new(
        inner: WorktreeToolExecutor,
        session_id: SessionId,
        worktree_path: PathBuf,
        store: EventStore,
        event_tx: Option<mpsc::Sender<AgentEvent>>,
    ) -> Self {
        Self {
            inner,
            session_id,
            worktree_path,
            store,
            event_tx,
        }
    }

    async fn create_pre_action_checkpoint(&self, tool_name: &str) -> Result<()> {
        let label = format!("pre-{tool_name}");
        let cp = CheckpointManager::create_checkpoint_async(
            self.worktree_path.clone(),
            self.session_id,
            label,
        )
        .await?;

        let cp_for_store = cp.clone();
        spawn_store(self.store.clone(), move |s| {
            s.save_checkpoint(&cp_for_store)
        })
        .await?;

        let event = AgentEvent::CheckpointCreated {
            checkpoint_id: cp.id.clone(),
            label: cp.label.clone(),
            tree_hash: cp.tree_hash.clone(),
        };

        if let Some(tx) = &self.event_tx {
            let _ = tx.send(event).await;
        } else {
            let env = AgentEventEnvelope::new(self.session_id, event);
            spawn_store(self.store.clone(), move |s| s.append_event(&env)).await?;
        }

        debug!(
            session_id = %self.session_id,
            checkpoint_id = %cp.id,
            tool = tool_name,
            "Checkpoint sombra automático creado antes de ejecutar herramienta"
        );
        Ok(())
    }
}

#[async_trait]
impl ToolExecutor for CheckpointToolExecutor {
    async fn execute_tool(&self, call: &ToolCallRequest) -> Result<String> {
        if matches!(call.name.as_str(), "write_file" | "run_in_sandbox") {
            self.create_pre_action_checkpoint(&call.name).await?;
        }
        self.inner.execute_tool(call).await
    }
}

/// Procesa una [`IpcRequest`] contra el [`DaemonState`] y devuelve siempre una [`IpcResponse`].
pub async fn handle_request(state: &Arc<DaemonState>, req: IpcRequest) -> IpcResponse {
    match dispatch_request(state, req).await {
        Ok(payload) => IpcResponse::ok(payload),
        Err(err) => error_to_ipc_response(&err),
    }
}

/// Mapea un [`CorvusError`] a una [`IpcResponse::Err`] con código estable.
#[must_use]
pub fn error_to_ipc_response(err: &CorvusError) -> IpcResponse {
    let code = match err {
        CorvusError::NotFound(_) => "not_found",
        CorvusError::PolicyDenied(_) => "policy_denied",
        CorvusError::Git(_) => "git_error",
        CorvusError::Sandbox(_) => "sandbox_error",
        CorvusError::Llm(_) => "llm_error",
        CorvusError::CircuitBreakerTripped(_) => "circuit_breaker",
        CorvusError::Config(_) => "config_error",
        CorvusError::Storage(_) => "storage_error",
        CorvusError::Ipc(_) | CorvusError::Io(_) => "internal_error",
    };
    IpcResponse::err(code, err.to_string())
}

async fn dispatch_request(state: &Arc<DaemonState>, req: IpcRequest) -> Result<IpcPayload> {
    match req {
        IpcRequest::Ping => Ok(IpcPayload::Pong),
        IpcRequest::Health => handle_health(state).await,
        IpcRequest::ListSessions => {
            let sessions = spawn_store(state.store.clone(), |s| s.list_sessions()).await?;
            Ok(IpcPayload::Sessions(sessions))
        }
        IpcRequest::CreateSession {
            repo_path,
            branch_name,
            model,
            profile,
            network_policy,
        } => {
            handle_create_session(
                state,
                repo_path,
                branch_name,
                model,
                profile,
                network_policy,
            )
            .await
        }
        IpcRequest::SendPrompt { session_id, prompt } => {
            handle_send_prompt(state, session_id, prompt).await
        }
        IpcRequest::GetDiff { session_id } => handle_get_diff(state, session_id).await,
        IpcRequest::ListCheckpoints { session_id } => {
            handle_list_checkpoints(state, session_id).await
        }
        IpcRequest::Rollback {
            session_id,
            checkpoint_id,
        } => handle_rollback(state, session_id, checkpoint_id).await,
        IpcRequest::GetEvents { session_id, limit } => {
            handle_get_events(state, session_id, limit).await
        }
        IpcRequest::CloseSession {
            session_id,
            remove_worktree,
        } => handle_close_session(state, session_id, remove_worktree).await,
        IpcRequest::VaultSet {
            name,
            value,
            allowed_hosts,
        } => handle_vault_set(state, name, value, allowed_hosts).await,
        IpcRequest::VaultList => {
            let entries = state.vault.read().await.list_metadata();
            Ok(IpcPayload::VaultEntries(entries))
        }
        IpcRequest::Shutdown => {
            info!("Petición IPC Shutdown recibida; señalizando apagado limpio");
            state.trigger_shutdown();
            Ok(IpcPayload::ShuttingDown)
        }
    }
}

async fn handle_health(state: &Arc<DaemonState>) -> Result<IpcPayload> {
    let git_task = tokio::task::spawn_blocking(is_git_available);
    let sandbox = Arc::clone(&state.sandbox);
    let bwrap_task = tokio::task::spawn_blocking(move || sandbox.is_available());
    let active_task = spawn_store(state.store.clone(), |s| s.count_active_sessions());
    let ollama_fut = tokio::time::timeout(OLLAMA_HEALTH_TIMEOUT, state.llm_provider.list_models());

    let (git_res, bwrap_res, active_sessions, ollama_res) =
        tokio::join!(git_task, bwrap_task, active_task, ollama_fut);

    let git_available = git_res.unwrap_or(false);
    let bwrap_available = bwrap_res.unwrap_or(false);
    let active_sessions = active_sessions?;
    let ollama_reachable = ollama_res.is_ok_and(|res| res.is_ok());

    Ok(IpcPayload::Health(HealthStatus {
        version: env!("CARGO_PKG_VERSION").to_string(),
        pid: std::process::id(),
        socket_path: state.socket_path.clone(),
        git_available,
        bwrap_available,
        ollama_reachable,
        active_sessions,
    }))
}

async fn handle_create_session(
    state: &Arc<DaemonState>,
    repo_path: PathBuf,
    branch_name: Option<String>,
    model: String,
    profile: corvus_core::CapabilityProfile,
    network_policy: NetworkPolicy,
) -> Result<IpcPayload> {
    let model = model.trim().to_string();
    if model.is_empty() {
        return Err(CorvusError::Config(
            "El nombre del modelo no puede estar vacío".to_string(),
        ));
    }

    let session_id = SessionId::new();
    let wt = WorktreeManager::create_worktree_async(repo_path, session_id, branch_name).await?;

    // Si falla la política o la creación del checkpoint inicial, limpiamos el worktree para no dejar huérfanos.
    let setup_result = async {
        // La política se lee del repositorio raíz confiable (no del worktree modificable por el agente).
        let policy = load_project_policy(&wt.repo_path).await?;
        let effective_network = match (&network_policy, &policy.sandbox.network) {
            (NetworkPolicy::DenyAll, NetworkPolicy::Allowlist(hosts)) => {
                NetworkPolicy::Allowlist(hosts.clone())
            }
            _ => network_policy,
        };

        let init_cp = CheckpointManager::create_checkpoint_async(
            wt.worktree_path.clone(),
            session_id,
            "init".to_string(),
        )
        .await?;

        let summary = SessionSummary {
            session_id,
            repo_path: wt.repo_path.clone(),
            worktree_path: wt.worktree_path.clone(),
            branch_name: wt.branch_name.clone(),
            model,
            profile,
            network_policy: effective_network,
            status: SessionStatus::Active,
            created_at: Utc::now(),
        };

        let summary_clone = summary.clone();
        let cp_clone = init_cp.clone();
        spawn_store(state.store.clone(), move |store| {
            store.upsert_session(&summary_clone)?;
            store.save_checkpoint(&cp_clone)?;
            store.append_event(&AgentEventEnvelope::new(
                session_id,
                AgentEvent::SessionCreated {
                    repo_path: summary_clone.repo_path.clone(),
                    model: summary_clone.model.clone(),
                    profile: summary_clone.profile,
                },
            ))?;
            store.append_event(&AgentEventEnvelope::new(
                session_id,
                AgentEvent::WorktreePrepared {
                    worktree_path: summary_clone.worktree_path.clone(),
                    branch_name: summary_clone.branch_name.clone(),
                },
            ))?;
            store.append_event(&AgentEventEnvelope::new(
                session_id,
                AgentEvent::CheckpointCreated {
                    checkpoint_id: cp_clone.id,
                    label: cp_clone.label,
                    tree_hash: cp_clone.tree_hash,
                },
            ))?;
            Ok(())
        })
        .await?;

        Ok::<SessionSummary, CorvusError>(summary)
    }
    .await;

    match setup_result {
        Ok(summary) => {
            info!(
                %session_id,
                branch = %summary.branch_name,
                worktree = %summary.worktree_path.display(),
                "Sesión creada correctamente"
            );
            Ok(IpcPayload::SessionCreated(summary))
        }
        Err(err) => {
            warn!(%session_id, "Error inicializando sesión; revirtiendo worktree: {err}");
            let _ = WorktreeManager::remove_worktree_async(
                wt.repo_path,
                wt.worktree_path,
                Some(wt.branch_name),
                true,
            )
            .await;
            Err(err)
        }
    }
}

async fn handle_send_prompt(
    state: &Arc<DaemonState>,
    session_id: SessionId,
    prompt: String,
) -> Result<IpcPayload> {
    if prompt.trim().is_empty() {
        return Err(CorvusError::Config(
            "El prompt enviado a la sesión no puede estar vacío".to_string(),
        ));
    }

    let session = spawn_store(state.store.clone(), move |s| {
        s.try_mark_session_busy(session_id)
    })
    .await?;

    let guard = BusySessionGuard::new(state.store.clone(), session_id);

    let outcome = run_prompt_on_session(state, &session, prompt).await;
    match outcome {
        Ok(payload) => {
            guard.finish(SessionStatus::Active).await?;
            Ok(payload)
        }
        Err(err) => {
            let _ = guard.finish(SessionStatus::Error).await;
            Err(err)
        }
    }
}

async fn run_prompt_on_session(
    state: &Arc<DaemonState>,
    session: &SessionSummary,
    prompt: String,
) -> Result<IpcPayload> {
    let session_id = session.session_id;
    let history = spawn_store(state.store.clone(), move |s| s.list_messages(session_id)).await?;
    let policy = load_project_policy(&session.repo_path).await?;

    let (event_tx, mut event_rx) = mpsc::channel::<AgentEvent>(128);
    let store_for_events = state.store.clone();
    let forwarder = tokio::spawn(async move {
        while let Some(ev) = event_rx.recv().await {
            let env = AgentEventEnvelope::new(session_id, ev);
            if let Err(err) =
                spawn_store(store_for_events.clone(), move |s| s.append_event(&env)).await
            {
                warn!(%session_id, "No se pudo persistir evento en tiempo real: {err}");
            }
        }
    });

    let worktree_executor = WorktreeToolExecutor::new(
        session.worktree_path.clone(),
        Arc::clone(&state.sandbox) as Arc<dyn SandboxProvider>,
        session.network_policy.clone(),
        policy.sandbox.limits,
    );
    let checkpoint_executor = Arc::new(CheckpointToolExecutor::new(
        worktree_executor,
        session_id,
        session.worktree_path.clone(),
        state.store.clone(),
        Some(event_tx.clone()),
    ));
    let agent = NativeAgentLoop::new(Arc::clone(&state.llm_provider), checkpoint_executor);

    let req = AgentRunRequest {
        session_id,
        worktree_path: session.worktree_path.clone(),
        model: session.model.clone(),
        profile: session.profile,
        prompt: prompt.clone(),
        network: session.network_policy.clone(),
        circuit_breaker: policy.circuit_breaker,
    };

    let tools = default_tools();
    let run_result = agent
        .run(
            &req,
            DEFAULT_SYSTEM_RULES,
            &[],
            &history,
            &tools,
            Some(&event_tx),
        )
        .await;

    // Soltamos el agente (que retiene un Sender dentro de CheckpointToolExecutor) y el sender local
    // antes de esperar al forwarder para que el canal mpsc se cierre limpiamente sin interbloqueos.
    drop(agent);
    drop(event_tx);
    let _ = forwarder.await;

    let run_result = run_result?;

    let response_text = run_result.final_response.clone();
    let prompt_for_store = prompt;
    spawn_store(state.store.clone(), move |s| {
        s.save_conversation_turn(session_id, &prompt_for_store, &response_text)
    })
    .await?;

    let diff = WorktreeManager::diff_async(session.worktree_path.clone()).await?;
    let diff_event = AgentEventEnvelope::new(
        session_id,
        AgentEvent::DiffUpdated {
            files_changed: diff.files.len(),
            total_additions: diff.total_additions,
            total_deletions: diff.total_deletions,
        },
    );
    spawn_store(state.store.clone(), move |s| s.append_event(&diff_event)).await?;

    Ok(IpcPayload::PromptCompleted {
        session_id,
        response: run_result.final_response,
        iterations: run_result.iterations,
        total_tokens: run_result.total_tokens,
        tripped_breaker: run_result.tripped_breaker,
        diff,
    })
}

async fn handle_get_diff(state: &Arc<DaemonState>, session_id: SessionId) -> Result<IpcPayload> {
    let session = require_session(&state.store, session_id).await?;
    let diff = WorktreeManager::diff_async(session.worktree_path).await?;
    Ok(IpcPayload::Diff(diff))
}

async fn handle_list_checkpoints(
    state: &Arc<DaemonState>,
    session_id: SessionId,
) -> Result<IpcPayload> {
    let session = require_session(&state.store, session_id).await?;
    if session.status == SessionStatus::Closed && !session.worktree_path.exists() {
        let saved =
            spawn_store(state.store.clone(), move |s| s.list_checkpoints(session_id)).await?;
        return Ok(IpcPayload::Checkpoints(saved));
    }

    let checkpoints =
        CheckpointManager::list_checkpoints_async(session.worktree_path, session_id).await?;
    Ok(IpcPayload::Checkpoints(checkpoints))
}

async fn handle_rollback(
    state: &Arc<DaemonState>,
    session_id: SessionId,
    checkpoint_id: corvus_core::CheckpointId,
) -> Result<IpcPayload> {
    let session = require_session(&state.store, session_id).await?;
    match session.status {
        SessionStatus::Closed => {
            return Err(CorvusError::PolicyDenied(format!(
                "No se puede hacer rollback sobre la sesión cerrada '{session_id}'"
            )));
        }
        SessionStatus::Busy => {
            return Err(CorvusError::PolicyDenied(format!(
                "No se puede hacer rollback mientras la sesión '{session_id}' está ocupada"
            )));
        }
        SessionStatus::Active | SessionStatus::Error => {}
    }

    let rolled = CheckpointManager::rollback_checkpoint_async(
        session.worktree_path,
        session_id,
        checkpoint_id,
    )
    .await?;

    let env = AgentEventEnvelope::new(
        session_id,
        AgentEvent::CheckpointRolledBack {
            checkpoint_id: rolled.id.clone(),
        },
    );
    spawn_store(state.store.clone(), move |s| s.append_event(&env)).await?;

    Ok(IpcPayload::RolledBack {
        session_id,
        checkpoint_id: rolled.id,
    })
}

async fn handle_get_events(
    state: &Arc<DaemonState>,
    session_id: SessionId,
    limit: Option<usize>,
) -> Result<IpcPayload> {
    let _ = require_session(&state.store, session_id).await?;
    let events = spawn_store(state.store.clone(), move |s| {
        s.list_events(session_id, limit)
    })
    .await?;
    Ok(IpcPayload::Events(events))
}

async fn handle_close_session(
    state: &Arc<DaemonState>,
    session_id: SessionId,
    remove_worktree: bool,
) -> Result<IpcPayload> {
    let session = require_session(&state.store, session_id).await?;
    if session.status == SessionStatus::Busy {
        return Err(CorvusError::PolicyDenied(format!(
            "No se puede cerrar la sesión '{session_id}' mientras está ocupada"
        )));
    }

    if remove_worktree && session.worktree_path.exists() {
        WorktreeManager::remove_worktree_async(
            session.repo_path,
            session.worktree_path,
            Some(session.branch_name),
            true,
        )
        .await?;
    }

    if session.status != SessionStatus::Closed {
        spawn_store(state.store.clone(), move |s| {
            s.update_session_status(session_id, SessionStatus::Closed)?;
            s.append_event(&AgentEventEnvelope::new(
                session_id,
                AgentEvent::SessionFinished {
                    status: SessionStatus::Closed,
                },
            ))?;
            Ok(())
        })
        .await?;
    }

    Ok(IpcPayload::SessionClosed { session_id })
}

async fn handle_vault_set(
    state: &Arc<DaemonState>,
    name: String,
    value: String,
    allowed_hosts: Vec<String>,
) -> Result<IpcPayload> {
    let clean_name = name.trim().to_string();
    if clean_name.is_empty() {
        return Err(CorvusError::Config(
            "El nombre del secreto en la bóveda no puede estar vacío".to_string(),
        ));
    }

    let metadata = {
        let mut vault = state.vault.write().await;
        vault.insert(clean_name.clone(), value, allowed_hosts);
        vault
            .list_metadata()
            .into_iter()
            .find(|m| m.name == clean_name)
            .ok_or_else(|| {
                CorvusError::Storage(format!(
                    "No se pudieron recuperar los metadatos del secreto '{clean_name}'"
                ))
            })?
    };

    Ok(IpcPayload::VaultUpdated { metadata })
}

async fn require_session(store: &EventStore, session_id: SessionId) -> Result<SessionSummary> {
    spawn_store(store.clone(), move |s| s.get_session(session_id))
        .await?
        .ok_or_else(|| CorvusError::NotFound(format!("Sesión no encontrada: {session_id}")))
}

async fn load_project_policy(repo_path: &Path) -> Result<ProjectPolicy> {
    let policy_path = repo_path.join(".corvus-policy.toml");
    match tokio::fs::read_to_string(&policy_path).await {
        Ok(raw) => ProjectPolicy::from_toml_str(&raw),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(ProjectPolicy::default()),
        Err(err) => Err(CorvusError::Io(err)),
    }
}

async fn spawn_store<F, T>(store: EventStore, f: F) -> Result<T>
where
    F: FnOnce(&EventStore) -> Result<T> + Send + 'static,
    T: Send + 'static,
{
    tokio::task::spawn_blocking(move || f(&store))
        .await
        .map_err(|e| CorvusError::Storage(format!("Error en tarea bloqueante de SQLite: {e}")))?
}

/// Guardia RAII que garantiza restaurar el estado de la sesión si `SendPrompt`
/// es cancelado o falla antes de completar.
struct BusySessionGuard {
    store: EventStore,
    session_id: SessionId,
    armed: bool,
}

impl BusySessionGuard {
    fn new(store: EventStore, session_id: SessionId) -> Self {
        Self {
            store,
            session_id,
            armed: true,
        }
    }

    async fn finish(mut self, status: SessionStatus) -> Result<()> {
        let sid = self.session_id;
        let res = spawn_store(self.store.clone(), move |s| {
            s.update_session_status(sid, status)
        })
        .await;
        if res.is_ok() {
            self.armed = false;
        }
        res
    }
}

impl Drop for BusySessionGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = self
                .store
                .update_session_status(self.session_id, SessionStatus::Error);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    use corvus_core::{CapabilityProfile, ResourceLimits, SandboxExecOutput, SandboxExecRequest};
    use serde_json::json;
    use tempfile::TempDir;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    struct MockSandboxProvider;

    #[async_trait]
    impl SandboxProvider for MockSandboxProvider {
        async fn execute(&self, _req: SandboxExecRequest) -> Result<SandboxExecOutput> {
            Ok(SandboxExecOutput {
                exit_code: 0,
                stdout: "sandbox ok".to_string(),
                stderr: String::new(),
                timed_out: false,
                truncated: false,
                duration_ms: 5,
            })
        }

        fn name(&self) -> &'static str {
            "mock-sandbox"
        }

        fn is_available(&self) -> bool {
            true
        }
    }

    fn init_repo() -> TempDir {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        for args in [
            vec!["init"],
            vec!["config", "user.name", "Corvus Session Test"],
            vec!["config", "user.email", "session-test@corvus.local"],
        ] {
            let out = Command::new("git")
                .arg("-C")
                .arg(root)
                .args(&args)
                .output()
                .unwrap();
            assert!(out.status.success());
        }
        std::fs::write(root.join("README.md"), "# Session Test\n").unwrap();
        let out = Command::new("git")
            .arg("-C")
            .arg(root)
            .args(["add", "."])
            .output()
            .unwrap();
        assert!(out.status.success());
        let out = Command::new("git")
            .arg("-C")
            .arg(root)
            .args(["commit", "-m", "init"])
            .output()
            .unwrap();
        assert!(out.status.success());
        dir
    }

    #[test]
    fn error_mapping_covers_all_corvus_error_variants() {
        let cases = [
            (CorvusError::NotFound("x".into()), "not_found"),
            (CorvusError::PolicyDenied("x".into()), "policy_denied"),
            (CorvusError::Git("x".into()), "git_error"),
            (CorvusError::Sandbox("x".into()), "sandbox_error"),
            (CorvusError::Llm("x".into()), "llm_error"),
            (
                CorvusError::CircuitBreakerTripped("x".into()),
                "circuit_breaker",
            ),
            (CorvusError::Config("x".into()), "config_error"),
            (CorvusError::Storage("x".into()), "storage_error"),
            (CorvusError::Ipc("x".into()), "internal_error"),
            (
                CorvusError::Io(std::io::Error::other("x")),
                "internal_error",
            ),
        ];

        for (err, expected_code) in cases {
            match error_to_ipc_response(&err) {
                IpcResponse::Err { code, .. } => assert_eq!(code, expected_code),
                other => panic!("esperaba IpcResponse::Err, obtenido: {other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn checkpoint_tool_executor_creates_shadow_checkpoint_before_run_in_sandbox() {
        let repo = init_repo();
        let sid = SessionId::new();
        let wt = WorktreeManager::create_worktree_async(repo.path().to_path_buf(), sid, None)
            .await
            .unwrap();
        let store = EventStore::open_in_memory().unwrap();
        let (tx, mut rx) = mpsc::channel(8);

        let inner = WorktreeToolExecutor::new(
            wt.worktree_path.clone(),
            Arc::new(MockSandboxProvider),
            NetworkPolicy::DenyAll,
            ResourceLimits::default(),
        );
        let executor = CheckpointToolExecutor::new(
            inner,
            sid,
            wt.worktree_path.clone(),
            store.clone(),
            Some(tx),
        );

        let out = executor
            .execute_tool(&ToolCallRequest {
                id: "call_1".to_string(),
                name: "run_in_sandbox".to_string(),
                arguments: json!({ "command": "echo", "args": ["hi"] }),
            })
            .await
            .unwrap();
        assert!(out.contains("sandbox ok"));

        let cps = CheckpointManager::list_checkpoints_async(wt.worktree_path.clone(), sid)
            .await
            .unwrap();
        assert_eq!(cps.len(), 1);
        assert_eq!(cps[0].label, "pre-run_in_sandbox");
        assert_eq!(store.list_checkpoints(sid).unwrap(), cps);

        let emitted = rx.recv().await.expect("debe emitir CheckpointCreated");
        assert!(matches!(
            emitted,
            AgentEvent::CheckpointCreated { label, .. } if label == "pre-run_in_sandbox"
        ));
    }

    #[tokio::test]
    async fn health_checks_real_ollama_reachability_and_list_sessions() {
        let tmp = TempDir::new().unwrap();

        // 1. Puerto cerrado -> ollama_reachable = false.
        let closed_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let closed_port = closed_listener.local_addr().unwrap().port();
        drop(closed_listener);

        let state_down = Arc::new(
            DaemonState::new(
                tmp.path().join("down.db"),
                tmp.path().join("down.sock"),
                format!("http://127.0.0.1:{closed_port}"),
            )
            .unwrap(),
        );
        match handle_request(&state_down, IpcRequest::Health).await {
            IpcResponse::Ok {
                payload: IpcPayload::Health(h),
            } => {
                assert!(!h.ollama_reachable);
                assert_eq!(h.active_sessions, 0);
            }
            other => panic!("esperaba Health, obtenido: {other:?}"),
        }

        // 2. Servidor HTTP simulando /api/tags -> ollama_reachable = true.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_task = tokio::spawn(async move {
            if let Ok((mut stream, _)) = listener.accept().await {
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf).await;
                let body = r#"{"models":[{"name":"gemma4:e4b-it-qat","size":4000000000,"details":{"parameter_size":"4.5B"}}]}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            }
        });

        let state_up = Arc::new(
            DaemonState::new(
                tmp.path().join("up.db"),
                tmp.path().join("up.sock"),
                format!("http://{addr}"),
            )
            .unwrap(),
        );
        let repo = init_repo();
        let _ = handle_request(
            &state_up,
            IpcRequest::CreateSession {
                repo_path: repo.path().to_path_buf(),
                branch_name: None,
                model: "gemma4:e4b-it-qat".to_string(),
                profile: CapabilityProfile::LocalCompact,
                network_policy: NetworkPolicy::DenyAll,
            },
        )
        .await;

        match handle_request(&state_up, IpcRequest::Health).await {
            IpcResponse::Ok {
                payload: IpcPayload::Health(h),
            } => {
                assert!(h.ollama_reachable);
                assert_eq!(h.active_sessions, 1);
            }
            other => panic!("esperaba Health, obtenido: {other:?}"),
        }

        match handle_request(&state_up, IpcRequest::ListSessions).await {
            IpcResponse::Ok {
                payload: IpcPayload::Sessions(sessions),
            } => assert_eq!(sessions.len(), 1),
            other => panic!("esperaba Sessions, obtenido: {other:?}"),
        }

        let _ = server_task.await;
    }
}
