//! Protocolo IPC JSON-lines sobre Unix Domain Socket entre `corvus` (CLI/TUI) y `corvusd`.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::traits::{ChatMessage, GraphView, MemoryNodeSummary, SkillStatus};
use crate::types::{
    AccountTestResult, AgentEventEnvelope, ByoaPreset, ByoaPresetInfo, ByoaRunResult,
    CapabilityProfile, CdpTargetInfo, ChatHistorySummary, CheckpointId, CheckpointInfo,
    CliAccountStatus, CustomToolConfig, DagRunReport, DesignNodeSnapshot, DiffAnnotation,
    DiffSummary, EncryptedEnvelope, ExtensionsSnapshot, ExternalCommentResult, ExternalIssue,
    ExternalProvider, FanOutReport, FanOutSpec, GraphStats, InboxProposal, InboxProposalStatus,
    McpServerConfig, MemoryLayer, NetworkPolicy, PairedDeviceInfo, ProviderAccountInput,
    ProviderAccountSummary, RemoteAlert, RemotePairingTicket, RemoteStatus, SecretMetadata,
    SessionId, SessionSummary, SkillExecOutput, SkillRecord, SystemOneMetrics, VaultSyncReport,
};

/// Peticiones que la CLI o la TUI envían al daemon `corvusd`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", content = "args", rename_all = "snake_case")]
pub enum IpcRequest {
    Ping,
    Health,
    ListSessions,
    CreateSession {
        repo_path: PathBuf,
        branch_name: Option<String>,
        model: String,
        profile: CapabilityProfile,
        network_policy: NetworkPolicy,
    },
    SendPrompt {
        session_id: SessionId,
        prompt: String,
    },
    SendPromptAdvanced {
        session_id: SessionId,
        prompt: String,
        #[serde(default)]
        images: Vec<String>,
        #[serde(default)]
        enabled_tools: Option<Vec<String>>,
        #[serde(default)]
        system_override: Option<String>,
        #[serde(default)]
        model_override: Option<String>,
    },
    GetDiff {
        session_id: SessionId,
    },
    ListCheckpoints {
        session_id: SessionId,
    },
    Rollback {
        session_id: SessionId,
        checkpoint_id: CheckpointId,
    },
    GetEvents {
        session_id: SessionId,
        limit: Option<usize>,
    },
    CloseSession {
        session_id: SessionId,
        remove_worktree: bool,
    },
    VaultSet {
        name: String,
        value: String,
        allowed_hosts: Vec<String>,
    },
    VaultList,
    MemoryAdd {
        repo_path: Option<PathBuf>,
        global: bool,
        view: GraphView,
        layer: MemoryLayer,
        title: String,
        short_summary: String,
        body: String,
        tags: Vec<String>,
    },
    MemoryCorrect {
        repo_path: PathBuf,
        target_node_id: String,
        new_title: String,
        new_summary: String,
        new_body: String,
        reason: String,
    },
    MemoryQuery {
        repo_path: PathBuf,
        query: String,
        views: Vec<GraphView>,
        max_nodes: Option<usize>,
        include_global: bool,
    },
    MemoryStats {
        repo_path: Option<PathBuf>,
    },
    MemorySyncVault,
    InboxList {
        status: Option<InboxProposalStatus>,
    },
    InboxDecide {
        proposal_id: String,
        approve: bool,
        note: Option<String>,
    },
    SystemOneStatus,
    SystemOneTrain,
    SkillList {
        status: Option<SkillStatus>,
    },
    SkillInstallLocal {
        source_dir: PathBuf,
    },
    SkillDownload {
        url: String,
        expected_sha256: String,
        allow_hosts: Vec<String>,
    },
    SkillAudit {
        name: String,
    },
    SkillDecide {
        name: String,
        approve: bool,
        note: Option<String>,
    },
    SkillRun {
        name: String,
        input: String,
        session_id: Option<SessionId>,
    },
    SkillDraftFromGraph {
        repo_path: PathBuf,
        skill_name: String,
        query: String,
    },
    ByoaPresets,
    ByoaRun {
        session_id: SessionId,
        preset: ByoaPreset,
        prompt: String,
        timeout_secs: Option<u64>,
    },
    FanOutRun {
        spec: Box<FanOutSpec>,
    },
    DagRun {
        session_id: SessionId,
        pipeline_toml: String,
    },
    DiffAnnotate {
        session_id: SessionId,
        file_path: String,
        line: u32,
        comment: String,
    },
    DiffAnnotationsList {
        session_id: SessionId,
        unresolved_only: bool,
    },
    DiffReviewSend {
        session_id: SessionId,
    },
    McpRequest {
        raw_json: String,
    },
    DesignTargets {
        cdp_http_url: String,
    },
    DesignInspect {
        cdp_ws_url: String,
        selector: String,
        session_id: Option<SessionId>,
        instruction: Option<String>,
    },
    ConnectorListIssues {
        provider: ExternalProvider,
        target: String,
        secret_name: String,
        api_base_url: Option<String>,
        limit: Option<usize>,
    },
    ConnectorFetchIssue {
        provider: ExternalProvider,
        target: String,
        issue_id: String,
        secret_name: String,
        api_base_url: Option<String>,
    },
    ConnectorComment {
        provider: ExternalProvider,
        target: String,
        issue_id: String,
        body: String,
        secret_name: String,
        api_base_url: Option<String>,
    },
    RemoteStatus,
    RemoteStartPairing {
        ttl_secs: Option<u64>,
    },
    RemoteCompletePairing {
        pairing_code: String,
        device_name: String,
        device_pubkey_b64: String,
    },
    RemoteListDevices,
    RemoteRevokeDevice {
        device_id: String,
    },
    RemoteListAlerts,
    RemoteProcessEnvelope {
        envelope: Box<EncryptedEnvelope>,
    },
    AccountsList,
    AccountUpsert {
        input: Box<ProviderAccountInput>,
    },
    AccountDelete {
        account_id: String,
    },
    AccountSetActive {
        account_id: String,
    },
    AccountTest {
        account_id: String,
    },
    AccountDetectCli,
    ExtensionsList,
    McpServerUpsert {
        server: Box<McpServerConfig>,
    },
    McpServerDelete {
        id: String,
    },
    McpServerProbe {
        id: String,
    },
    McpImportJson {
        raw_json: String,
    },
    CustomToolUpsert {
        tool: Box<CustomToolConfig>,
    },
    CustomToolDelete {
        id: String,
    },
    ListChatHistory,
    GetSessionMessages {
        session_id: SessionId,
    },
    CreateCheckpoint {
        session_id: SessionId,
        label: String,
    },
    Shutdown,
}

