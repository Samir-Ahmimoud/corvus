//! Orquestación de sesiones, ejecutor con checkpoints automáticos y despacho de peticiones IPC.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use chrono::Utc;
use corvus_core::{
    AgentEvent, AgentEventEnvelope, AgentRunRequest, ByoaPreset, CapabilityProfile, CheckpointInfo,
    CorvusError, DagPipelineSpec, DiffAnnotation, DiffSummary, FanOutSpec, GraphStats, GraphView,
    HealthStatus, InboxProposal, InboxProposalKind, InboxProposalStatus, IpcPayload, IpcRequest,
    IpcResponse, LlmProvider, MemoryLayer, MemoryNodeSummary, MemoryScope, NetworkPolicy,
    ProjectId, ProjectPolicy, RemoteAlertSeverity, RemoteInboxItem, Result, SandboxProvider,
    SessionId, SessionStatus, SessionSummary, SkillExecOutput, SkillRecord, SystemOneMetrics,
    ToolCallRequest, default_vault_path,
};
use corvus_git::{CheckpointManager, WorktreeManager, is_git_available};
use corvus_graph::{ContextGraph, NewNodeInput};
use corvus_integrations::{
    CdpClient, dispatch_fetch_issue, dispatch_list_issues, dispatch_post_comment,
    format_design_prompt,
};
use corvus_llm::{
    NativeAgentLoop, OllamaProvider, ToolExecutor, WorktreeToolExecutor, default_tools,
};
use corvus_orchestrator::{
    ByoaAgentBackend, DagEngine, FanOutRunner, McpBackend, McpServer, format_review_prompt,
    list_byoa_presets,
};
use corvus_remote::{RemoteActionHandler, RemoteManager, process_encrypted_envelope};
use corvus_sandbox::{LinuxBwrapSandbox, SecretVault};
use corvus_skills::{LocalSkillRegistry, SkillSourcePolicy};
use corvus_system1::LocalSystemOne;
use tokio::sync::{RwLock, mpsc, watch};
use tracing::{debug, info, warn};

use crate::accounts::{self, AccountManager, DynamicLlmRouter};
use crate::extensions::{self, ExtensionsManager};
use crate::storage::EventStore;

/// Tiempo máximo de espera al comprobar la disponibilidad de Ollama en `Health`.
const OLLAMA_HEALTH_TIMEOUT: Duration = Duration::from_secs(2);

/// Reglas base del agente nativo sobre el worktree aislado.
const DEFAULT_SYSTEM_RULES: &str = "Eres corvus, un agente de ingeniería de software seguro operando sobre un Git worktree aislado. Usa las herramientas disponibles para inspeccionar archivos, aplicar cambios y verificar resultados en el sandbox antes de responder.";

/// Estado compartido del daemon `corvusd`.
pub struct DaemonState {
    store: EventStore,
    graph: Arc<ContextGraph>,
    system1: Arc<LocalSystemOne>,
    skills: Arc<LocalSkillRegistry>,
    remote: Arc<RemoteManager>,
    remote_gateway_bind: Arc<RwLock<Option<String>>>,
    vault: Arc<RwLock<SecretVault>>,
    sandbox: Arc<LinuxBwrapSandbox>,
    accounts: Arc<RwLock<AccountManager>>,
    extensions: Arc<RwLock<ExtensionsManager>>,
    ollama: Arc<OllamaProvider>,
    llm_provider: Arc<dyn LlmProvider>,
    socket_path: PathBuf,
    shutdown_tx: watch::Sender<bool>,
}

impl DaemonState {
    /// Crea el estado del daemon usando SQLite en `db_path`, bóveda por defecto, socket Unix y Ollama en `ollama_url`.
    #[allow(dead_code)]
    pub fn new(
        db_path: impl AsRef<Path>,
        socket_path: impl Into<PathBuf>,
        ollama_url: impl Into<String>,
    ) -> Result<Self> {
        Self::new_with_vault(db_path, default_vault_path(), socket_path, ollama_url)
    }

    /// Crea el estado del daemon configurando explícitamente la bóveda Markdown `vault_path`
    /// y abriendo `graph.db`, `system1.db`, `skills.db` y `skills/` en el mismo directorio que `db_path`.
    pub fn new_with_vault(
        db_path: impl AsRef<Path>,
        vault_path: impl AsRef<Path>,
        socket_path: impl Into<PathBuf>,
        ollama_url: impl Into<String>,
    ) -> Result<Self> {
        let skills_dir = sibling_db_path(db_path.as_ref(), "skills");
        Self::new_with_paths(db_path, vault_path, skills_dir, socket_path, ollama_url)
    }

    /// Crea el estado del daemon configurando explícitamente `db_path`, `vault_path` y `skills_dir`.
    pub fn new_with_paths(
        db_path: impl AsRef<Path>,
        vault_path: impl AsRef<Path>,
        skills_dir: impl AsRef<Path>,
        socket_path: impl Into<PathBuf>,
        ollama_url: impl Into<String>,
    ) -> Result<Self> {
        let db_path = db_path.as_ref();
        let ollama_url = ollama_url.into();
        let ollama = Arc::new(OllamaProvider::new(&ollama_url));
        let accounts = Arc::new(RwLock::new(AccountManager::open(
            sibling_db_path(db_path, "accounts.json"),
            &ollama_url,
        )));
        let extensions = Arc::new(RwLock::new(ExtensionsManager::open(sibling_db_path(
            db_path,
            "extensions.json",
        ))));
        let llm_provider: Arc<dyn LlmProvider> = Arc::new(DynamicLlmRouter::new(
            Arc::clone(&ollama),
            Arc::clone(&accounts),
        ));
        Self::with_paths_and_components(
            db_path,
            vault_path.as_ref(),
            skills_dir.as_ref(),
            socket_path.into(),
            accounts,
            extensions,
            ollama,
            llm_provider,
        )
    }

    /// Crea el estado del daemon inyectando un [`LlmProvider`] personalizado (útil para tests).
    #[allow(dead_code)]
    pub fn with_provider(
        db_path: impl AsRef<Path>,
        socket_path: impl Into<PathBuf>,
        ollama_url: impl Into<String>,
        provider: Arc<dyn LlmProvider>,
    ) -> Result<Self> {
        let vault_path = sibling_db_path(db_path.as_ref(), "vault");
        Self::with_vault_and_provider(db_path, vault_path, socket_path, ollama_url, provider)
    }

