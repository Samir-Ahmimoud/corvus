//! Protocolo IPC JSON-lines sobre Unix Domain Socket entre `corvus` (CLI/TUI) y `corvusd`.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::traits::{GraphView, MemoryNodeSummary};
use crate::types::{
    AgentEventEnvelope, CapabilityProfile, CheckpointId, CheckpointInfo, DiffSummary, GraphStats,
    InboxProposal, InboxProposalStatus, MemoryLayer, NetworkPolicy, SecretMetadata, SessionId,
    SessionSummary, SystemOneMetrics, VaultSyncReport,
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
    ShuttingDown,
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
    if let Ok(dir) = std::env::var("XDG_DATA_HOME")
        && !dir.trim().is_empty()
    {
        return PathBuf::from(dir).join("corvus").join("corvusd.db");
    }
    if let Ok(home) = std::env::var("HOME")
        && !home.trim().is_empty()
    {
        return PathBuf::from(home)
            .join(".local/share/corvus")
            .join("corvusd.db");
    }
    default_runtime_dir().join("corvusd.db")
}

/// Ruta por defecto de la bóveda Markdown estilo Obsidian para el Context Graph.
#[must_use]
pub fn default_vault_path() -> PathBuf {
    if let Ok(dir) = std::env::var("XDG_DATA_HOME")
        && !dir.trim().is_empty()
    {
        return PathBuf::from(dir).join("corvus").join("vault");
    }
    if let Ok(home) = std::env::var("HOME")
        && !home.trim().is_empty()
    {
        return PathBuf::from(home)
            .join(".local/share/corvus")
            .join("vault");
    }
    default_runtime_dir().join("vault")
}