/// Respuesta única del daemon `corvusd` ante cualquier `IpcRequest`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum IpcResponse {
    Ok { payload: IpcPayload },
    Err { code: String, message: String },
}

impl IpcResponse {
    #[must_use]
    pub fn ok(payload: IpcPayload) -> Self {
        Self::Ok { payload }
    }

    #[must_use]
    pub fn err(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self::Err {
            code: code.into(),
            message: message.into(),
        }
    }
}

/// Estado de salud reportado por `corvusd`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HealthStatus {
    pub version: String,
    pub pid: u32,
    pub socket_path: PathBuf,
    pub git_available: bool,
    pub bwrap_available: bool,
    pub ollama_reachable: bool,
    pub active_sessions: usize,
}

/// Carga útil tipada devuelta en respuestas `IpcResponse::Ok`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "data", rename_all = "snake_case")]
pub enum IpcPayload {
    Pong,
    Health(HealthStatus),
    Sessions(Vec<SessionSummary>),
    SessionCreated(SessionSummary),
    PromptCompleted {
        session_id: SessionId,
        response: String,
        iterations: usize,
        total_tokens: usize,
        tripped_breaker: Option<String>,
        diff: DiffSummary,
    },
    Diff(DiffSummary),
    Checkpoints(Vec<CheckpointInfo>),
    RolledBack {
        session_id: SessionId,
        checkpoint_id: CheckpointId,
    },
    Events(Vec<AgentEventEnvelope>),
    SessionClosed {
        session_id: SessionId,
    },
    VaultUpdated {
        metadata: SecretMetadata,
    },
    VaultEntries(Vec<SecretMetadata>),
    MemoryAdded {
        node: MemoryNodeSummary,
    },
    MemoryCorrected {
        new_node: MemoryNodeSummary,
        superseded_id: String,
    },
    MemoryQueryResult {
        nodes: Vec<MemoryNodeSummary>,
        routed_views: Vec<GraphView>,
    },
    MemoryStats(GraphStats),
    VaultSynced(VaultSyncReport),
    InboxProposals(Vec<InboxProposal>),
    InboxDecided {
        proposal: Box<InboxProposal>,
        promoted_node: Option<Box<MemoryNodeSummary>>,
        system1_metrics: SystemOneMetrics,
    },
    SystemOneMetrics(SystemOneMetrics),
    Skills(Vec<SkillRecord>),
    SkillInstalled {
        skill: Box<SkillRecord>,
        proposal_id: Option<String>,
    },
    SkillAudited {
        skill: Box<SkillRecord>,
    },
    SkillDecided {
        skill: Box<SkillRecord>,
        system1_metrics: Option<SystemOneMetrics>,
    },
    SkillExecuted(Box<SkillExecOutput>),
    ByoaPresets(Vec<ByoaPresetInfo>),
    ByoaCompleted(Box<ByoaRunResult>),
    FanOutCompleted(Box<FanOutReport>),
    DagCompleted(Box<DagRunReport>),
    DiffAnnotationAdded(Box<DiffAnnotation>),
    DiffAnnotations(Vec<DiffAnnotation>),
    DiffReviewCompleted {
        session_id: SessionId,
        annotations_resolved: usize,
        response: String,
        diff: Box<DiffSummary>,
    },
    McpResponse {
        raw_json: Option<String>,
    },
    DesignTargets(Vec<CdpTargetInfo>),
    DesignInspected {
        snapshot: Box<DesignNodeSnapshot>,
        prompt_response: Option<String>,
    },
    ExternalIssues(Vec<ExternalIssue>),
    ExternalIssue(Box<ExternalIssue>),
    ExternalCommented(Box<ExternalCommentResult>),
    RemoteStatus(Box<RemoteStatus>),
    RemotePairingStarted(Box<RemotePairingTicket>),
    RemoteDevicePaired(Box<PairedDeviceInfo>),
    RemoteDevices(Vec<PairedDeviceInfo>),
    RemoteDeviceRevoked {
        device_id: String,
    },
    RemoteAlerts(Vec<RemoteAlert>),
    RemoteEnvelopeReply(Box<EncryptedEnvelope>),
    Accounts {
        accounts: Vec<ProviderAccountSummary>,
        cli_accounts: Vec<CliAccountStatus>,
    },
    AccountUpdated(Box<ProviderAccountSummary>),
    AccountDeleted {
        account_id: String,
    },
    AccountTested(Box<AccountTestResult>),
    CliAccounts(Vec<CliAccountStatus>),
    Extensions(Box<ExtensionsSnapshot>),
    McpServerUpdated(Box<McpServerConfig>),
    McpServerDeleted {
        id: String,
    },
    McpImported {
        count: usize,
        servers: Vec<McpServerConfig>,
    },
    CustomToolUpdated(Box<CustomToolConfig>),
    CustomToolDeleted {
        id: String,
    },
    ChatHistory(Vec<ChatHistorySummary>),
    SessionMessages {
        session_id: SessionId,
        messages: Vec<ChatMessage>,
    },
    CheckpointCreated(Box<CheckpointInfo>),
    ShuttingDown,
}