    /// Crea el estado del daemon inyectando tanto `vault_path` como un [`LlmProvider`] personalizado.
    #[allow(dead_code)]
    pub fn with_vault_and_provider(
        db_path: impl AsRef<Path>,
        vault_path: impl AsRef<Path>,
        socket_path: impl Into<PathBuf>,
        ollama_url: impl Into<String>,
        provider: Arc<dyn LlmProvider>,
    ) -> Result<Self> {
        let db_path = db_path.as_ref();
        let skills_dir = sibling_db_path(db_path, "skills");
        let ollama_url = ollama_url.into();
        let ollama = Arc::new(OllamaProvider::new(&ollama_url));
        let accounts = Arc::new(RwLock::new(AccountManager::open(
            sibling_db_path(db_path, "accounts.json"),
            &ollama_url,
        )));
        let extensions = Arc::new(RwLock::new(ExtensionsManager::open(sibling_db_path(
            db_path,
            "extensions.json",
        ))));
        Self::with_paths_and_components(
            db_path,
            vault_path.as_ref(),
            &skills_dir,
            socket_path.into(),
            accounts,
            extensions,
            ollama,
            provider,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn with_paths_and_components(
        db_path: &Path,
        vault_path: &Path,
        skills_dir: &Path,
        socket_path: PathBuf,
        accounts: Arc<RwLock<AccountManager>>,
        extensions: Arc<RwLock<ExtensionsManager>>,
        ollama: Arc<OllamaProvider>,
        llm_provider: Arc<dyn LlmProvider>,
    ) -> Result<Self> {
        let store = EventStore::open(db_path)?;
        let graph = Arc::new(ContextGraph::open(
            sibling_db_path(db_path, "graph.db"),
            vault_path,
        )?);
        let system1 = Arc::new(LocalSystemOne::open(&sibling_db_path(
            db_path,
            "system1.db",
        ))?);
        let skills = Arc::new(LocalSkillRegistry::open(
            &sibling_db_path(db_path, "skills.db"),
            skills_dir,
        )?);
        let remote = Arc::new(RemoteManager::open(&sibling_db_path(db_path, "remote.db"))?);
        Ok(Self::build(
            store,
            graph,
            system1,
            skills,
            remote,
            accounts,
            extensions,
            socket_path,
            ollama,
            llm_provider,
        ))
    }

    /// Crea el estado del daemon a partir de un [`EventStore`] ya abierto y un [`LlmProvider`].
    #[allow(dead_code)]
    pub fn with_store_and_provider(
        store: EventStore,
        socket_path: impl Into<PathBuf>,
        ollama_url: impl Into<String>,
        provider: Arc<dyn LlmProvider>,
    ) -> Self {
        let vault_dir =
            std::env::temp_dir().join(format!("corvus-mem-vault-{}", uuid::Uuid::new_v4()));
        let skills_dir =
            std::env::temp_dir().join(format!("corvus-mem-skills-{}", uuid::Uuid::new_v4()));
        let graph = Arc::new(
            ContextGraph::open_in_memory(vault_dir)
                .expect("ContextGraph en memoria no debería fallar"),
        );
        let system1 = Arc::new(
            LocalSystemOne::open_in_memory().expect("LocalSystemOne en memoria no debería fallar"),
        );
        let skills = Arc::new(
            LocalSkillRegistry::open_in_memory(&skills_dir)
                .expect("LocalSkillRegistry en memoria no debería fallar"),
        );
        let remote = Arc::new(
            RemoteManager::open_in_memory().expect("RemoteManager en memoria no debería fallar"),
        );
        let ollama_url = ollama_url.into();
        let ollama = Arc::new(OllamaProvider::new(&ollama_url));
        let accounts = Arc::new(RwLock::new(AccountManager::open_in_memory(&ollama_url)));
        let extensions = Arc::new(RwLock::new(ExtensionsManager::open_in_memory()));
        Self::build(
            store,
            graph,
            system1,
            skills,
            remote,
            accounts,
            extensions,
            socket_path.into(),
            ollama,
            provider,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn build(
        store: EventStore,
        graph: Arc<ContextGraph>,
        system1: Arc<LocalSystemOne>,
        skills: Arc<LocalSkillRegistry>,
        remote: Arc<RemoteManager>,
        accounts: Arc<RwLock<AccountManager>>,
        extensions: Arc<RwLock<ExtensionsManager>>,
        socket_path: PathBuf,
        ollama: Arc<OllamaProvider>,
        llm_provider: Arc<dyn LlmProvider>,
    ) -> Self {
        let vault = Arc::new(RwLock::new(SecretVault::new()));
        let sandbox = Arc::new(LinuxBwrapSandbox::with_vault(Arc::clone(&vault)));
        let remote_gateway_bind = Arc::new(RwLock::new(None));
        let (shutdown_tx, _shutdown_rx) = watch::channel(false);

        Self {
            store,
            graph,
            system1,
            skills,
            remote,
            remote_gateway_bind,
            vault,
            sandbox,
            accounts,
            extensions,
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

    /// Referencia al Context Graph temporal y bóveda Obsidian.
    #[must_use]
    #[allow(dead_code)]
    pub fn graph(&self) -> &Arc<ContextGraph> {
        &self.graph
    }

    /// Referencia al plano de decisiones System-One local.
    #[must_use]
    #[allow(dead_code)]
    pub fn system1(&self) -> &Arc<LocalSystemOne> {
        &self.system1
    }

    /// Referencia al registro Zero-Trust de skills.
    #[must_use]
    #[allow(dead_code)]
    pub fn skills(&self) -> &Arc<LocalSkillRegistry> {
        &self.skills
    }

    /// Referencia al gestor persistente del subsistema remoto E2EE.
    #[must_use]
    pub fn remote(&self) -> &Arc<RemoteManager> {
        &self.remote
    }

    /// Registra o limpia la dirección efectiva del gateway HTTP remoto E2EE.
    pub async fn set_remote_gateway_bind(&self, bind: Option<String>) {
        *self.remote_gateway_bind.write().await = bind;
    }

    /// Devuelve la dirección actual del gateway HTTP remoto E2EE, si está activo.
    pub async fn remote_gateway_bind(&self) -> Option<String> {
        self.remote_gateway_bind.read().await.clone()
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

fn sibling_db_path(db_path: &Path, filename: &str) -> PathBuf {
    match db_path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join(filename),
        _ => PathBuf::from(filename),
    }
}

/// Ejecutor de herramientas que crea un checkpoint Git sombra automático antes de
/// acciones potencialmente mutantes (`write_file`, `run_in_sandbox` o extensiones locales).
pub struct CheckpointToolExecutor {
    inner: WorktreeToolExecutor,
    session_id: SessionId,
    worktree_path: PathBuf,
    store: EventStore,
    event_tx: Option<mpsc::Sender<AgentEvent>>,
    allowed_tools: Option<std::collections::HashSet<String>>,
    extensions: Option<Arc<RwLock<ExtensionsManager>>>,
    sandbox: Option<Arc<dyn SandboxProvider>>,
    network_policy: NetworkPolicy,
    limits: corvus_core::ResourceLimits,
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
            allowed_tools: None,
            extensions: None,
            sandbox: None,
            network_policy: NetworkPolicy::DenyAll,
            limits: corvus_core::ResourceLimits::default(),
        }
    }

    /// Configura el conjunto explícito de herramientas permitidas (desactiva el resto).
    #[must_use]
    pub fn with_allowed_tools(
        mut self,
        allowed: Option<std::collections::HashSet<String>>,
    ) -> Self {
        self.allowed_tools = allowed;
        self
    }

    /// Conecta herramientas personalizadas y MCP externas protegidas por checkpoint sombra.
    #[must_use]
    pub fn with_extensions(
        mut self,
        extensions: Arc<RwLock<ExtensionsManager>>,
        sandbox: Arc<dyn SandboxProvider>,
        network_policy: NetworkPolicy,
        limits: corvus_core::ResourceLimits,
    ) -> Self {
        self.extensions = Some(extensions);
        self.sandbox = Some(sandbox);
        self.network_policy = network_policy;
        self.limits = limits;
        self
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
        if let Some(allowed) = &self.allowed_tools
            && !allowed.contains(&call.name)
        {
            return Err(CorvusError::PolicyDenied(format!(
                "Herramienta '{}' desactivada por el usuario en este chat",
                call.name
            )));
        }

        let ext_target = if let Some(ext) = &self.extensions {
            ext.read().await.resolve_execution_target(&call.name)
        } else {
            None
        };
        if let Some(target) = ext_target {
            if ExtensionsManager::target_needs_checkpoint(&target) {
                self.create_pre_action_checkpoint(&call.name).await?;
            }
            let sandbox = self.sandbox.as_ref().ok_or_else(|| {
                CorvusError::Sandbox("Sandbox no disponible para extensión".to_string())
            })?;
            return extensions::execute_extension_target(
                target,
                call,
                &self.worktree_path,
                sandbox,
                &self.network_policy,
                self.limits,
            )
            .await;
        }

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
        IpcRequest::ListChatHistory => handle_list_chat_history(state).await,
        IpcRequest::GetSessionMessages { session_id } => {
            handle_get_session_messages(state, session_id).await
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
            handle_send_prompt_advanced(state, session_id, prompt, Vec::new(), None, None, None)
                .await
        }
        IpcRequest::SendPromptAdvanced {
            session_id,
            prompt,
            images,
            enabled_tools,
            system_override,
            model_override,
        } => {
            handle_send_prompt_advanced(
                state,
                session_id,
                prompt,
                images,
                enabled_tools,
                system_override,
                model_override,
            )
            .await
        }
        IpcRequest::GetDiff { session_id } => handle_get_diff(state, session_id).await,
        IpcRequest::ListCheckpoints { session_id } => {
            handle_list_checkpoints(state, session_id).await
        }
        IpcRequest::CreateCheckpoint { session_id, label } => {
            handle_create_checkpoint(state, session_id, label).await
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
        IpcRequest::MemoryAdd {
            repo_path,
            global,
            view,
            layer,
            title,
            short_summary,
            body,
            tags,
        } => {
            handle_memory_add(
                state,
                MemoryAddArgs {
                    repo_path,
                    global,
                    view,
                    layer,
                    title,
                    short_summary,
                    body,
                    tags,
                },
            )
            .await
        }
        IpcRequest::MemoryCorrect {
            repo_path,
            target_node_id,
            new_title,
            new_summary,
            new_body,
            reason,
        } => {
            handle_memory_correct(
                state,
                MemoryCorrectArgs {
                    repo_path,
                    target_node_id,
                    new_title,
                    new_summary,
                    new_body,
                    reason,
                },
            )
            .await
        }
        IpcRequest::MemoryQuery {
            repo_path,
            query,
            views,
            max_nodes,
            include_global,
        } => handle_memory_query(state, repo_path, query, views, max_nodes, include_global).await,
        IpcRequest::MemoryStats { repo_path } => handle_memory_stats(state, repo_path).await,
        IpcRequest::MemorySyncVault => {
            let report = spawn_graph(Arc::clone(&state.graph), |graph| graph.sync_vault()).await?;
            Ok(IpcPayload::VaultSynced(report))
        }
        IpcRequest::InboxList { status } => {
            let proposals = spawn_graph(Arc::clone(&state.graph), move |graph| {
                graph.list_inbox(status)
            })
            .await?;
            Ok(IpcPayload::InboxProposals(proposals))
        }
        IpcRequest::InboxDecide {
            proposal_id,
            approve,
            note,
        } => handle_inbox_decide(state, proposal_id, approve, note).await,
        IpcRequest::SystemOneStatus => {
            let metrics =
                spawn_system1(Arc::clone(&state.system1), |system1| system1.metrics()).await?;
            Ok(IpcPayload::SystemOneMetrics(metrics))
        }
        IpcRequest::SystemOneTrain => {
            let metrics =
                spawn_system1(Arc::clone(&state.system1), |system1| system1.retrain()).await?;
            Ok(IpcPayload::SystemOneMetrics(metrics))
        }
        IpcRequest::SkillList { status } => {
            let records = spawn_skills(Arc::clone(&state.skills), move |skills| {
                skills.list_records(status)
            })
            .await?;
            Ok(IpcPayload::Skills(records))
        }
        IpcRequest::SkillInstallLocal { source_dir } => {
            handle_skill_install_local(state, source_dir).await
        }
        IpcRequest::SkillDownload {
            url,
            expected_sha256,
            allow_hosts,
        } => handle_skill_download(state, url, expected_sha256, allow_hosts).await,
        IpcRequest::SkillAudit { name } => {
            let skill = spawn_skills(Arc::clone(&state.skills), move |skills| {
                skills.audit_skill(&name)
            })
            .await?;
            Ok(IpcPayload::SkillAudited {
                skill: Box::new(skill),
            })
        }
        IpcRequest::SkillDecide {
            name,
            approve,
            note,
        } => handle_skill_decide(state, name, approve, note).await,
        IpcRequest::SkillRun {
            name,
            input,
            session_id,
        } => {
            let out = execute_skill_impl(state, name, input, session_id).await?;
            Ok(IpcPayload::SkillExecuted(Box::new(out)))
        }
        IpcRequest::SkillDraftFromGraph {
            repo_path,
            skill_name,
            query,
        } => handle_skill_draft_from_graph(state, repo_path, skill_name, query).await,
        IpcRequest::ByoaPresets => Ok(IpcPayload::ByoaPresets(list_byoa_presets())),
        IpcRequest::ByoaRun {
            session_id,
            preset,
            prompt,
            timeout_secs,
        } => handle_byoa_run(state, session_id, preset, prompt, timeout_secs).await,
        IpcRequest::FanOutRun { spec } => handle_fan_out_run(state, spec).await,
        IpcRequest::DagRun {
            session_id,
            pipeline_toml,
        } => handle_dag_run(state, session_id, pipeline_toml).await,
        IpcRequest::DiffAnnotate {
            session_id,
            file_path,
            line,
            comment,
        } => handle_diff_annotate(state, session_id, file_path, line, comment).await,
        IpcRequest::DiffAnnotationsList {
            session_id,
            unresolved_only,
        } => handle_diff_annotations_list(state, session_id, unresolved_only).await,
        IpcRequest::DiffReviewSend { session_id } => {
            handle_diff_review_send(state, session_id).await
        }
        IpcRequest::McpRequest { raw_json } => {
            let server = McpServer::new(Arc::new(DaemonMcpBackend(Arc::clone(state))));
            let reply = server.handle_json_line(&raw_json).await;
            Ok(IpcPayload::McpResponse { raw_json: reply })
        }
        IpcRequest::DesignTargets { cdp_http_url } => {
            let targets = CdpClient::discover_targets(&cdp_http_url, false).await?;
            Ok(IpcPayload::DesignTargets(targets))
        }
        IpcRequest::DesignInspect {
            cdp_ws_url,
            selector,
            session_id,
            instruction,
        } => handle_design_inspect(state, cdp_ws_url, selector, session_id, instruction).await,
        IpcRequest::ConnectorListIssues {
            provider,
            target,
            secret_name,
            api_base_url,
            limit,
        } => {
            let issues = dispatch_list_issues(
                provider,
                &target,
                &secret_name,
                Arc::clone(&state.vault),
                api_base_url.as_deref(),
                limit,
            )
            .await?;
            Ok(IpcPayload::ExternalIssues(issues))
        }
        IpcRequest::ConnectorFetchIssue {
            provider,
            target,
            issue_id,
            secret_name,
            api_base_url,
        } => {
            let issue = dispatch_fetch_issue(
                provider,
                &target,
                &issue_id,
                &secret_name,
                Arc::clone(&state.vault),
                api_base_url.as_deref(),
            )
            .await?;
            Ok(IpcPayload::ExternalIssue(Box::new(issue)))
        }
        IpcRequest::ConnectorComment {
            provider,
            target,
            issue_id,
            body,
            secret_name,
            api_base_url,
        } => {
            let result = dispatch_post_comment(
                provider,
                &target,
                &issue_id,
                &body,
                &secret_name,
                Arc::clone(&state.vault),
                api_base_url.as_deref(),
            )
            .await?;
            Ok(IpcPayload::ExternalCommented(Box::new(result)))
        }
        IpcRequest::RemoteStatus => {
            let bind = state.remote_gateway_bind().await;
            let status = spawn_remote(Arc::clone(&state.remote), move |r| r.status(bind)).await?;
            Ok(IpcPayload::RemoteStatus(Box::new(status)))
        }
        IpcRequest::RemoteStartPairing { ttl_secs } => {
            let ticket = spawn_remote(Arc::clone(&state.remote), move |r| {
                r.start_pairing(ttl_secs.unwrap_or(300))
            })
            .await?;
            Ok(IpcPayload::RemotePairingStarted(Box::new(ticket)))
        }
        IpcRequest::RemoteCompletePairing {
            pairing_code,
            device_name,
            device_pubkey_b64,
        } => {
            let device = spawn_remote(Arc::clone(&state.remote), move |r| {
                r.complete_pairing(&pairing_code, &device_name, &device_pubkey_b64)
            })
            .await?;
            Ok(IpcPayload::RemoteDevicePaired(Box::new(device)))
        }
        IpcRequest::RemoteListDevices => {
            let devices = spawn_remote(Arc::clone(&state.remote), |r| r.list_devices()).await?;
            Ok(IpcPayload::RemoteDevices(devices))
        }
        IpcRequest::RemoteRevokeDevice { device_id } => {
            let target_id = device_id.clone();
            spawn_remote(Arc::clone(&state.remote), move |r| {
                r.revoke_device(&target_id)
            })
            .await?;
            Ok(IpcPayload::RemoteDeviceRevoked { device_id })
        }
        IpcRequest::RemoteListAlerts => {
            let alerts = spawn_remote(Arc::clone(&state.remote), |r| r.list_alerts()).await?;
            Ok(IpcPayload::RemoteAlerts(alerts))
        }
        IpcRequest::RemoteProcessEnvelope { envelope } => {
            let reply = process_encrypted_envelope(
                &state.remote,
                &DaemonRemoteHandler(Arc::clone(state)),
                &envelope,
            )
            .await?;
            Ok(IpcPayload::RemoteEnvelopeReply(Box::new(reply)))
        }
        IpcRequest::AccountsList => {
            let accounts = state.accounts.read().await.summaries();
            let cli_accounts = tokio::task::spawn_blocking(AccountManager::detect_cli_accounts)
                .await
                .unwrap_or_default();
            Ok(IpcPayload::Accounts {
                accounts,
                cli_accounts,
            })
        }
        IpcRequest::AccountUpsert { input } => {
            let summary = state.accounts.write().await.upsert(*input)?;
            Ok(IpcPayload::AccountUpdated(Box::new(summary)))
        }
        IpcRequest::AccountDelete { account_id } => {
            state.accounts.write().await.delete(&account_id)?;
            Ok(IpcPayload::AccountDeleted { account_id })
        }
        IpcRequest::AccountSetActive { account_id } => {
            let summary = state.accounts.write().await.set_active(&account_id)?;
            Ok(IpcPayload::AccountUpdated(Box::new(summary)))
        }
        IpcRequest::AccountTest { account_id } => {
            let res =
                accounts::test_account_connection(&state.accounts, &state.ollama, &account_id)
                    .await?;
            Ok(IpcPayload::AccountTested(Box::new(res)))
        }
        IpcRequest::AccountDetectCli => {
            let cli_accounts = tokio::task::spawn_blocking(AccountManager::detect_cli_accounts)
                .await
                .unwrap_or_default();
            Ok(IpcPayload::CliAccounts(cli_accounts))
        }
        IpcRequest::ExtensionsList => {
            let snap = state.extensions.read().await.snapshot();
            Ok(IpcPayload::Extensions(Box::new(snap)))
        }
        IpcRequest::McpServerUpsert { server } => {
            let updated = state.extensions.write().await.upsert_mcp_server(*server)?;
            Ok(IpcPayload::McpServerUpdated(Box::new(updated)))
        }
        IpcRequest::McpServerDelete { id } => {
            state.extensions.write().await.delete_mcp_server(&id)?;
            Ok(IpcPayload::McpServerDeleted { id })
        }
        IpcRequest::McpServerProbe { id } => {
            let updated = extensions::probe_and_update_mcp_server(&state.extensions, &id).await?;
            Ok(IpcPayload::McpServerUpdated(Box::new(updated)))
        }
        IpcRequest::McpImportJson { raw_json } => {
            let servers = state.extensions.write().await.import_mcp_json(&raw_json)?;
            Ok(IpcPayload::McpImported {
                count: servers.len(),
                servers,
            })
        }
        IpcRequest::CustomToolUpsert { tool } => {
            let updated = state.extensions.write().await.upsert_custom_tool(*tool)?;
            Ok(IpcPayload::CustomToolUpdated(Box::new(updated)))
        }
        IpcRequest::CustomToolDelete { id } => {
            state.extensions.write().await.delete_custom_tool(&id)?;
            Ok(IpcPayload::CustomToolDeleted { id })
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
    handle_send_prompt_advanced(state, session_id, prompt, Vec::new(), None, None, None).await
}

async fn handle_send_prompt_advanced(
    state: &Arc<DaemonState>,
    session_id: SessionId,
    prompt: String,
    images: Vec<String>,
    enabled_tools: Option<Vec<String>>,
    system_override: Option<String>,
    model_override: Option<String>,
) -> Result<IpcPayload> {
    if prompt.trim().is_empty() && images.is_empty() {
        return Err(CorvusError::Config(
            "El prompt enviado a la sesión no puede estar vacío".to_string(),
        ));
    }

    let session = spawn_store(state.store.clone(), move |s| {
        s.try_mark_session_busy(session_id)
    })
    .await?;

    let guard = BusySessionGuard::new(state.store.clone(), session_id);

    let outcome = run_prompt_on_session(
        state,
        &session,
        prompt,
        images,
        enabled_tools,
        system_override,
        model_override,
    )
    .await;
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

fn compose_effective_system_rules(
    system_override: Option<&str>,
    active_tools: &[corvus_core::ToolDefinition],
    allowed_tools: Option<&std::collections::HashSet<String>>,
) -> String {
    let base = system_override
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_SYSTEM_RULES);

    let mut parts = vec![
        base.to_string(),
        "Regla de veracidad: si una herramienta falla o es bloqueada por política, informa honestamente del motivo y NUNCA afirmes que el archivo fue creado, modificado o verificado.".to_string(),
    ];

    if active_tools.is_empty() {
        parts.push(
            "Restricción de este turno: NO tienes herramientas habilitadas. No emitas bloques <tool_call> ni simules acciones sobre archivos o comandos; responde únicamente en texto."
                .to_string(),
        );
    } else if allowed_tools.is_some() {
        let active_names: Vec<&str> = active_tools.iter().map(|t| t.name.as_str()).collect();
        let disabled_names: Vec<String> = default_tools()
            .into_iter()
            .map(|t| t.name)
            .filter(|name| !active_names.contains(&name.as_str()))
            .collect();
        if !disabled_names.is_empty() {
            parts.push(format!(
                "Restricción de herramientas de este turno — permitidas: [{}]; DESACTIVADAS (prohibidas): [{}]. No invoques herramientas desactivadas; si la petición requiere una herramienta desactivada, rechaza honestamente esa acción e indica qué herramienta debe activar el usuario.",
                active_names.join(", "),
                disabled_names.join(", ")
            ));
        }
    }

    parts.join("\n\n")
}

async fn run_prompt_on_session(
    state: &Arc<DaemonState>,
    session: &SessionSummary,
    prompt: String,
    images: Vec<String>,
    enabled_tools: Option<Vec<String>>,
    system_override: Option<String>,
    model_override: Option<String>,
) -> Result<IpcPayload> {
    let session_id = session.session_id;
    let history = spawn_store(state.store.clone(), move |s| s.list_messages(session_id)).await?;
    let policy = load_project_policy(&session.repo_path).await?;

    let allowed_tools_set: Option<std::collections::HashSet<String>> = enabled_tools.map(|list| {
        list.into_iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect()
    });
    let mut all_tools = default_tools();
    let ext_tools = state.extensions.read().await.tool_definitions();
    all_tools.extend(ext_tools);
    let tools: Vec<_> = match &allowed_tools_set {
        Some(allowed) => all_tools
            .into_iter()
            .filter(|t| allowed.contains(&t.name))
            .collect(),
        None => all_tools,
    };

    let effective_model = model_override
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map_or_else(|| session.model.clone(), str::to_owned);
    let is_cloud = state
        .accounts
        .read()
        .await
        .is_cloud_target_model(&effective_model);
    let mut effective_profile = session.profile;
    if is_cloud {
        effective_profile = CapabilityProfile::Frontier;
    } else if tools.len() > effective_profile.capabilities().max_tools_exposed {
        effective_profile = if tools.len()
            <= CapabilityProfile::LocalMedium
                .capabilities()
                .max_tools_exposed
        {
            CapabilityProfile::LocalMedium
        } else {
            CapabilityProfile::Frontier
        };
    }

    let ctx =
        retrieve_context_snippets(state, &session.repo_path, &prompt, effective_profile, true)
            .await?;

    let (event_tx, forwarder) = spawn_event_forwarder(state.store.clone(), session_id);

    let _ = event_tx
        .send(AgentEvent::MemoryRetrieved {
            nodes_count: ctx.nodes_count,
            views: ctx.views,
            used_summaries_only: ctx.used_summaries_only,
        })
        .await;

    let effective_rules = compose_effective_system_rules(
        system_override.as_deref(),
        &tools,
        allowed_tools_set.as_ref(),
    );

    let worktree_executor = WorktreeToolExecutor::new(
        session.worktree_path.clone(),
        Arc::clone(&state.sandbox) as Arc<dyn SandboxProvider>,
        session.network_policy.clone(),
        policy.sandbox.limits,
    );
    let checkpoint_executor = Arc::new(
        CheckpointToolExecutor::new(
            worktree_executor,
            session_id,
            session.worktree_path.clone(),
            state.store.clone(),
            Some(event_tx.clone()),
        )
        .with_allowed_tools(allowed_tools_set)
        .with_extensions(
            Arc::clone(&state.extensions),
            Arc::clone(&state.sandbox) as Arc<dyn SandboxProvider>,
            session.network_policy.clone(),
            policy.sandbox.limits,
        ),
    );
    let agent = NativeAgentLoop::new(Arc::clone(&state.llm_provider), checkpoint_executor);

    let req = AgentRunRequest {
        session_id,
        worktree_path: session.worktree_path.clone(),
        model: effective_model,
        profile: effective_profile,
        prompt: prompt.clone(),
        network: session.network_policy.clone(),
        circuit_breaker: policy.circuit_breaker,
    };

    let run_result = agent
        .run_with_images(
            &req,
            &effective_rules,
            &ctx.snippets,
            &history,
            &tools,
            &images,
            Some(&event_tx),
        )
        .await;

    // Soltamos el agente (que retiene un Sender dentro de CheckpointToolExecutor) y el sender local
    // antes de esperar al forwarder para que el canal mpsc se cierre limpiamente sin interbloqueos.
    drop(agent);
    drop(event_tx);
    let _ = forwarder.await;

    let run_result = run_result?;

    let prompt_copy = prompt.clone();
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

    let graph_for_episode = Arc::clone(&state.graph);
    let system1_for_episode = Arc::clone(&state.system1);
    let project_id = ctx.project_id;
    let repo_for_episode = session.repo_path.clone();
    let response_for_episode = run_result.final_response.clone();
    let files_changed = diff.files.len();

    let (ep_node, proposal_opt) = tokio::task::spawn_blocking(move || -> Result<_> {
        let (ep_node, proposal_opt) = graph_for_episode.ingest_episode(
            session_id,
            project_id,
            &repo_for_episode,
            &prompt_copy,
            &response_for_episode,
            files_changed,
        )?;
        if let Some(ref proposal) = proposal_opt {
            let (action, confidence, _decision_id) = system1_for_episode.triage_inbox_proposal(
                proposal.kind,
                &proposal.title,
                &proposal.sanitized_summary,
            )?;
            graph_for_episode.update_proposal_triage(&proposal.id, &action, confidence)?;
        }
        Ok((ep_node, proposal_opt))
    })
    .await
    .map_err(|e| {
        CorvusError::Storage(format!(
            "Error en tarea bloqueante de ingesta episódica: {e}"
        ))
    })??;

    let alert_info = proposal_opt.as_ref().map(|proposal| {
        (
            format!("Nueva propuesta Inbox: {}", proposal.title),
            proposal.sanitized_summary.clone(),
            Some(proposal.id.clone()),
        )
    });

    let recorded_env = AgentEventEnvelope::new(
        session_id,
        AgentEvent::MemoryRecorded {
            node_id: ep_node.id,
            layer: ep_node.layer,
            is_global: matches!(ep_node.scope, MemoryScope::Global),
        },
    );
    let proposal_env = proposal_opt.map(|proposal| {
        AgentEventEnvelope::new(
            session_id,
            AgentEvent::InboxProposalCreated {
                proposal_id: proposal.id,
                kind: proposal.kind,
                title: proposal.title,
            },
        )
    });

    spawn_store(state.store.clone(), move |s| {
        s.append_event(&recorded_env)?;
        if let Some(ref env) = proposal_env {
            s.append_event(env)?;
        }
        Ok(())
    })
    .await?;

    if let Some((title, summary, proposal_id)) = alert_info {
        record_remote_alert_best_effort(
            state,
            RemoteAlertSeverity::Info,
            title,
            summary,
            proposal_id,
        )
        .await;
    }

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

async fn handle_list_chat_history(state: &Arc<DaemonState>) -> Result<IpcPayload> {
    let history = spawn_store(state.store.clone(), |s| s.list_chat_history()).await?;
    Ok(IpcPayload::ChatHistory(history))
}

async fn handle_get_session_messages(
    state: &Arc<DaemonState>,
    session_id: SessionId,
) -> Result<IpcPayload> {
    let _ = require_session(&state.store, session_id).await?;
    let messages = spawn_store(state.store.clone(), move |s| s.list_messages(session_id)).await?;
    Ok(IpcPayload::SessionMessages {
        session_id,
        messages,
    })
}

async fn handle_create_checkpoint(
    state: &Arc<DaemonState>,
    session_id: SessionId,
    label: String,
) -> Result<IpcPayload> {
    let session = require_session(&state.store, session_id).await?;
    match session.status {
        SessionStatus::Closed => {
            return Err(CorvusError::PolicyDenied(format!(
                "No se puede crear checkpoint en la sesión cerrada '{session_id}'"
            )));
        }
        SessionStatus::Busy => {
            return Err(CorvusError::PolicyDenied(format!(
                "La sesión '{session_id}' está ocupada ejecutando otro turno"
            )));
        }
        SessionStatus::Active | SessionStatus::Error => {}
    }

    let trimmed = label.trim();
    let clean_label = if trimmed.is_empty() {
        "manual".to_string()
    } else {
        trimmed.chars().take(64).collect()
    };

    let cp =
        CheckpointManager::create_checkpoint_async(session.worktree_path, session_id, clean_label)
            .await?;

    let cp_store = cp.clone();
    let ev = AgentEventEnvelope::new(
        session_id,
        AgentEvent::CheckpointCreated {
            checkpoint_id: cp.id.clone(),
            label: cp.label.clone(),
            tree_hash: cp.tree_hash.clone(),
        },
    );
    spawn_store(state.store.clone(), move |s| {
        s.save_checkpoint(&cp_store)?;
        s.append_event(&ev)?;
        Ok(())
    })
    .await?;

    Ok(IpcPayload::CheckpointCreated(Box::new(cp)))
}

async fn handle_list_checkpoints(
    state: &Arc<DaemonState>,
    session_id: SessionId,
) -> Result<IpcPayload> {
    let session = require_session(&state.store, session_id).await?;
    if !session.worktree_path.exists() {
        let saved =
            spawn_store(state.store.clone(), move |s| s.list_checkpoints(session_id)).await?;
        return Ok(IpcPayload::Checkpoints(saved));
    }

    match CheckpointManager::list_checkpoints_async(session.worktree_path, session_id).await {
        Ok(checkpoints) => Ok(IpcPayload::Checkpoints(checkpoints)),
        Err(_) => {
            let saved =
                spawn_store(state.store.clone(), move |s| s.list_checkpoints(session_id)).await?;
            Ok(IpcPayload::Checkpoints(saved))
        }
    }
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

    let rollback_ctx = format!("rollback checkpoint={} session={session_id}", rolled.id);
    spawn_system1(Arc::clone(&state.system1), move |system1| {
        system1.record_rollback_feedback(&rollback_ctx)
    })
    .await?;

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

struct MemoryAddArgs {
    repo_path: Option<PathBuf>,
    global: bool,
    view: GraphView,
    layer: MemoryLayer,
    title: String,
    short_summary: String,
    body: String,
    tags: Vec<String>,
}

async fn insert_memory_node(
    state: &Arc<DaemonState>,
    args: MemoryAddArgs,
) -> Result<MemoryNodeSummary> {
    if !args.global && args.repo_path.is_none() {
        return Err(CorvusError::Config(
            "MemoryAdd requiere `repo_path` cuando `global = false`".to_string(),
        ));
    }

    let node = spawn_graph(Arc::clone(&state.graph), move |graph| {
        let scope = if args.global {
            MemoryScope::Global
        } else {
            let repo = args.repo_path.as_deref().ok_or_else(|| {
                CorvusError::Config(
                    "MemoryAdd requiere `repo_path` cuando `global = false`".to_string(),
                )
            })?;
            MemoryScope::Project(ProjectId::from_repo_path(repo))
        };

        graph.add_node(NewNodeInput {
            scope,
            view: args.view,
            layer: args.layer,
            title: args.title,
            short_summary: args.short_summary,
            body: args.body,
            tags: args.tags,
            confidence: 1.0,
            source_session_id: None,
        })
    })
    .await?;

    Ok(node.to_summary(1.0))
}

async fn handle_memory_add(state: &Arc<DaemonState>, args: MemoryAddArgs) -> Result<IpcPayload> {
    let node = insert_memory_node(state, args).await?;
    Ok(IpcPayload::MemoryAdded { node })
}

struct MemoryCorrectArgs {
    repo_path: PathBuf,
    target_node_id: String,
    new_title: String,
    new_summary: String,
    new_body: String,
    reason: String,
}

async fn handle_memory_correct(
    state: &Arc<DaemonState>,
    args: MemoryCorrectArgs,
) -> Result<IpcPayload> {
    let (new_node, superseded_id, proposal_id) =
        spawn_graph(Arc::clone(&state.graph), move |graph| {
            let project_id = ProjectId::from_repo_path(&args.repo_path);
            let (new_node, superseded_id) = graph.record_correction(
                project_id,
                &args.target_node_id,
                &args.new_title,
                &args.new_summary,
                &args.new_body,
                &args.reason,
            )?;
            let proposal_id = graph
                .list_inbox(Some(InboxProposalStatus::Pending))?
                .into_iter()
                .find(|p| p.source_node_id.as_deref() == Some(new_node.id.as_str()))
                .map(|p| p.id);
            Ok((new_node, superseded_id, proposal_id))
        })
        .await?;

    record_remote_alert_best_effort(
        state,
        RemoteAlertSeverity::Info,
        format!("Corrección de memoria: {}", new_node.title),
        new_node.short_summary.clone(),
        proposal_id,
    )
    .await;

    Ok(IpcPayload::MemoryCorrected {
        new_node: new_node.to_summary(1.0),
        superseded_id,
    })
}

async fn handle_memory_query(
    state: &Arc<DaemonState>,
    repo_path: PathBuf,
    query: String,
    views: Vec<GraphView>,
    max_nodes: Option<usize>,
    include_global: bool,
) -> Result<IpcPayload> {
    let graph = Arc::clone(&state.graph);
    let system1 = Arc::clone(&state.system1);
    tokio::task::spawn_blocking(move || {
        let project_id = ProjectId::from_repo_path(&repo_path);
        let (routed_views, effective_max) = if views.is_empty() {
            let routing = system1.route_memory_views(&query, CapabilityProfile::LocalMedium)?;
            (routing.views, max_nodes.unwrap_or(routing.max_nodes))
        } else {
            (views, max_nodes.unwrap_or(0))
        };

        let nodes = graph.retrieve_with_views(
            project_id,
            &query,
            routed_views.clone(),
            effective_max,
            include_global,
        )?;
        Ok(IpcPayload::MemoryQueryResult {
            nodes,
            routed_views,
        })
    })
    .await
    .map_err(|e| {
        CorvusError::Storage(format!(
            "Error en tarea bloqueante de consulta de memoria: {e}"
        ))
    })?
}

async fn handle_memory_stats(
    state: &Arc<DaemonState>,
    repo_path: Option<PathBuf>,
) -> Result<IpcPayload> {
    let stats = spawn_graph(Arc::clone(&state.graph), move |graph| {
        let pid = repo_path.as_deref().map(ProjectId::from_repo_path);
        graph.stats(pid)
    })
    .await?;
    Ok(IpcPayload::MemoryStats(stats))
}

async fn decide_inbox_with_session(
    state: &Arc<DaemonState>,
    proposal_id: String,
    approve: bool,
    note: Option<String>,
) -> Result<(
    InboxProposal,
    Option<Box<MemoryNodeSummary>>,
    SystemOneMetrics,
    Option<SessionId>,
)> {
    let graph = Arc::clone(&state.graph);
    let system1 = Arc::clone(&state.system1);
    let skills = Arc::clone(&state.skills);

    let (proposal, promoted_node, system1_metrics, source_session_id) =
        tokio::task::spawn_blocking(move || -> Result<_> {
            let existing = graph.store().get_proposal(&proposal_id)?.ok_or_else(|| {
                CorvusError::NotFound(format!("Propuesta de Inbox '{proposal_id}' no encontrada"))
            })?;

            if existing.status != InboxProposalStatus::Pending {
                return Err(CorvusError::Config(format!(
                    "La propuesta '{proposal_id}' ya fue decidida con estado {}",
                    existing.status
                )));
            }

            if existing.kind == InboxProposalKind::CandidateSkill
                && let Some(source_id) = existing.source_node_id.as_deref()
                && let Some(skill_name) = source_id.strip_prefix("skill:")
            {
                let _ = skills.decide_skill(skill_name, approve)?;
            }

            let (proposal, promoted) =
                graph.decide_inbox_proposal(&proposal_id, approve, note.as_deref())?;
            let system1_metrics = system1.record_inbox_feedback(
                proposal.kind,
                &proposal.title,
                &proposal.sanitized_summary,
                approve,
            )?;
            let source_session_id = match proposal.source_node_id.as_deref() {
                Some(node_id) => graph
                    .store()
                    .get_node(node_id)?
                    .and_then(|node| node.source_session_id),
                None => None,
            };
            let promoted_summary = promoted.map(|node| Box::new(node.to_summary(1.0)));
            Ok((
                proposal,
                promoted_summary,
                system1_metrics,
                source_session_id,
            ))
        })
        .await
        .map_err(|e| {
            CorvusError::Storage(format!("Error en tarea bloqueante de decisión Inbox: {e}"))
        })??;

    if let Some(sid) = source_session_id {
        let accuracy_pct = (system1_metrics.accuracy * 100.0).round().clamp(0.0, 100.0) as u8;
        let decided_env = AgentEventEnvelope::new(
            sid,
            AgentEvent::InboxProposalDecided {
                proposal_id: proposal.id.clone(),
                approved: approve,
            },
        );
        let trained_env = AgentEventEnvelope::new(
            sid,
            AgentEvent::SystemOneTrained {
                labeled_examples: system1_metrics.labeled_examples,
                accuracy_pct,
            },
        );
        spawn_store(state.store.clone(), move |s| {
            s.append_event(&decided_env)?;
            s.append_event(&trained_env)?;
            Ok(())
        })
        .await?;
    }

    Ok((proposal, promoted_node, system1_metrics, source_session_id))
}

async fn handle_inbox_decide(
    state: &Arc<DaemonState>,
    proposal_id: String,
    approve: bool,
    note: Option<String>,
) -> Result<IpcPayload> {
    let (proposal, promoted_node, system1_metrics, _) =
        decide_inbox_with_session(state, proposal_id, approve, note).await?;

    Ok(IpcPayload::InboxDecided {
        proposal: Box::new(proposal),
        promoted_node,
        system1_metrics,
    })
}

async fn handle_skill_install_local(
    state: &Arc<DaemonState>,
    source_dir: PathBuf,
) -> Result<IpcPayload> {
    let skills = Arc::clone(&state.skills);
    let record = tokio::task::spawn_blocking(move || skills.install_local(&source_dir))
        .await
        .map_err(|e| {
            CorvusError::Storage(format!(
                "Error en tarea bloqueante de instalación local de skill: {e}"
            ))
        })??;

    propose_skill_record(state, record).await
}

async fn handle_skill_download(
    state: &Arc<DaemonState>,
    url: String,
    expected_sha256: String,
    allow_hosts: Vec<String>,
) -> Result<IpcPayload> {
    let allow_loopback_http = allow_hosts
        .iter()
        .any(|h| matches!(h.trim(), "127.0.0.1" | "localhost" | "::1"));
    let policy = SkillSourcePolicy {
        allowed_hosts: allow_hosts,
        allow_loopback_http,
    };

    let record = state
        .skills
        .download_pinned(&url, &expected_sha256, &policy)
        .await?;
    propose_skill_record(state, record).await
}

async fn handle_skill_decide(
    state: &Arc<DaemonState>,
    name: String,
    approve: bool,
    note: Option<String>,
) -> Result<IpcPayload> {
    let skills = Arc::clone(&state.skills);
    let graph = Arc::clone(&state.graph);
    let system1 = Arc::clone(&state.system1);

    let (record, system1_metrics) = tokio::task::spawn_blocking(move || -> Result<_> {
        let record = skills.decide_skill(&name, approve)?;
        let source_tag = format!("skill:{name}");
        let pending = graph.list_inbox(Some(InboxProposalStatus::Pending))?;
        let matching_id = pending
            .into_iter()
            .find(|p| {
                p.kind == InboxProposalKind::CandidateSkill
                    && p.source_node_id.as_deref() == Some(source_tag.as_str())
            })
            .map(|p| p.id);

        let metrics = if let Some(proposal_id) = matching_id {
            let (decided, _) =
                graph.decide_inbox_proposal(&proposal_id, approve, note.as_deref())?;
            Some(system1.record_inbox_feedback(
                decided.kind,
                &decided.title,
                &decided.sanitized_summary,
                approve,
            )?)
        } else {
            None
        };

        Ok((record, metrics))
    })
    .await
    .map_err(|e| {
        CorvusError::Storage(format!(
            "Error en tarea bloqueante de decisión de skill: {e}"
        ))
    })??;

    Ok(IpcPayload::SkillDecided {
        skill: Box::new(record),
        system1_metrics,
    })
}

async fn execute_skill_impl(
    state: &Arc<DaemonState>,
    name: String,
    input: String,
    session_id: Option<SessionId>,
) -> Result<SkillExecOutput> {
    let worktree_path = match session_id {
        Some(sid) => Some(require_session(&state.store, sid).await?.worktree_path),
        None => None,
    };

    let out = state
        .skills
        .execute_skill(
            &name,
            &input,
            worktree_path.as_deref(),
            Some(state.sandbox.as_ref() as &dyn SandboxProvider),
        )
        .await?;

    if let Some(sid) = session_id {
        let ev = AgentEventEnvelope::new(
            sid,
            AgentEvent::SkillExecuted {
                name: out.skill_name.clone(),
                mode: out.mode,
                success: out.exit_code == 0,
            },
        );
        spawn_store(state.store.clone(), move |s| s.append_event(&ev)).await?;
    }

    Ok(out)
}

async fn handle_skill_draft_from_graph(
    state: &Arc<DaemonState>,
    repo_path: PathBuf,
    skill_name: String,
    query: String,
) -> Result<IpcPayload> {
    let skills = Arc::clone(&state.skills);
    let graph = Arc::clone(&state.graph);

    let record = tokio::task::spawn_blocking(move || {
        let project_id = ProjectId::from_repo_path(&repo_path);
        skills.draft_from_graph(&graph, project_id, &skill_name, &query)
    })
    .await
    .map_err(|e| {
        CorvusError::Storage(format!(
            "Error en tarea bloqueante generando borrador de skill: {e}"
        ))
    })??;

    propose_skill_record(state, record).await
}

async fn propose_skill_record(state: &Arc<DaemonState>, record: SkillRecord) -> Result<IpcPayload> {
    let skills = Arc::clone(&state.skills);
    let graph = Arc::clone(&state.graph);
    let system1 = Arc::clone(&state.system1);
    let rec_for_prop = record.clone();

    let proposal_id = tokio::task::spawn_blocking(move || {
        skills.propose_in_graph(&graph, &system1, &rec_for_prop)
    })
    .await
    .map_err(|e| {
        CorvusError::Storage(format!(
            "Error en tarea bloqueante proponiendo skill en Inbox: {e}"
        ))
    })??;

    if let Some(ref pid) = proposal_id {
        let severity = if record.scan_report.risk_score >= 60 {
            RemoteAlertSeverity::Critical
        } else if record.scan_report.risk_score >= 25 {
            RemoteAlertSeverity::Warning
        } else {
            RemoteAlertSeverity::Info
        };
        record_remote_alert_best_effort(
            state,
            severity,
            format!(
                "Skill en cuarentena: {} v{}",
                record.manifest.name, record.manifest.version
            ),
            format!(
                "Veredicto {} (risk_score={}): {}",
                record.scan_report.verdict,
                record.scan_report.risk_score,
                record.manifest.description
            ),
            Some(pid.clone()),
        )
        .await;
    }

    Ok(IpcPayload::SkillInstalled {
        skill: Box::new(record),
        proposal_id,
    })
}

async fn handle_byoa_run(
    state: &Arc<DaemonState>,
    session_id: SessionId,
    preset: ByoaPreset,
    prompt: String,
    timeout_secs: Option<u64>,
) -> Result<IpcPayload> {
    if prompt.trim().is_empty() {
        return Err(CorvusError::Config(
            "El prompt enviado al agente BYOA no puede estar vacío".to_string(),
        ));
    }

    let session = spawn_store(state.store.clone(), move |s| {
        s.try_mark_session_busy(session_id)
    })
    .await?;
    let guard = BusySessionGuard::new(state.store.clone(), session_id);

    let outcome = run_byoa_on_session(state, &session, preset, prompt, timeout_secs).await;
    match outcome {
        Ok(result) => {
            guard.finish(SessionStatus::Active).await?;
            Ok(IpcPayload::ByoaCompleted(Box::new(result)))
        }
        Err(err) => {
            let _ = guard.finish(SessionStatus::Error).await;
            Err(err)
        }
    }
}

async fn run_byoa_on_session(
    state: &Arc<DaemonState>,
    session: &SessionSummary,
    preset: ByoaPreset,
    prompt: String,
    timeout_secs: Option<u64>,
) -> Result<corvus_core::ByoaRunResult> {
    let policy = load_project_policy(&session.repo_path).await?;
    let mut backend = ByoaAgentBackend::new(preset)
        .with_vault(Arc::clone(&state.vault))
        .with_mcp_socket(state.socket_path.clone());
    if let Some(secs) = timeout_secs {
        backend = backend.with_timeout_secs(secs);
    }

    let req = AgentRunRequest {
        session_id: session.session_id,
        worktree_path: session.worktree_path.clone(),
        model: session.model.clone(),
        profile: session.profile,
        prompt,
        network: session.network_policy.clone(),
        circuit_breaker: policy.circuit_breaker,
    };

    let result = backend.run_byoa(&req).await?;
    let ev = AgentEventEnvelope::new(
        session.session_id,
        AgentEvent::ByoaExecuted {
            preset: result.preset.clone(),
            exit_code: result.exit_code,
            duration_ms: result.duration_ms,
        },
    );
    spawn_store(state.store.clone(), move |s| s.append_event(&ev)).await?;

    Ok(result)
}

async fn handle_fan_out_run(state: &Arc<DaemonState>, spec: Box<FanOutSpec>) -> Result<IpcPayload> {
    let memory_snippets = if spec.prompt.trim().is_empty() || spec.candidates.is_empty() {
        Vec::new()
    } else {
        let profile = if spec
            .candidates
            .iter()
            .all(|c| !c.profile.summary_only_memory())
        {
            CapabilityProfile::Frontier
        } else {
            CapabilityProfile::LocalCompact
        };
        retrieve_context_snippets(state, &spec.repo_path, &spec.prompt, profile, false)
            .await?
            .snippets
    };

    let report = FanOutRunner::run(
        *spec,
        Arc::clone(&state.llm_provider),
        Arc::clone(&state.sandbox) as Arc<dyn SandboxProvider>,
        Arc::clone(&state.vault),
        memory_snippets,
    )
    .await?;

    Ok(IpcPayload::FanOutCompleted(Box::new(report)))
}

async fn handle_dag_run(
    state: &Arc<DaemonState>,
    session_id: SessionId,
    pipeline_toml: String,
) -> Result<IpcPayload> {
    let spec = DagPipelineSpec::from_toml_str(&pipeline_toml)?;
    DagEngine::topological_order(&spec)?;

    let session = spawn_store(state.store.clone(), move |s| {
        s.try_mark_session_busy(session_id)
    })
    .await?;
    let guard = BusySessionGuard::new(state.store.clone(), session_id);

    let outcome = run_dag_on_session(state, &session, &spec).await;
    match outcome {
        Ok(report) => {
            guard.finish(SessionStatus::Active).await?;
            Ok(IpcPayload::DagCompleted(Box::new(report)))
        }
        Err(err) => {
            let _ = guard.finish(SessionStatus::Error).await;
            Err(err)
        }
    }
}

async fn run_dag_on_session(
    state: &Arc<DaemonState>,
    session: &SessionSummary,
    spec: &DagPipelineSpec,
) -> Result<corvus_core::DagRunReport> {
    let query = spec.description.as_deref().unwrap_or(&spec.name);
    let ctx =
        retrieve_context_snippets(state, &session.repo_path, query, session.profile, true).await?;
    let (event_tx, forwarder) = spawn_event_forwarder(state.store.clone(), session.session_id);

    let report = DagEngine::run(
        spec,
        session.session_id,
        &session.worktree_path,
        Arc::clone(&state.llm_provider),
        Arc::clone(&state.sandbox) as Arc<dyn SandboxProvider>,
        Arc::clone(&state.skills),
        &session.model,
        session.profile,
        session.network_policy.clone(),
        &ctx.snippets,
        Some(&event_tx),
    )
    .await;

    drop(event_tx);
    let _ = forwarder.await;
    report
}

async fn handle_diff_annotate(
    state: &Arc<DaemonState>,
    session_id: SessionId,
    file_path: String,
    line: u32,
    comment: String,
) -> Result<IpcPayload> {
    let _ = require_session(&state.store, session_id).await?;
    let clean_file = file_path.trim().to_string();
    if clean_file.is_empty() {
        return Err(CorvusError::Config(
            "La ruta de archivo de la anotación no puede estar vacía".to_string(),
        ));
    }
    if line < 1 {
        return Err(CorvusError::Config(
            "El número de línea de la anotación debe ser >= 1".to_string(),
        ));
    }
    let clean_comment = comment.trim().to_string();
    if clean_comment.is_empty() {
        return Err(CorvusError::Config(
            "El comentario de la anotación no puede estar vacío".to_string(),
        ));
    }

    let ann = DiffAnnotation {
        id: uuid::Uuid::new_v4().to_string(),
        session_id,
        file_path: clean_file.clone(),
        line,
        comment: clean_comment,
        resolved: false,
        created_at: Utc::now(),
    };

    let ann_for_store = ann.clone();
    spawn_store(state.store.clone(), move |s| {
        s.insert_diff_annotation(&ann_for_store)?;
        s.append_event(&AgentEventEnvelope::new(
            session_id,
            AgentEvent::DiffAnnotated {
                file_path: clean_file,
                line,
            },
        ))?;
        Ok(())
    })
    .await?;

    Ok(IpcPayload::DiffAnnotationAdded(Box::new(ann)))
}

async fn handle_diff_annotations_list(
    state: &Arc<DaemonState>,
    session_id: SessionId,
    unresolved_only: bool,
) -> Result<IpcPayload> {
    let _ = require_session(&state.store, session_id).await?;
    let list = spawn_store(state.store.clone(), move |s| {
        s.list_diff_annotations(session_id, unresolved_only)
    })
    .await?;
    Ok(IpcPayload::DiffAnnotations(list))
}

async fn handle_diff_review_send(
    state: &Arc<DaemonState>,
    session_id: SessionId,
) -> Result<IpcPayload> {
    let _ = require_session(&state.store, session_id).await?;
    let pending = spawn_store(state.store.clone(), move |s| {
        s.list_diff_annotations(session_id, true)
    })
    .await?;

    if pending.is_empty() {
        return Err(CorvusError::Config(
            "No hay anotaciones pendientes sobre el diff para enviar revisión".to_string(),
        ));
    }

    let review_prompt = format_review_prompt(&pending);
    let ids: Vec<String> = pending.into_iter().map(|ann| ann.id).collect();

    let session = spawn_store(state.store.clone(), move |s| {
        s.try_mark_session_busy(session_id)
    })
    .await?;
    let guard = BusySessionGuard::new(state.store.clone(), session_id);

    let outcome =
        run_prompt_on_session(state, &session, review_prompt, Vec::new(), None, None, None).await;
    match outcome {
        Ok(IpcPayload::PromptCompleted { response, diff, .. }) => {
            let resolved_res = spawn_store(state.store.clone(), move |s| {
                s.mark_diff_annotations_resolved(session_id, &ids)
            })
            .await;
            match resolved_res {
                Ok(annotations_resolved) => {
                    guard.finish(SessionStatus::Active).await?;
                    Ok(IpcPayload::DiffReviewCompleted {
                        session_id,
                        annotations_resolved,
                        response,
                        diff: Box::new(diff),
                    })
                }
                Err(err) => {
                    let _ = guard.finish(SessionStatus::Error).await;
                    Err(err)
                }
            }
        }
        Ok(_) => {
            let _ = guard.finish(SessionStatus::Error).await;
            Err(CorvusError::Storage(
                "Respuesta interna inesperada al ejecutar revisión de diff".to_string(),
            ))
        }
        Err(err) => {
            let _ = guard.finish(SessionStatus::Error).await;
            Err(err)
        }
    }
}

struct DaemonMcpBackend(Arc<DaemonState>);

#[async_trait]
impl McpBackend for DaemonMcpBackend {
    async fn memory_query(
        &self,
        repo_path: PathBuf,
        query: String,
        max_nodes: usize,
    ) -> Result<Vec<MemoryNodeSummary>> {
        let graph = Arc::clone(&self.0.graph);
        let system1 = Arc::clone(&self.0.system1);
        tokio::task::spawn_blocking(move || {
            let project_id = ProjectId::from_repo_path(&repo_path);
            let routing = system1.route_memory_views(&query, CapabilityProfile::LocalMedium)?;
            let effective_max = if max_nodes == 0 {
                routing.max_nodes
            } else {
                max_nodes
            };
            graph.retrieve_with_views(project_id, &query, routing.views, effective_max, true)
        })
        .await
        .map_err(|e| {
            CorvusError::Storage(format!(
                "Error en tarea bloqueante de consulta MCP de memoria: {e}"
            ))
        })?
    }

    async fn memory_add(
        &self,
        repo_path: Option<PathBuf>,
        global: bool,
        title: String,
        summary: String,
        body: String,
    ) -> Result<MemoryNodeSummary> {
        insert_memory_node(
            &self.0,
            MemoryAddArgs {
                repo_path,
                global,
                view: GraphView::Semantic,
                layer: MemoryLayer::Semantic,
                title,
                short_summary: summary,
                body,
                tags: vec!["mcp".to_string()],
            },
        )
        .await
    }

    async fn skill_list(&self) -> Result<Vec<SkillRecord>> {
        spawn_skills(Arc::clone(&self.0.skills), |skills| {
            skills.list_records(None)
        })
        .await
    }

    async fn skill_run(
        &self,
        name: String,
        input: String,
        session_id: Option<SessionId>,
    ) -> Result<SkillExecOutput> {
        execute_skill_impl(&self.0, name, input, session_id).await
    }

    async fn diff_get(&self, session_id: SessionId) -> Result<DiffSummary> {
        let session = require_session(&self.0.store, session_id).await?;
        WorktreeManager::diff_async(session.worktree_path).await
    }

    async fn checkpoint_create(
        &self,
        session_id: SessionId,
        label: String,
    ) -> Result<CheckpointInfo> {
        let session = require_session(&self.0.store, session_id).await?;
        if session.status == SessionStatus::Closed {
            return Err(CorvusError::PolicyDenied(format!(
                "No se puede crear checkpoint sobre la sesión cerrada '{session_id}'"
            )));
        }

        let cp =
            CheckpointManager::create_checkpoint_async(session.worktree_path, session_id, label)
                .await?;
        let cp_for_store = cp.clone();
        spawn_store(self.0.store.clone(), move |s| {
            s.save_checkpoint(&cp_for_store)?;
            s.append_event(&AgentEventEnvelope::new(
                session_id,
                AgentEvent::CheckpointCreated {
                    checkpoint_id: cp_for_store.id,
                    label: cp_for_store.label,
                    tree_hash: cp_for_store.tree_hash,
                },
            ))?;
            Ok(())
        })
        .await?;
        Ok(cp)
    }

    async fn memory_stats(&self, repo_path: Option<PathBuf>) -> Result<GraphStats> {
        spawn_graph(Arc::clone(&self.0.graph), move |graph| {
            let pid = repo_path.as_deref().map(ProjectId::from_repo_path);
            graph.stats(pid)
        })
        .await
    }
}

/// Adaptador que conecta los comandos remotos E2EE del gateway con el runtime del daemon.
pub struct DaemonRemoteHandler(pub Arc<DaemonState>);

#[async_trait]
impl RemoteActionHandler for DaemonRemoteHandler {
    async fn list_pending_inbox(&self) -> Result<Vec<RemoteInboxItem>> {
        spawn_graph(Arc::clone(&self.0.graph), |graph| {
            let proposals = graph.list_inbox(Some(InboxProposalStatus::Pending))?;
            Ok(proposals
                .into_iter()
                .map(|p| RemoteInboxItem {
                    id: p.id,
                    kind: p.kind,
                    title: p.title,
                    sanitized_summary: p.sanitized_summary,
                    recommended_action: p.recommended_action,
                    confidence_pct: (p.confidence * 100.0).round().clamp(0.0, 100.0) as u8,
                    status: p.status,
                })
                .collect())
        })
        .await
    }

    async fn decide_inbox(
        &self,
        device_id: &str,
        proposal_id: String,
        approve: bool,
        note: Option<String>,
    ) -> Result<(String, bool, String)> {
        let (proposal, _, _, source_session_id) =
            decide_inbox_with_session(&self.0, proposal_id, approve, note).await?;

        if let Some(sid) = source_session_id {
            let remote_env = AgentEventEnvelope::new(
                sid,
                AgentEvent::RemoteInboxDecided {
                    device_id: device_id.to_string(),
                    proposal_id: proposal.id.clone(),
                    approved: approve,
                },
            );
            spawn_store(self.0.store.clone(), move |s| s.append_event(&remote_env)).await?;
        }

        Ok((proposal.id, approve, proposal.status.to_string()))
    }
}

async fn handle_design_inspect(
    state: &Arc<DaemonState>,
    cdp_ws_url: String,
    selector: String,
    session_id: Option<SessionId>,
    instruction: Option<String>,
) -> Result<IpcPayload> {
    let has_instruction = instruction.as_deref().is_some_and(|s| !s.trim().is_empty());
    if has_instruction && session_id.is_none() {
        return Err(CorvusError::Config(
            "Se requiere session_id para enviar --instruction de Design Mode al agente".to_string(),
        ));
    }

    if let Some(sid) = session_id {
        let _ = require_session(&state.store, sid).await?;
    }

    let snapshot = CdpClient::inspect_selector(&cdp_ws_url, &selector, false).await?;

    let mut prompt_response = None;
    if let Some(sid) = session_id {
        let ev = AgentEventEnvelope::new(
            sid,
            AgentEvent::DesignContextCaptured {
                selector: snapshot.selector.clone(),
                page_url: snapshot.page_url.clone(),
            },
        );
        spawn_store(state.store.clone(), move |s| s.append_event(&ev)).await?;

        if let Some(instr) = instruction
            && !instr.trim().is_empty()
        {
            let prompt = format_design_prompt(&snapshot, &instr);
            if let IpcPayload::PromptCompleted { response, .. } =
                handle_send_prompt(state, sid, prompt).await?
            {
                prompt_response = Some(response);
            }
        }
    }

    Ok(IpcPayload::DesignInspected {
        snapshot: Box::new(snapshot),
        prompt_response,
    })
}

async fn record_remote_alert_best_effort(
    state: &Arc<DaemonState>,
    severity: RemoteAlertSeverity,
    title: String,
    summary: String,
    proposal_id: Option<String>,
) {
    if let Err(err) = spawn_remote(Arc::clone(&state.remote), move |remote| {
        remote.record_alert(severity, title, summary, proposal_id)
    })
    .await
    {
        warn!(error = %err, "No se pudo registrar alerta remota E2EE best-effort");
    }
}

struct RetrievedContext {
    project_id: ProjectId,
    views: Vec<GraphView>,
    nodes_count: usize,
    used_summaries_only: bool,
    snippets: Vec<String>,
}

async fn retrieve_context_snippets(
    state: &Arc<DaemonState>,
    repo_path: &Path,
    query: &str,
    profile: CapabilityProfile,
    include_prompt_skills: bool,
) -> Result<RetrievedContext> {
    let repo_path_owned = repo_path.to_path_buf();
    let query_owned = query.to_string();
    let system1 = Arc::clone(&state.system1);
    let graph = Arc::clone(&state.graph);
    let skills = Arc::clone(&state.skills);

    let (project_id, routing, retrieved, prompt_skills) =
        tokio::task::spawn_blocking(move || -> Result<_> {
            let project_id = ProjectId::from_repo_path(&repo_path_owned);
            let routing = system1.route_memory_views(&query_owned, profile)?;
            let retrieved = graph.retrieve_with_views(
                project_id,
                &query_owned,
                routing.views.clone(),
                routing.max_nodes,
                true,
            )?;
            let prompt_skills = if include_prompt_skills {
                skills.active_prompt_skills_summary()?
            } else {
                Vec::new()
            };
            Ok((project_id, routing, retrieved, prompt_skills))
        })
        .await
        .map_err(|e| {
            CorvusError::Storage(format!(
                "Error en tarea bloqueante de recuperación de contexto: {e}"
            ))
        })??;

    let used_summaries_only = profile.summary_only_memory();
    let mut snippets: Vec<String> = retrieved
        .iter()
        .map(|node| {
            if used_summaries_only {
                format!("[{}] {}: {}", node.view, node.title, node.short_summary)
            } else {
                let body = node.body.as_deref().unwrap_or("").trim();
                if body.is_empty() {
                    format!("[{}] {}: {}", node.view, node.title, node.short_summary)
                } else {
                    format!(
                        "[{}] {}: {}\n{}",
                        node.view, node.title, node.short_summary, body
                    )
                }
            }
        })
        .collect();

    for (skill_name, summary) in prompt_skills {
        snippets.push(format!("[SKILL ACTIVA: {skill_name}] {summary}"));
    }

    Ok(RetrievedContext {
        project_id,
        views: routing.views,
        nodes_count: retrieved.len(),
        used_summaries_only,
        snippets,
    })
}

fn spawn_event_forwarder(
    store: EventStore,
    session_id: SessionId,
) -> (mpsc::Sender<AgentEvent>, tokio::task::JoinHandle<()>) {
    let (event_tx, mut event_rx) = mpsc::channel::<AgentEvent>(128);
    let forwarder = tokio::spawn(async move {
        while let Some(ev) = event_rx.recv().await {
            let env = AgentEventEnvelope::new(session_id, ev);
            if let Err(err) = spawn_store(store.clone(), move |s| s.append_event(&env)).await {
                warn!(%session_id, "No se pudo persistir evento en tiempo real: {err}");
            }
        }
    });
    (event_tx, forwarder)
}

async fn spawn_skills<F, T>(skills: Arc<LocalSkillRegistry>, f: F) -> Result<T>
where
    F: FnOnce(&LocalSkillRegistry) -> Result<T> + Send + 'static,
    T: Send + 'static,
{
    tokio::task::spawn_blocking(move || f(&skills))
        .await
        .map_err(|e| {
            CorvusError::Storage(format!(
                "Error en tarea bloqueante de LocalSkillRegistry: {e}"
            ))
        })?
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

async fn spawn_graph<F, T>(graph: Arc<ContextGraph>, f: F) -> Result<T>
where
    F: FnOnce(&ContextGraph) -> Result<T> + Send + 'static,
    T: Send + 'static,
{
    tokio::task::spawn_blocking(move || f(&graph))
        .await
        .map_err(|e| {
            CorvusError::Storage(format!("Error en tarea bloqueante de ContextGraph: {e}"))
        })?
}

async fn spawn_system1<F, T>(system1: Arc<LocalSystemOne>, f: F) -> Result<T>
where
    F: FnOnce(&LocalSystemOne) -> Result<T> + Send + 'static,
    T: Send + 'static,
{
    tokio::task::spawn_blocking(move || f(&system1))
        .await
        .map_err(|e| {
            CorvusError::Storage(format!("Error en tarea bloqueante de System-One: {e}"))
        })?
}

async fn spawn_remote<F, T>(remote: Arc<RemoteManager>, f: F) -> Result<T>
where
    F: FnOnce(&RemoteManager) -> Result<T> + Send + 'static,
    T: Send + 'static,
{
    tokio::task::spawn_blocking(move || f(&remote))
        .await
        .map_err(|e| {
            CorvusError::Storage(format!("Error en tarea bloqueante de RemoteManager: {e}"))
        })?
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
    use std::collections::VecDeque;
    use std::process::Command;
    use std::sync::Mutex;

    use corvus_core::{
        CompiledLlmRequest, LlmResponse, LlmUsage, ModelInfo, ResourceLimits, SandboxExecOutput,
        SandboxExecRequest,
    };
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

    struct SessionMockLlm {
        responses: Mutex<VecDeque<Result<LlmResponse>>>,
        recorded: Mutex<Vec<CompiledLlmRequest>>,
    }

    impl SessionMockLlm {
        fn new(responses: Vec<Result<LlmResponse>>) -> Self {
            Self {
                responses: Mutex::new(VecDeque::from(responses)),
                recorded: Mutex::new(Vec::new()),
            }
        }

        fn recorded(&self) -> Vec<CompiledLlmRequest> {
            self.recorded.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl LlmProvider for SessionMockLlm {
        async fn chat(&self, req: CompiledLlmRequest) -> Result<LlmResponse> {
            self.recorded.lock().unwrap().push(req);
            self.responses
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| Err(CorvusError::Llm("Sin respuestas mock".to_string())))
        }

        async fn list_models(&self) -> Result<Vec<ModelInfo>> {
            Ok(vec![])
        }

        fn provider_name(&self) -> &'static str {
            "session-mock"
        }
    }

    #[tokio::test]
    async fn new_with_vault_opens_sibling_dbs_and_memory_add_validates_repo_path() {
        let tmp = TempDir::new().unwrap();
        let db_path = tmp.path().join("data/corvusd.db");
        let vault_path = tmp.path().join("obsidian-vault");
        let state = Arc::new(
            DaemonState::new_with_vault(
                &db_path,
                &vault_path,
                tmp.path().join("corvusd.sock"),
                "http://127.0.0.1:11434",
            )
            .unwrap(),
        );

        assert!(tmp.path().join("data/graph.db").exists());
        assert!(tmp.path().join("data/system1.db").exists());
        assert_eq!(state.graph().vault_root(), vault_path.as_path());

        let err_resp = handle_request(
            &state,
            IpcRequest::MemoryAdd {
                repo_path: None,
                global: false,
                view: GraphView::Semantic,
                layer: MemoryLayer::Semantic,
                title: "Sin repo".to_string(),
                short_summary: "Debe fallar".to_string(),
                body: String::new(),
                tags: vec![],
            },
        )
        .await;
        assert!(matches!(
            err_resp,
            IpcResponse::Err { code, .. } if code == "config_error"
        ));
    }

    #[tokio::test]
    async fn frontier_injects_full_memory_body_and_rollback_records_system1_feedback() {
        let tmp = TempDir::new().unwrap();
        let repo = init_repo();
        let db_path = tmp.path().join("data/corvusd.db");
        let vault_path = tmp.path().join("vault");
        let mock = Arc::new(SessionMockLlm::new(vec![Ok(LlmResponse {
            content: "Respuesta con memoria completa.".to_string(),
            thinking: None,
            tool_calls: vec![],
            usage: LlmUsage {
                prompt_tokens: 30,
                completion_tokens: 10,
                total_tokens: 40,
            },
            raw_finish_reason: Some("stop".to_string()),
        })]));

        let state = Arc::new(
            DaemonState::with_vault_and_provider(
                &db_path,
                &vault_path,
                tmp.path().join("corvusd.sock"),
                "http://127.0.0.1:11434",
                mock.clone(),
            )
            .unwrap(),
        );

        let add_resp = handle_request(
            &state,
            IpcRequest::MemoryAdd {
                repo_path: Some(repo.path().to_path_buf()),
                global: false,
                view: GraphView::Semantic,
                layer: MemoryLayer::Semantic,
                title: "Diseño modular".to_string(),
                short_summary: "Separar puertos y adaptadores".to_string(),
                body: "DETALLE_FRONTIER_COMPLETO: Mantener traits en corvus-core.".to_string(),
                tags: vec!["arquitectura".to_string()],
            },
        )
        .await;
        assert!(matches!(add_resp, IpcResponse::Ok { .. }));

        let session = match handle_request(
            &state,
            IpcRequest::CreateSession {
                repo_path: repo.path().to_path_buf(),
                branch_name: None,
                model: "frontier-test".to_string(),
                profile: CapabilityProfile::Frontier,
                network_policy: NetworkPolicy::DenyAll,
            },
        )
        .await
        {
            IpcResponse::Ok {
                payload: IpcPayload::SessionCreated(s),
            } => s,
            other => panic!("esperaba SessionCreated, obtenido: {other:?}"),
        };

        let prompt_resp = handle_request(
            &state,
            IpcRequest::SendPrompt {
                session_id: session.session_id,
                prompt: "¿Cómo organizamos el diseño modular?".to_string(),
            },
        )
        .await;
        assert!(matches!(
            prompt_resp,
            IpcResponse::Ok {
                payload: IpcPayload::PromptCompleted { .. }
            }
        ));

        let recorded = mock.recorded();
        assert_eq!(recorded.len(), 1);
        let sys_msg = &recorded[0].messages[0].content;
        assert!(sys_msg.contains("DETALLE_FRONTIER_COMPLETO"));

        let events = match handle_request(
            &state,
            IpcRequest::GetEvents {
                session_id: session.session_id,
                limit: None,
            },
        )
        .await
        {
            IpcResponse::Ok {
                payload: IpcPayload::Events(ev),
            } => ev,
            other => panic!("esperaba Events, obtenido: {other:?}"),
        };
        assert!(events.iter().any(|e| matches!(
            e.event,
            AgentEvent::MemoryRetrieved {
                nodes_count,
                used_summaries_only: false,
                ..
            } if nodes_count >= 1
        )));

        let before_metrics = state.system1().metrics().unwrap();
        let rb_resp = handle_request(
            &state,
            IpcRequest::Rollback {
                session_id: session.session_id,
                checkpoint_id: corvus_core::CheckpointId::new("0001-init"),
            },
        )
        .await;
        assert!(matches!(
            rb_resp,
            IpcResponse::Ok {
                payload: IpcPayload::RolledBack { .. }
            }
        ));
        let after_metrics = state.system1().metrics().unwrap();
        assert_eq!(
            after_metrics.labeled_examples,
            before_metrics.labeled_examples + 1
        );
    }

    #[tokio::test]
    async fn send_prompt_advanced_filters_and_blocks_disabled_tools_and_forwards_images() {
        let tmp = TempDir::new().unwrap();
        let repo = init_repo();
        let db_path = tmp.path().join("data/corvusd.db");
        let vault_path = tmp.path().join("vault");
        let mock = Arc::new(SessionMockLlm::new(vec![
            Ok(LlmResponse {
                content: r#"<tool_call>{"name": "write_file", "arguments": {"path": "x.txt", "content": "nope"}}</tool_call>"#.to_string(),
                thinking: Some("Analizando petición con imagen".to_string()),
                tool_calls: vec![],
                usage: LlmUsage {
                    prompt_tokens: 20,
                    completion_tokens: 10,
                    total_tokens: 30,
                },
                raw_finish_reason: None,
            }),
            Ok(LlmResponse {
                content: "Solo respondí en modo lectura.".to_string(),
                thinking: None,
                tool_calls: vec![],
                usage: LlmUsage {
                    prompt_tokens: 25,
                    completion_tokens: 10,
                    total_tokens: 35,
                },
                raw_finish_reason: Some("stop".to_string()),
            }),
        ]));

        let state = Arc::new(
            DaemonState::with_vault_and_provider(
                &db_path,
                &vault_path,
                tmp.path().join("corvusd.sock"),
                "http://127.0.0.1:11434",
                mock.clone(),
            )
            .unwrap(),
        );

        let session = match handle_request(
            &state,
            IpcRequest::CreateSession {
                repo_path: repo.path().to_path_buf(),
                branch_name: None,
                model: "gemma4:e4b-it-qat".to_string(),
                profile: CapabilityProfile::Frontier,
                network_policy: NetworkPolicy::DenyAll,
            },
        )
        .await
        {
            IpcResponse::Ok {
                payload: IpcPayload::SessionCreated(s),
            } => s,
            other => panic!("esperaba SessionCreated, obtenido: {other:?}"),
        };

        let resp = handle_request(
            &state,
            IpcRequest::SendPromptAdvanced {
                session_id: session.session_id,
                prompt: "Inspecciona sin escribir".to_string(),
                images: vec!["QUJD".to_string()],
                enabled_tools: Some(vec!["read_file".to_string()]),
                system_override: Some("Eres revisor de solo lectura.".to_string()),
                model_override: None,
            },
        )
        .await;
        assert!(matches!(
            resp,
            IpcResponse::Ok {
                payload: IpcPayload::PromptCompleted { ref response, .. }
            } if response == "Solo respondí en modo lectura."
        ));

        let recorded = mock.recorded();
        assert_eq!(recorded[0].tools.len(), 1);
        assert_eq!(recorded[0].tools[0].name, "read_file");
        assert!(
            recorded[0].messages[0]
                .content
                .contains("revisor de solo lectura")
        );
        assert_eq!(recorded[0].messages[1].images, vec!["QUJD".to_string()]);

        let events = match handle_request(
            &state,
            IpcRequest::GetEvents {
                session_id: session.session_id,
                limit: None,
            },
        )
        .await
        {
            IpcResponse::Ok {
                payload: IpcPayload::Events(ev),
            } => ev,
            other => panic!("esperaba Events, obtenido: {other:?}"),
        };
        assert!(events.iter().any(|e| matches!(
            &e.event,
            AgentEvent::ToolCallBlocked { tool_name, reason }
                if tool_name == "write_file" && reason.contains("desactivada")
        )));
        assert!(events.iter().any(|e| matches!(
            &e.event,
            AgentEvent::AgentThinking { content, .. } if content.contains("Analizando petición con imagen")
        )));
    }

    #[test]
    fn compose_effective_system_rules_declares_disabled_and_empty_tool_constraints() {
        let empty = std::collections::HashSet::new();
        let no_tools_rules = compose_effective_system_rules(None, &[], Some(&empty));
        assert!(no_tools_rules.contains("Regla de veracidad"));
        assert!(no_tools_rules.contains("NO tienes herramientas habilitadas"));

        let ro_set: std::collections::HashSet<String> =
            ["read_file".to_string(), "list_files".to_string()]
                .into_iter()
                .collect();
        let active_ro: Vec<_> = default_tools()
            .into_iter()
            .filter(|t| ro_set.contains(&t.name))
            .collect();
        let filtered_rules =
            compose_effective_system_rules(Some("Regla personalizada."), &active_ro, Some(&ro_set));
        assert!(filtered_rules.starts_with("Regla personalizada."));
        assert!(filtered_rules.contains("permitidas: [read_file, list_files]"));
        assert!(filtered_rules.contains("DESACTIVADAS (prohibidas):"));
        assert!(filtered_rules.contains("write_file"));
        assert!(filtered_rules.contains("run_in_sandbox"));

        let all_tools = default_tools();
        let unrestricted_rules = compose_effective_system_rules(None, &all_tools, None);
        assert!(unrestricted_rules.contains(DEFAULT_SYSTEM_RULES));
        assert!(unrestricted_rules.contains("Regla de veracidad"));
        assert!(!unrestricted_rules.contains("DESACTIVADAS"));
    }

    #[tokio::test]
    async fn accounts_ipc_masks_secrets_and_never_exposes_raw_tokens() {
        let tmp = TempDir::new().unwrap();
        let db_path = tmp.path().join("data/corvusd.db");
        let vault_path = tmp.path().join("vault");
        let mock = Arc::new(SessionMockLlm::new(vec![]));
        let state = Arc::new(
            DaemonState::with_vault_and_provider(
                &db_path,
                &vault_path,
                tmp.path().join("corvusd.sock"),
                "http://127.0.0.1:11434",
                mock,
            )
            .unwrap(),
        );

        let raw_secret = "sk-ant-api03-SUPERSECRETO-PRIVADO-99887766";
        let updated = match handle_request(
            &state,
            IpcRequest::AccountUpsert {
                input: Box::new(corvus_core::ProviderAccountInput {
                    id: "anthropic".to_string(),
                    label: "Claude Pro OAuth".to_string(),
                    provider: corvus_core::ProviderKind::Anthropic,
                    auth_mode: corvus_core::AuthMode::OAuthToken,
                    base_url: "https://api.anthropic.com".to_string(),
                    default_model: "claude-sonnet-4-5".to_string(),
                    models: vec!["claude-sonnet-4-5".to_string()],
                    secret_token: Some(raw_secret.to_string()),
                    account_hint: Some("Cuenta principal".to_string()),
                    oauth_client_id: None,
                    set_active: false,
                }),
            },
        )
        .await
        {
            IpcResponse::Ok {
                payload: IpcPayload::AccountUpdated(acc),
            } => acc,
            other => panic!("esperaba AccountUpdated, obtenido: {other:?}"),
        };
        assert!(updated.connected);
        let masked = updated.masked_credential.as_deref().unwrap_or_default();
        assert!(!masked.contains("SUPERSECRETO"));
        assert!(masked.ends_with("7766"));

        let list_resp = handle_request(&state, IpcRequest::AccountsList).await;
        let list_json = serde_json::to_string(&list_resp).unwrap();
        assert!(!list_json.contains(raw_secret));
        assert!(!list_json.contains("SUPERSECRETO"));

        match handle_request(
            &state,
            IpcRequest::AccountSetActive {
                account_id: "anthropic".to_string(),
            },
        )
        .await
        {
            IpcResponse::Ok {
                payload: IpcPayload::AccountUpdated(acc),
            } => assert!(acc.is_active),
            other => panic!("esperaba AccountUpdated activo, obtenido: {other:?}"),
        }
    }

    #[tokio::test]
    async fn extensions_ipc_custom_sandbox_tool_and_mcp_import_execute_safely() {
        let tmp = TempDir::new().unwrap();
        let repo = init_repo();
        let db_path = tmp.path().join("data/corvusd.db");
        let vault_path = tmp.path().join("vault");
        let mock = Arc::new(SessionMockLlm::new(vec![
            Ok(LlmResponse {
                content: r#"<tool_call>{"name": "write_marker", "arguments": {"msg": "hola_ext"}}</tool_call>"#.to_string(),
                thinking: Some("Probando herramienta personalizada en sandbox".to_string()),
                tool_calls: vec![],
                usage: LlmUsage {
                    prompt_tokens: 18,
                    completion_tokens: 12,
                    total_tokens: 30,
                },
                raw_finish_reason: None,
            }),
            Ok(LlmResponse {
                content: "Marcador creado por extensión sandbox.".to_string(),
                thinking: None,
                tool_calls: vec![],
                usage: LlmUsage {
                    prompt_tokens: 24,
                    completion_tokens: 10,
                    total_tokens: 34,
                },
                raw_finish_reason: Some("stop".to_string()),
            }),
        ]));

        let state = Arc::new(
            DaemonState::with_vault_and_provider(
                &db_path,
                &vault_path,
                tmp.path().join("corvusd.sock"),
                "http://127.0.0.1:11434",
                mock.clone(),
            )
            .unwrap(),
        );

        // No debe permitir sobrescribir una herramienta reservada del núcleo.
        let bad_resp = handle_request(
            &state,
            IpcRequest::CustomToolUpsert {
                tool: Box::new(corvus_core::CustomToolConfig {
                    id: String::new(),
                    name: "read_file".to_string(),
                    description: "Intento inválido".to_string(),
                    parameters_schema: serde_json::json!({"type": "object"}),
                    enabled: true,
                    kind: corvus_core::CustomToolKind::SandboxCommand {
                        command: "/bin/echo".to_string(),
                        args_template: vec!["hi".to_string()],
                    },
                }),
            },
        )
        .await;
        assert!(matches!(bad_resp, IpcResponse::Err { .. }));

        let custom_resp = handle_request(
            &state,
            IpcRequest::CustomToolUpsert {
                tool: Box::new(corvus_core::CustomToolConfig {
                    id: String::new(),
                    name: "write_marker".to_string(),
                    description: "Escribe marker.txt en el worktree dentro de bwrap".to_string(),
                    parameters_schema: serde_json::json!({
                        "type": "object",
                        "properties": { "msg": { "type": "string" } },
                        "required": ["msg"]
                    }),
                    enabled: true,
                    kind: corvus_core::CustomToolKind::SandboxCommand {
                        command: "/usr/bin/python3".to_string(),
                        args_template: vec![
                            "-c".to_string(),
                            "import pathlib, sys; pathlib.Path('marker.txt').write_text(sys.argv[1])"
                                .to_string(),
                            "{{msg}}".to_string(),
                        ],
                    },
                }),
            },
        )
        .await;
        assert!(matches!(
            custom_resp,
            IpcResponse::Ok {
                payload: IpcPayload::CustomToolUpdated(_)
            }
        ));

        let imported = handle_request(
            &state,
            IpcRequest::McpImportJson {
                raw_json: r#"{"mcpServers":{"docs":{"command":"echo","args":["ready"]}}}"#
                    .to_string(),
            },
        )
        .await;
        assert!(matches!(
            imported,
            IpcResponse::Ok {
                payload: IpcPayload::McpImported { count: 1, .. }
            }
        ));

        let session = match handle_request(
            &state,
            IpcRequest::CreateSession {
                repo_path: repo.path().to_path_buf(),
                branch_name: None,
                model: "gemma4:e4b-it-qat".to_string(),
                profile: CapabilityProfile::LocalCompact,
                network_policy: NetworkPolicy::DenyAll,
            },
        )
        .await
        {
            IpcResponse::Ok {
                payload: IpcPayload::SessionCreated(s),
            } => s,
            other => panic!("esperaba SessionCreated, obtenido: {other:?}"),
        };

        let prompt_resp = handle_request(
            &state,
            IpcRequest::SendPromptAdvanced {
                session_id: session.session_id,
                prompt: "Ejecuta write_marker con hola_ext".to_string(),
                images: vec![],
                enabled_tools: None,
                system_override: None,
                model_override: Some("custom/gemma4:e4b".to_string()),
            },
        )
        .await;
        assert!(matches!(
            prompt_resp,
            IpcResponse::Ok {
                payload: IpcPayload::PromptCompleted { .. }
            }
        ));

        let marker = std::fs::read_to_string(session.worktree_path.join("marker.txt")).unwrap();
        assert_eq!(marker, "hola_ext");
        assert!(
            mock.recorded()[0]
                .tools
                .iter()
                .any(|t| t.name == "write_marker")
        );
    }

    #[tokio::test]
    async fn session_http_endpoint_enforces_network_policy_end_to_end() {
        let tmp = TempDir::new().unwrap();
        let repo = init_repo();
        let db_path = tmp.path().join("data/corvusd.db");
        let vault_path = tmp.path().join("vault");

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 2048];
            let _ = stream.read(&mut buf).await.unwrap();
            let body = "session-http-ok";
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes()).await;
        });

        let mock = Arc::new(SessionMockLlm::new(vec![
            Ok(LlmResponse {
                content: r#"<tool_call>{"name": "ping_api", "arguments": {"id": "1"}}</tool_call>"#
                    .to_string(),
                thinking: None,
                tool_calls: vec![],
                usage: LlmUsage {
                    prompt_tokens: 10,
                    completion_tokens: 10,
                    total_tokens: 20,
                },
                raw_finish_reason: None,
            }),
            Ok(LlmResponse {
                content: "Bloqueado en DenyAll.".to_string(),
                thinking: None,
                tool_calls: vec![],
                usage: LlmUsage {
                    prompt_tokens: 10,
                    completion_tokens: 10,
                    total_tokens: 20,
                },
                raw_finish_reason: Some("stop".to_string()),
            }),
            Ok(LlmResponse {
                content: r#"<tool_call>{"name": "ping_api", "arguments": {"id": "2"}}</tool_call>"#
                    .to_string(),
                thinking: None,
                tool_calls: vec![],
                usage: LlmUsage {
                    prompt_tokens: 10,
                    completion_tokens: 10,
                    total_tokens: 20,
                },
                raw_finish_reason: None,
            }),
            Ok(LlmResponse {
                content: "Permitido en Allowlist.".to_string(),
                thinking: None,
                tool_calls: vec![],
                usage: LlmUsage {
                    prompt_tokens: 10,
                    completion_tokens: 10,
                    total_tokens: 20,
                },
                raw_finish_reason: Some("stop".to_string()),
            }),
        ]));

        let state = Arc::new(
            DaemonState::with_vault_and_provider(
                &db_path,
                &vault_path,
                tmp.path().join("corvusd.sock"),
                "http://127.0.0.1:11434",
                mock,
            )
            .unwrap(),
        );

        let upserted = handle_request(
            &state,
            IpcRequest::CustomToolUpsert {
                tool: Box::new(corvus_core::CustomToolConfig {
                    id: String::new(),
                    name: "ping_api".to_string(),
                    description: "Ping API".to_string(),
                    parameters_schema: json!({
                        "type": "object",
                        "properties": { "id": { "type": "string" } }
                    }),
                    enabled: true,
                    kind: corvus_core::CustomToolKind::HttpEndpoint {
                        method: "GET".to_string(),
                        url_template: format!("http://{addr}/ping/{{{{id}}}}"),
                        headers: std::collections::HashMap::new(),
                    },
                }),
            },
        )
        .await;
        assert!(matches!(upserted, IpcResponse::Ok { .. }));

        // 1. Sesión DenyAll bloquea ping_api.
        let s_deny = match handle_request(
            &state,
            IpcRequest::CreateSession {
                repo_path: repo.path().to_path_buf(),
                branch_name: None,
                model: "gemma4:e4b-it-qat".to_string(),
                profile: CapabilityProfile::Frontier,
                network_policy: NetworkPolicy::DenyAll,
            },
        )
        .await
        {
            IpcResponse::Ok {
                payload: IpcPayload::SessionCreated(s),
            } => s,
            other => panic!("esperaba SessionCreated, obtenido: {other:?}"),
        };
        let _ = handle_request(
            &state,
            IpcRequest::SendPrompt {
                session_id: s_deny.session_id,
                prompt: "Llama ping_api".to_string(),
            },
        )
        .await;
        let deny_events = match handle_request(
            &state,
            IpcRequest::GetEvents {
                session_id: s_deny.session_id,
                limit: None,
            },
        )
        .await
        {
            IpcResponse::Ok {
                payload: IpcPayload::Events(ev),
            } => ev,
            other => panic!("esperaba Events, obtenido: {other:?}"),
        };
        assert!(deny_events.iter().any(|e| matches!(
            &e.event,
            AgentEvent::ToolCallBlocked { tool_name, .. } if tool_name == "ping_api"
        )));

        // 2. Sesión Allowlist(["127.0.0.1"]) permite ping_api.
        let s_allow = match handle_request(
            &state,
            IpcRequest::CreateSession {
                repo_path: repo.path().to_path_buf(),
                branch_name: None,
                model: "gemma4:e4b-it-qat".to_string(),
                profile: CapabilityProfile::Frontier,
                network_policy: NetworkPolicy::Allowlist(vec!["127.0.0.1".to_string()]),
            },
        )
        .await
        {
            IpcResponse::Ok {
                payload: IpcPayload::SessionCreated(s),
            } => s,
            other => panic!("esperaba SessionCreated, obtenido: {other:?}"),
        };
        let _ = handle_request(
            &state,
            IpcRequest::SendPrompt {
                session_id: s_allow.session_id,
                prompt: "Llama ping_api".to_string(),
            },
        )
        .await;
        let allow_events = match handle_request(
            &state,
            IpcRequest::GetEvents {
                session_id: s_allow.session_id,
                limit: None,
            },
        )
        .await
        {
            IpcResponse::Ok {
                payload: IpcPayload::Events(ev),
            } => ev,
            other => panic!("esperaba Events, obtenido: {other:?}"),
        };
        assert!(allow_events.iter().any(|e| matches!(
            &e.event,
            AgentEvent::ToolCallCompleted { tool_name, success: true, .. } if tool_name == "ping_api"
        )));

        srv.await.unwrap();
    }

    #[tokio::test]
    async fn accounts_include_opencode_custom_keyless_and_openrouter_model_routing() {
        let tmp = TempDir::new().unwrap();
        let db_path = tmp.path().join("data/corvusd.db");
        let vault_path = tmp.path().join("vault");
        let mock = Arc::new(SessionMockLlm::new(vec![]));
        let state = Arc::new(
            DaemonState::with_vault_and_provider(
                &db_path,
                &vault_path,
                tmp.path().join("corvusd.sock"),
                "http://127.0.0.1:11434",
                mock,
            )
            .unwrap(),
        );

        let (accts, clis) = match handle_request(&state, IpcRequest::AccountsList).await {
            IpcResponse::Ok {
                payload:
                    IpcPayload::Accounts {
                        accounts,
                        cli_accounts,
                    },
            } => (accounts, cli_accounts),
            other => panic!("esperaba Accounts, obtenido: {other:?}"),
        };
        assert!(accts.iter().any(|a| a.id == "opencode"));
        assert!(clis.iter().any(|c| c.id == "opencode"));

        // Servidor HTTP mock para probar cuenta OpenAI-Compatible sin API key (AuthMode::None) y sin /models (fallback chat ping)
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut buf = vec![0u8; 4096];
                let n = stream.read(&mut buf).await.unwrap();
                let req_str = String::from_utf8_lossy(&buf[..n]);
                if req_str.starts_with("GET ") {
                    stream
                        .write_all(
                            b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        )
                        .await
                        .unwrap();
                } else {
                    let body = serde_json::json!({
                        "choices": [{
                            "message": { "role": "assistant", "content": "pong" },
                            "finish_reason": "stop"
                        }]
                    })
                    .to_string();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    stream.write_all(resp.as_bytes()).await.unwrap();
                }
            }
        });

        let custom_summary = match handle_request(
            &state,
            IpcRequest::AccountUpsert {
                input: Box::new(corvus_core::ProviderAccountInput {
                    id: "local_vllm".to_string(),
                    label: "vLLM Local Sin Clave".to_string(),
                    provider: corvus_core::ProviderKind::OpenAiCompatible,
                    auth_mode: corvus_core::AuthMode::None,
                    base_url: format!("http://{addr}/v1"),
                    default_model: "qwen3-coder".to_string(),
                    models: vec!["qwen3-coder".to_string()],
                    secret_token: None,
                    account_hint: None,
                    oauth_client_id: None,
                    set_active: false,
                }),
            },
        )
        .await
        {
            IpcResponse::Ok {
                payload: IpcPayload::AccountUpdated(acc),
            } => acc,
            other => panic!("esperaba AccountUpdated custom, obtenido: {other:?}"),
        };
        assert!(custom_summary.connected);

        let test_res = match handle_request(
            &state,
            IpcRequest::AccountTest {
                account_id: "local_vllm".to_string(),
            },
        )
        .await
        {
            IpcResponse::Ok {
                payload: IpcPayload::AccountTested(r),
            } => r,
            other => panic!("esperaba AccountTested custom, obtenido: {other:?}"),
        };
        assert!(test_res.ok, "Fallo inesperado en AccountTest: {test_res:?}");
        srv.await.unwrap();

        // Con OpenRouter conectado y activo, modelos con `/` y `:free` deben ir a `openrouter`, no a `anthropic` sin clave ni a `ollama`
        let _ = handle_request(
            &state,
            IpcRequest::AccountUpsert {
                input: Box::new(corvus_core::ProviderAccountInput {
                    id: "openrouter".to_string(),
                    label: "OpenRouter".to_string(),
                    provider: corvus_core::ProviderKind::OpenAiCompatible,
                    auth_mode: corvus_core::AuthMode::ApiKey,
                    base_url: "https://openrouter.ai/api/v1".to_string(),
                    default_model: "anthropic/claude-sonnet-4".to_string(),
                    models: vec![
                        "anthropic/claude-sonnet-4".to_string(),
                        "deepseek/deepseek-r1:free".to_string(),
                    ],
                    secret_token: Some("sk-or-test-key".to_string()),
                    account_hint: None,
                    oauth_client_id: None,
                    set_active: true,
                }),
            },
        )
        .await;

        assert!(
            state
                .accounts
                .read()
                .await
                .is_cloud_target_model("anthropic/claude-sonnet-4")
        );
        assert!(
            state
                .accounts
                .read()
                .await
                .is_cloud_target_model("deepseek/deepseek-r1:free")
        );
    }

    #[tokio::test]
    async fn chat_history_messages_and_manual_checkpoints_roundtrip() {
        let tmp = TempDir::new().unwrap();
        let repo = init_repo();
        let db_path = tmp.path().join("data/corvusd.db");
        let vault_path = tmp.path().join("vault");
        let mock = Arc::new(SessionMockLlm::new(vec![Ok(LlmResponse {
            content: "Historial verificado.".to_string(),
            thinking: None,
            tool_calls: vec![],
            usage: LlmUsage {
                prompt_tokens: 12,
                completion_tokens: 6,
                total_tokens: 18,
            },
            raw_finish_reason: Some("stop".to_string()),
        })]));

        let state = Arc::new(
            DaemonState::with_vault_and_provider(
                &db_path,
                &vault_path,
                tmp.path().join("corvusd.sock"),
                "http://127.0.0.1:11434",
                mock,
            )
            .unwrap(),
        );

        let session = match handle_request(
            &state,
            IpcRequest::CreateSession {
                repo_path: repo.path().to_path_buf(),
                branch_name: None,
                model: "gemma4:e4b-it-qat".to_string(),
                profile: CapabilityProfile::Frontier,
                network_policy: NetworkPolicy::DenyAll,
            },
        )
        .await
        {
            IpcResponse::Ok {
                payload: IpcPayload::SessionCreated(s),
            } => s,
            other => panic!("esperaba SessionCreated, obtenido: {other:?}"),
        };

        let _ = handle_request(
            &state,
            IpcRequest::SendPromptAdvanced {
                session_id: session.session_id,
                prompt: "Resume la arquitectura del módulo principal".to_string(),
                images: vec![],
                enabled_tools: None,
                system_override: None,
                model_override: None,
            },
        )
        .await;

        std::fs::write(session.worktree_path.join("notas.txt"), "antes de editar\n").unwrap();
        let created_cp = match handle_request(
            &state,
            IpcRequest::CreateCheckpoint {
                session_id: session.session_id,
                label: "manual-snapshot".to_string(),
            },
        )
        .await
        {
            IpcResponse::Ok {
                payload: IpcPayload::CheckpointCreated(cp),
            } => cp,
            other => panic!("esperaba CheckpointCreated, obtenido: {other:?}"),
        };
        assert_eq!(created_cp.label, "manual-snapshot");

        std::fs::write(
            session.worktree_path.join("notas.txt"),
            "cambio posterior\n",
        )
        .unwrap();
        let rb = handle_request(
            &state,
            IpcRequest::Rollback {
                session_id: session.session_id,
                checkpoint_id: created_cp.id.clone(),
            },
        )
        .await;
        assert!(matches!(
            rb,
            IpcResponse::Ok {
                payload: IpcPayload::RolledBack { .. }
            }
        ));
        assert_eq!(
            std::fs::read_to_string(session.worktree_path.join("notas.txt")).unwrap(),
            "antes de editar\n"
        );

        let history = match handle_request(&state, IpcRequest::ListChatHistory).await {
            IpcResponse::Ok {
                payload: IpcPayload::ChatHistory(list),
            } => list,
            other => panic!("esperaba ChatHistory, obtenido: {other:?}"),
        };
        assert_eq!(history.len(), 1);
        assert!(history[0].title.contains("Resume la arquitectura"));
        assert_eq!(history[0].last_message_preview, "Historial verificado.");
        assert_eq!(history[0].message_count, 2);
        assert!(history[0].checkpoint_count >= 2);

        let msgs = match handle_request(
            &state,
            IpcRequest::GetSessionMessages {
                session_id: session.session_id,
            },
        )
        .await
        {
            IpcResponse::Ok {
                payload: IpcPayload::SessionMessages { messages, .. },
            } => messages,
            other => panic!("esperaba SessionMessages, obtenido: {other:?}"),
        };
        assert_eq!(msgs.len(), 2);
        assert_eq!(msgs[0].role, corvus_core::ChatRole::User);
        assert_eq!(msgs[1].content, "Historial verificado.");
    }
}