fn default_data_path(leaf: &str) -> PathBuf {
    if let Ok(dir) = std::env::var("XDG_DATA_HOME")
        && !dir.trim().is_empty()
    {
        return PathBuf::from(dir).join("corvus").join(leaf);
    }
    if let Ok(home) = std::env::var("HOME")
        && !home.trim().is_empty()
    {
        return PathBuf::from(home).join(".local/share/corvus").join(leaf);
    }
    default_runtime_dir().join(leaf)
}

/// Directorio base en tiempo de ejecución para el usuario actual.
#[must_use]
pub fn default_runtime_dir() -> PathBuf {
    if let Ok(dir) = std::env::var("XDG_RUNTIME_DIR")
        && !dir.trim().is_empty()
    {
        return PathBuf::from(dir).join("corvus");
    }
    let uid = unsafe { libc::geteuid() };
    PathBuf::from(format!("/tmp/corvus-{uid}"))
}

/// Ruta por defecto del Unix Domain Socket de `corvusd`.
#[must_use]
pub fn default_socket_path() -> PathBuf {
    default_runtime_dir().join("corvusd.sock")
}

/// Ruta por defecto de la base de datos SQLite de `corvusd`.
#[must_use]
pub fn default_db_path() -> PathBuf {
    default_data_path("corvusd.db")
}

/// Ruta por defecto de la bóveda Markdown estilo Obsidian para el Context Graph.
#[must_use]
pub fn default_vault_path() -> PathBuf {
    default_data_path("vault")
}

/// Ruta por defecto del repositorio aislado de skills Zero-Trust.
#[must_use]
pub fn default_skills_dir() -> PathBuf {
    default_data_path("skills")
}
