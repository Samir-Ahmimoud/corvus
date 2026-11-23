//! Tipos fundamentales, perfiles, políticas y eventos de `corvus`.

use std::fmt;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::error::{CorvusError, Result};
use crate::traits::{GraphView, SkillStatus};

/// Identificador único de proyecto.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ProjectId(pub Uuid);

impl ProjectId {
    #[must_use]
    pub fn new() -> Self {
        Self(Uuid::new_v4())
    }

    /// Deriva un [`ProjectId`] determinista a partir de la ruta del repositorio.
    #[must_use]
    pub fn from_repo_path(repo_path: &Path) -> Self {
        let canonical =
            std::fs::canonicalize(repo_path).unwrap_or_else(|_| repo_path.to_path_buf());
        let text = canonical.to_string_lossy();
        let hi = fnv1a_64(text.as_bytes(), 0xcbf2_9ce4_8422_2325);
        let lo = fnv1a_64(
            text.as_bytes(),
            0x8422_2325_cbf2_9ce4 ^ 0x9e37_79b9_7f4a_7c15,
        );
        let raw = ((u128::from(hi)) << 64) | u128::from(lo);
        Self(Uuid::from_u128(raw))
    }
}

fn fnv1a_64(bytes: &[u8], seed: u64) -> u64 {
    let mut hash = seed;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

impl Default for ProjectId {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Display for ProjectId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl FromStr for ProjectId {
    type Err = CorvusError;

    fn from_str(s: &str) -> Result<Self> {
        Uuid::parse_str(s)
            .map(Self)
            .map_err(|e| CorvusError::Config(format!("ProjectId inválido '{s}': {e}")))
    }
}

/// Identificador único de sesión de agente/worktree.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SessionId(pub Uuid);

impl SessionId {
    #[must_use]
    pub fn new() -> Self {
        Self(Uuid::new_v4())
    }
}

impl Default for SessionId {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Display for SessionId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl FromStr for SessionId {
    type Err = CorvusError;

    fn from_str(s: &str) -> Result<Self> {
        Uuid::parse_str(s)
            .map(Self)
            .map_err(|e| CorvusError::Config(format!("SessionId inválido '{s}': {e}")))
    }
}

/// Identificador único de tarea dentro de una sesión o DAG.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct TaskId(pub Uuid);

impl TaskId {
    #[must_use]
    pub fn new() -> Self {
        Self(Uuid::new_v4())
    }
}

impl Default for TaskId {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Display for TaskId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl FromStr for TaskId {
    type Err = CorvusError;

    fn from_str(s: &str) -> Result<Self> {
        Uuid::parse_str(s)
            .map(Self)
            .map_err(|e| CorvusError::Config(format!("TaskId inválido '{s}': {e}")))
    }
}

/// Identificador de checkpoint Git sombra (p. ej. `0001-init`).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct CheckpointId(pub String);

impl CheckpointId {
    #[must_use]
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for CheckpointId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl FromStr for CheckpointId {
    type Err = CorvusError;

    fn from_str(s: &str) -> Result<Self> {
        if s.trim().is_empty() {
            return Err(CorvusError::Config(
                "CheckpointId no puede estar vacío".to_string(),
            ));
        }
        Ok(Self(s.to_string()))
    }
}

/// Información sobre un Git worktree aislado asignado a una sesión.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorktreeInfo {
    pub session_id: SessionId,
    pub repo_path: PathBuf,
    pub worktree_path: PathBuf,
    pub branch_name: String,
    pub base_commit: String,
}

/// Metadatos de un checkpoint sombra (sin ensuciar el `git log` de la rama).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckpointInfo {
    pub id: CheckpointId,
    pub session_id: SessionId,
    pub seq: u64,
    pub label: String,
    pub tree_hash: String,
    pub commit_hash: String,
    pub ref_name: String,
    pub created_at: DateTime<Utc>,
}

/// Estado de un archivo modificado dentro de un worktree.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileChangeStatus {
    Modified,
    Added,
    Deleted,
    Renamed,
    Untracked,
}

/// Estadísticas de cambio por archivo en un diff.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileDiffStat {
    pub path: String,
    pub status: FileChangeStatus,
    pub additions: usize,
    pub deletions: usize,
}

/// Resumen completo del diff de un worktree.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct DiffSummary {
    pub files: Vec<FileDiffStat>,
    pub total_additions: usize,
    pub total_deletions: usize,
    pub unified_patch: String,
}

/// Perfil de capacidades del modelo para el Compilador de Contexto (D-09).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CapabilityProfile {
    /// Modelos locales compactos (4B–14B cuantizados, ventana reducida).
    #[default]
    LocalCompact,
    /// Modelos locales medianos (14B–32B o contextos medianos).
    LocalMedium,
    /// Modelos frontier con ventanas amplias y tool-calling nativo robusto.
    Frontier,
}

impl FromStr for CapabilityProfile {
    type Err = CorvusError;

    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "local-compact" | "local_compact" | "compact" => Ok(Self::LocalCompact),
            "local-medium" | "local_medium" | "medium" => Ok(Self::LocalMedium),
            "frontier" | "cloud" | "large" => Ok(Self::Frontier),
            _ => Err(CorvusError::Config(format!(
                "CapabilityProfile desconocido '{s}'. Usa: local-compact, local-medium o frontier"
            ))),
        }
    }
}

impl fmt::Display for CapabilityProfile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::LocalCompact => write!(f, "local-compact"),
            Self::LocalMedium => write!(f, "local-medium"),
            Self::Frontier => write!(f, "frontier"),
        }
    }
}

/// Parámetros efectivos derivados de un `CapabilityProfile`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfileCapabilities {
    pub effective_context_tokens: usize,
    pub max_tools_exposed: usize,
    pub prefer_native_tool_calling: bool,
    pub summary_only_memory: bool,
}

impl CapabilityProfile {
    /// Devuelve los parámetros concretos de compilación para este perfil.
    #[must_use]
    pub const fn capabilities(self) -> ProfileCapabilities {
        match self {
            Self::LocalCompact => ProfileCapabilities {
                effective_context_tokens: 8192,
                max_tools_exposed: 5,
                prefer_native_tool_calling: false,
                summary_only_memory: true,
            },
            Self::LocalMedium => ProfileCapabilities {
                effective_context_tokens: 16_384,
                max_tools_exposed: 12,
                prefer_native_tool_calling: true,
                summary_only_memory: true,
            },
            Self::Frontier => ProfileCapabilities {
                effective_context_tokens: 65_536,
                max_tools_exposed: 64,
                prefer_native_tool_calling: true,
                summary_only_memory: false,
            },
        }
    }

    #[must_use]
    pub const fn effective_context_tokens(self) -> usize {
        self.capabilities().effective_context_tokens
    }

    #[must_use]
    pub const fn max_tools_exposed(self) -> usize {
        self.capabilities().max_tools_exposed
    }

    #[must_use]
    pub const fn prefer_native_tool_calling(self) -> bool {
        self.capabilities().prefer_native_tool_calling
    }

    #[must_use]
    pub const fn summary_only_memory(self) -> bool {
        self.capabilities().summary_only_memory
    }
}

/// Límites duros para cortar bucles o consumo excesivo de recursos.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CircuitBreakerConfig {
    pub max_iterations: usize,
    pub max_total_tokens: usize,
    pub max_wall_time_secs: u64,
    pub max_repeated_errors: usize,
}

impl Default for CircuitBreakerConfig {
    fn default() -> Self {
        Self {
            max_iterations: 16,
            max_total_tokens: 64_000,
            max_wall_time_secs: 300,
            max_repeated_errors: 3,
        }
    }
}

/// Política de red aplicable dentro del sandbox (D-14).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(tag = "mode", content = "hosts", rename_all = "snake_case")]
pub enum NetworkPolicy {
    /// Sin acceso a red (`--unshare-net` en Linux).
    #[default]
    DenyAll,
    /// Solo tráfico HTTP/HTTPS proxy hacia dominios en lista blanca.
    Allowlist(Vec<String>),
}

/// Límites de recursos para ejecuciones dentro del sandbox.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ResourceLimits {
    pub timeout_secs: u64,
    pub max_output_bytes: usize,
    pub max_memory_mb: u64,
}

impl Default for ResourceLimits {
    fn default() -> Self {
        Self {
            timeout_secs: 60,
            max_output_bytes: 256 * 1024,
            max_memory_mb: 1024,
        }
    }
}

/// Configuración de sandbox para una ejecución o sesión.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct SandboxPolicy {
    pub network: NetworkPolicy,
    pub limits: ResourceLimits,
    pub read_only_paths: Vec<PathBuf>,
    pub writable_paths: Vec<PathBuf>,
}

/// Política completa de proyecto cargada desde `.corvus-policy.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ProjectPolicy {
    pub sandbox: SandboxPolicy,
    pub circuit_breaker: CircuitBreakerConfig,
    pub allowed_secret_names: Vec<String>,
}

impl ProjectPolicy {
    /// Deserializa una política de proyecto desde una cadena TOML.
    pub fn from_toml_str(input: &str) -> Result<Self> {
        toml::from_str(input)
            .map_err(|e| CorvusError::Config(format!("Error parseando .corvus-policy.toml: {e}")))
    }
}

/// Estado del ciclo de vida de una sesión.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionStatus {
    Active,
    Busy,
    Closed,
    Error,
}

/// Resumen ligero de una sesión para listar en CLI/TUI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSummary {
    pub session_id: SessionId,
    pub repo_path: PathBuf,
    pub worktree_path: PathBuf,
    pub branch_name: String,
    pub model: String,
    pub profile: CapabilityProfile,
    pub network_policy: NetworkPolicy,
    pub status: SessionStatus,
    pub created_at: DateTime<Utc>,
}

/// Metadatos no sensibles de un secreto almacenado en la bóveda secretless.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SecretMetadata {
    pub name: String,
    pub placeholder: String,
    pub allowed_hosts: Vec<String>,
}

/// Envoltorio persistible con identificador y marca temporal para cada evento del bus.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentEventEnvelope {
    pub id: Uuid,
    pub session_id: SessionId,
    pub timestamp: DateTime<Utc>,
    pub event: AgentEvent,
}

impl AgentEventEnvelope {
    #[must_use]
    pub fn new(session_id: SessionId, event: AgentEvent) -> Self {
        Self {
            id: Uuid::new_v4(),
            session_id,
            timestamp: Utc::now(),
            event,
        }
    }
}

/// Eventos del motor de orquestación y ejecución (Event Log inmutable).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub enum AgentEvent {
    SessionCreated {
        repo_path: PathBuf,
        model: String,
        profile: CapabilityProfile,
    },
    WorktreePrepared {
        worktree_path: PathBuf,
        branch_name: String,
    },
    CheckpointCreated {
        checkpoint_id: CheckpointId,
        label: String,
        tree_hash: String,
    },
    PromptSubmitted {
        prompt: String,
    },
    LlmTurnStarted {
        iteration: usize,
        model: String,
        estimated_tokens: usize,
    },
    AgentThinking {
        iteration: usize,
        content: String,
    },
    ToolCallRequested {
        tool_name: String,
        arguments_preview: String,
    },
    ToolCallCompleted {
        tool_name: String,
        success: bool,
        output_preview: String,
    },
    ToolCallBlocked {
        tool_name: String,
        reason: String,
    },
    AssistantMessage {
        content: String,
        tokens_used: usize,
    },
    DiffUpdated {
        files_changed: usize,
        total_additions: usize,
        total_deletions: usize,
    },
    CheckpointRolledBack {
        checkpoint_id: CheckpointId,
    },
    CircuitBreakerTriggered {
        reason: String,
    },
    SessionFinished {
        status: SessionStatus,
    },
    ErrorOccurred {
        message: String,
    },
    MemoryRetrieved {
        nodes_count: usize,
        views: Vec<GraphView>,
        used_summaries_only: bool,
    },
    MemoryRecorded {
        node_id: String,
        layer: MemoryLayer,
        is_global: bool,
    },
    InboxProposalCreated {
        proposal_id: String,
        kind: InboxProposalKind,
        title: String,
    },
    InboxProposalDecided {
        proposal_id: String,
        approved: bool,
    },
    SystemOneTrained {
        labeled_examples: usize,
        accuracy_pct: u8,
    },
    SkillQuarantined {
        name: String,
        version: String,
        risk_score: u8,
    },
    SkillStatusChanged {
        name: String,
        status: SkillStatus,
    },
    SkillExecuted {
        name: String,
        mode: SkillExecutionMode,
        success: bool,
    },
    ByoaExecuted {
        preset: String,
        exit_code: i32,
        duration_ms: u64,
    },
    FanOutCompleted {
        run_id: String,
        candidates: usize,
        winner: Option<String>,
    },
    DagStepFinished {
        pipeline: String,
        step_id: String,
        status: DagStepStatus,
    },
    DiffAnnotated {
        file_path: String,
        line: u32,
    },
    DesignContextCaptured {
        selector: String,
        page_url: String,
    },
    ExternalIssueImported {
        provider: ExternalProvider,
        issue_ref: String,
    },
    RemoteInboxDecided {
        device_id: String,
        proposal_id: String,
        approved: bool,
    },
}

/// Capa cognitiva de un nodo en el Context Graph (Hito 2, D-10).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryLayer {
    Episodic,
    Semantic,
    Procedural,
}

impl fmt::Display for MemoryLayer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Episodic => write!(f, "episodic"),
            Self::Semantic => write!(f, "semantic"),
            Self::Procedural => write!(f, "procedural"),
        }
    }
}

impl FromStr for MemoryLayer {
    type Err = CorvusError;

    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "episodic" => Ok(Self::Episodic),
            "semantic" => Ok(Self::Semantic),
            "procedural" => Ok(Self::Procedural),
            _ => Err(CorvusError::Config(format!(
                "MemoryLayer desconocido '{s}'. Usa: episodic, semantic o procedural"
            ))),
        }
    }
}

/// Estado del ciclo de vida de un nodo en el Context Graph (Hito 2, D-10/D-13).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryStatus {
    Active,
    Candidate,
    Superseded,
    Rejected,
}

impl fmt::Display for MemoryStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Active => write!(f, "active"),
            Self::Candidate => write!(f, "candidate"),
            Self::Superseded => write!(f, "superseded"),
            Self::Rejected => write!(f, "rejected"),
        }
    }
}

impl FromStr for MemoryStatus {
    type Err = CorvusError;

    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "active" => Ok(Self::Active),
            "candidate" => Ok(Self::Candidate),
            "superseded" => Ok(Self::Superseded),
            "rejected" => Ok(Self::Rejected),
            _ => Err(CorvusError::Config(format!(
                "MemoryStatus desconocido '{s}'"
            ))),
        }
    }
}

/// Tipo de relación dirigida entre dos nodos del Context Graph (Hito 2, D-10).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EdgeRelation {
    Causes,
    Invalidates,
    Supersedes,
    Prefers,
    UsesSkill,
    RelatesTo,
    DerivedFrom,
    Contradicts,
}

impl fmt::Display for EdgeRelation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Causes => write!(f, "causes"),
            Self::Invalidates => write!(f, "invalidates"),
            Self::Supersedes => write!(f, "supersedes"),
            Self::Prefers => write!(f, "prefers"),
            Self::UsesSkill => write!(f, "uses_skill"),
            Self::RelatesTo => write!(f, "relates_to"),
            Self::DerivedFrom => write!(f, "derived_from"),
            Self::Contradicts => write!(f, "contradicts"),
        }
    }
}

impl FromStr for EdgeRelation {
    type Err = CorvusError;

    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "causes" => Ok(Self::Causes),
            "invalidates" => Ok(Self::Invalidates),
            "supersedes" => Ok(Self::Supersedes),
            "prefers" => Ok(Self::Prefers),
            "uses_skill" => Ok(Self::UsesSkill),
            "relates_to" => Ok(Self::RelatesTo),
            "derived_from" => Ok(Self::DerivedFrom),
            "contradicts" => Ok(Self::Contradicts),
            _ => Err(CorvusError::Config(format!(
                "EdgeRelation desconocida '{s}'"
            ))),
        }
    }
}

/// Categoría de propuesta en el Inbox de aprendizaje (Hito 2, D-13).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InboxProposalKind {
    PromoteToGlobal,
    MemoryCorrection,
    CandidateRule,
    CandidateSkill,
    CandidateAgent,
}

impl fmt::Display for InboxProposalKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::PromoteToGlobal => write!(f, "promote_to_global"),
            Self::MemoryCorrection => write!(f, "memory_correction"),
            Self::CandidateRule => write!(f, "candidate_rule"),
            Self::CandidateSkill => write!(f, "candidate_skill"),
            Self::CandidateAgent => write!(f, "candidate_agent"),
        }
    }
}

impl FromStr for InboxProposalKind {
    type Err = CorvusError;

    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "promote_to_global" => Ok(Self::PromoteToGlobal),
            "memory_correction" => Ok(Self::MemoryCorrection),
            "candidate_rule" => Ok(Self::CandidateRule),
            "candidate_skill" => Ok(Self::CandidateSkill),
            "candidate_agent" => Ok(Self::CandidateAgent),
            _ => Err(CorvusError::Config(format!(
                "InboxProposalKind desconocido '{s}'"
            ))),
        }
    }
}

/// Estado de decisión humana sobre una propuesta del Inbox (Hito 2, D-13).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InboxProposalStatus {
    Pending,
    Approved,
    Rejected,
}

impl fmt::Display for InboxProposalStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Pending => write!(f, "pending"),
            Self::Approved => write!(f, "approved"),
            Self::Rejected => write!(f, "rejected"),
        }
    }
}

impl FromStr for InboxProposalStatus {
    type Err = CorvusError;

    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "pending" => Ok(Self::Pending),
            "approved" => Ok(Self::Approved),
            "rejected" => Ok(Self::Rejected),
            _ => Err(CorvusError::Config(format!(
                "InboxProposalStatus desconocido '{s}'"
            ))),
        }
    }
}

/// Propuesta sanitizada pendiente de aprobación con 1 tecla en el Inbox (D-12/D-13).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InboxProposal {
    pub id: String,
    pub kind: InboxProposalKind,
    pub project_id: Option<ProjectId>,
    pub source_node_id: Option<String>,
    pub title: String,
    pub sanitized_summary: String,
    pub sanitized_body: String,
    pub rationale: String,
    pub recommended_action: String,
    pub confidence: f32,
    pub status: InboxProposalStatus,
    pub created_at: DateTime<Utc>,
    pub decided_at: Option<DateTime<Utc>>,
}

/// Métricas calibradas del plano System-One local entrenable (D-11).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SystemOneMetrics {
    pub total_decisions: usize,
    pub labeled_examples: usize,
    pub accuracy: f32,
    pub brier_score: f32,
    pub model_version: u64,
    pub last_trained_at: Option<DateTime<Utc>>,
}

/// Estadísticas agregadas del Context Graph y bóveda Obsidian (D-10/D-12).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GraphStats {
    pub total_nodes: usize,
    pub active_nodes: usize,
    pub superseded_nodes: usize,
    pub total_edges: usize,
    pub project_nodes: usize,
    pub global_nodes: usize,
    pub pending_inbox: usize,
    pub vault_path: PathBuf,
}

/// Resultado de sincronizar bidireccionalmente el grafo con la bóveda Obsidian.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VaultSyncReport {
    pub exported_files: usize,
    pub imported_updates: usize,
    pub vault_path: PathBuf,
}

// --- Contratos Hito 3: Skills Zero-Trust, BYOA, Fan-Out, DAG y Diff Annotations ---

/// Modo de ejecución permitido para una skill (Hito 3, D-15).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SkillExecutionMode {
    #[default]
    PromptOnly,
    Wasm,
    SandboxCommand,
}

impl fmt::Display for SkillExecutionMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::PromptOnly => write!(f, "prompt_only"),
            Self::Wasm => write!(f, "wasm"),
            Self::SandboxCommand => write!(f, "sandbox_command"),
        }
    }
}

impl FromStr for SkillExecutionMode {
    type Err = CorvusError;

    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "prompt_only" | "prompt" => Ok(Self::PromptOnly),
            "wasm" => Ok(Self::Wasm),
            "sandbox_command" | "sandbox" | "command" => Ok(Self::SandboxCommand),
            _ => Err(CorvusError::Config(format!(
                "SkillExecutionMode desconocido '{s}'. Usa: prompt_only, wasm o sandbox_command"
            ))),
        }
    }
}

/// Permisos declarativos y límites duros de recursos para una skill (D-15).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SkillPermissions {
    pub allow_network_hosts: Vec<String>,
    pub max_fuel: u64,
    pub max_memory_mb: u64,
    pub allowed_tools: Vec<String>,
}

impl Default for SkillPermissions {
    fn default() -> Self {
        Self {
            allow_network_hosts: Vec::new(),
            max_fuel: 5_000_000,
            max_memory_mb: 32,
            allowed_tools: Vec::new(),
        }
    }
}

/// Manifiesto declarativo único (`skill.toml`) de una skill en Corvus (D-15).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillManifest {
    pub name: String,
    pub version: String,
    pub description: String,
    #[serde(default)]
    pub author: Option<String>,
    #[serde(default)]
    pub execution_mode: SkillExecutionMode,
    #[serde(default)]
    pub entrypoint: Option<String>,
    #[serde(default)]
    pub sha256: Option<String>,
    #[serde(default)]
    pub source_url: Option<String>,
    #[serde(default)]
    pub permissions: SkillPermissions,
    #[serde(default)]
    pub tags: Vec<String>,
}

/// Severidad de un hallazgo del escáner estático anti-prompt-injection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SkillScanSeverity {
    Info,
    Warning,
    Critical,
}

impl fmt::Display for SkillScanSeverity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Info => write!(f, "info"),
            Self::Warning => write!(f, "warning"),
            Self::Critical => write!(f, "critical"),
        }
    }
}

/// Veredicto global del escáner estático de seguridad sobre una skill.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SkillScanVerdict {
    Safe,
    Review,
    Block,
}

impl fmt::Display for SkillScanVerdict {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Safe => write!(f, "safe"),
            Self::Review => write!(f, "review"),
            Self::Block => write!(f, "block"),
        }
    }
}

/// Hallazgo individual detectado al auditar una skill en cuarentena.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillScanFinding {
    pub code: String,
    pub severity: SkillScanSeverity,
    pub message: String,
}

/// Informe completo de auditoría estática para una skill.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillScanReport {
    pub verdict: SkillScanVerdict,
    pub risk_score: u8,
    pub findings: Vec<SkillScanFinding>,
}

/// Registro persistido completo de una skill en el registro Zero-Trust.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillRecord {
    pub manifest: SkillManifest,
    pub instructions_md: String,
    pub sha256: String,
    pub status: SkillStatus,
    pub scan_report: SkillScanReport,
    pub install_dir: PathBuf,
    pub installed_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Resultado de ejecutar una skill activa en su entorno confinado (`wasmtime` o `bwrap`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillExecOutput {
    pub skill_name: String,
    pub mode: SkillExecutionMode,
    pub output: String,
    pub exit_code: i32,
    pub fuel_consumed: Option<u64>,
    pub duration_ms: u64,
}

/// Adaptadores BYOA (*Bring Your Own Agent*) soportados sobre PTY + sandbox `bwrap` (D-08).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "preset", rename_all = "snake_case")]
pub enum ByoaPreset {
    ClaudeCode,
    Codex,
    GeminiCli,
    OpenCode,
    Custom {
        binary: String,
        #[serde(default)]
        extra_args: Vec<String>,
    },
}

impl fmt::Display for ByoaPreset {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ClaudeCode => write!(f, "claude"),
            Self::Codex => write!(f, "codex"),
            Self::GeminiCli => write!(f, "gemini"),
            Self::OpenCode => write!(f, "opencode"),
            Self::Custom { binary, .. } => write!(f, "custom:{binary}"),
        }
    }
}

impl FromStr for ByoaPreset {
    type Err = CorvusError;

    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "claude" | "claude-code" | "claude_code" => Ok(Self::ClaudeCode),
            "codex" => Ok(Self::Codex),
            "gemini" | "gemini-cli" | "gemini_cli" => Ok(Self::GeminiCli),
            "opencode" | "open-code" | "open_code" => Ok(Self::OpenCode),
            _ => Err(CorvusError::Config(format!(
                "ByoaPreset desconocido '{s}'. Usa: claude, codex, gemini, opencode o custom con --binary"
            ))),
        }
    }
}

/// Información de diagnóstico de un adaptador BYOA en el host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ByoaPresetInfo {
    pub id: String,
    pub display_name: String,
    pub binary: String,
    pub available_on_host: bool,
    pub description: String,
}

/// Resultado de ejecutar un agente BYOA dentro de PTY + `bwrap`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ByoaRunResult {
    pub preset: String,
    pub session_id: SessionId,
    pub exit_code: i32,
    pub output: String,
    pub timed_out: bool,
    pub duration_ms: u64,
    pub diff: DiffSummary,
}

/// Especificación de un candidato dentro de una ejecución Fan-Out ("Best-of-N").
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FanOutCandidateSpec {
    pub label: String,
    pub model: String,
    #[serde(default)]
    pub profile: CapabilityProfile,
    #[serde(default)]
    pub byoa_preset: Option<ByoaPreset>,
}

/// Especificación completa para orquestación paralela Fan-Out sobre N worktrees.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FanOutSpec {
    pub repo_path: PathBuf,
    pub prompt: String,
    pub candidates: Vec<FanOutCandidateSpec>,
    #[serde(default)]
    pub network_policy: NetworkPolicy,
    #[serde(default)]
    pub verify_command: Option<Vec<String>>,
    #[serde(default)]
    pub cleanup_worktrees: bool,
}

/// Resultado individual de un candidato tras una ejecución Fan-Out.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FanOutCandidateResult {
    pub label: String,
    pub session_id: SessionId,
    pub branch_name: String,
    pub worktree_path: PathBuf,
    pub backend: String,
    pub success: bool,
    pub final_response: String,
    pub total_tokens: usize,
    pub duration_ms: u64,
    pub verify_exit_code: Option<i32>,
    pub verify_output: Option<String>,
    pub diff: DiffSummary,
    pub score: i32,
    pub error: Option<String>,
}

/// Informe consolidado de una carrera paralela Fan-Out ("Best-of-N").
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FanOutReport {
    pub run_id: String,
    pub prompt: String,
    pub winner_label: Option<String>,
    pub candidates: Vec<FanOutCandidateResult>,
    pub total_duration_ms: u64,
}

/// Tipo de paso dentro de un pipeline DAG declarativo en TOML.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DagStepKind {
    Agent,
    SandboxCommand,
    Skill,
}

impl fmt::Display for DagStepKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Agent => write!(f, "agent"),
            Self::SandboxCommand => write!(f, "sandbox_command"),
            Self::Skill => write!(f, "skill"),
        }
    }
}

/// Definición de un nodo de trabajo dentro de un pipeline DAG.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DagStepSpec {
    pub id: String,
    pub kind: DagStepKind,
    #[serde(default)]
    pub depends_on: Vec<String>,
    #[serde(default)]
    pub prompt: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub profile: Option<CapabilityProfile>,
    #[serde(default)]
    pub command: Option<String>,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub skill_name: Option<String>,
    #[serde(default)]
    pub skill_input: Option<String>,
    #[serde(default)]
    pub continue_on_error: bool,
}

/// Pipeline DAG declarativo parseable desde TOML.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DagPipelineSpec {
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    pub steps: Vec<DagStepSpec>,
}

impl DagPipelineSpec {
    /// Deserializa un pipeline DAG desde su definición TOML.
    pub fn from_toml_str(input: &str) -> Result<Self> {
        toml::from_str(input)
            .map_err(|e| CorvusError::Config(format!("Error parseando pipeline DAG TOML: {e}")))
    }
}

/// Estado final de ejecución de un paso dentro de un DAG.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DagStepStatus {
    Succeeded,
    Failed,
    Skipped,
}

impl fmt::Display for DagStepStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Succeeded => write!(f, "succeeded"),
            Self::Failed => write!(f, "failed"),
            Self::Skipped => write!(f, "skipped"),
        }
    }
}

/// Resultado individual de un paso ejecutado por `DagEngine`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DagStepResult {
    pub step_id: String,
    pub kind: DagStepKind,
    pub status: DagStepStatus,
    pub checkpoint_id: Option<CheckpointId>,
    pub output: String,
    pub exit_code: Option<i32>,
    pub duration_ms: u64,
    pub error: Option<String>,
}

/// Informe completo de ejecución de un pipeline DAG en una sesión.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DagRunReport {
    pub run_id: String,
    pub pipeline_name: String,
    pub session_id: SessionId,
    pub succeeded: bool,
    pub execution_order: Vec<String>,
    pub steps: Vec<DagStepResult>,
    pub total_duration_ms: u64,
}

/// Anotación humana en línea sobre un archivo y línea del diff de sesión.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffAnnotation {
    pub id: String,
    pub session_id: SessionId,
    pub file_path: String,
    pub line: u32,
    pub comment: String,
    pub resolved: bool,
    pub created_at: DateTime<Utc>,
}

// --- Contratos Hito 4: Design Mode CDP, Conectores Secretless y Acceso Remoto E2EE ---

/// Objetivo descubrible en un navegador con Chrome DevTools Protocol habilitado.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CdpTargetInfo {
    pub id: String,
    pub title: String,
    pub url: String,
    pub target_type: String,
    #[serde(default)]
    pub websocket_debugger_url: Option<String>,
}

/// Caja delimitadora entera en píxeles de un nodo DOM capturado vía CDP.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DomBoxModel {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

/// Instantánea estructurada de un elemento DOM y sus estilos computados para Design Mode.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DesignNodeSnapshot {
    pub page_url: String,
    pub page_title: String,
    pub selector: String,
    pub tag_name: String,
    pub outer_html: String,
    #[serde(default)]
    pub computed_styles: Vec<(String, String)>,
    #[serde(default)]
    pub bounding_box: Option<DomBoxModel>,
    pub captured_at: DateTime<Utc>,
}

/// Proveedor externo de incidencias/issues soportado por conectores *secretless*.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExternalProvider {
    GitHub,
    Linear,
}

impl fmt::Display for ExternalProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::GitHub => write!(f, "github"),
            Self::Linear => write!(f, "linear"),
        }
    }
}

impl FromStr for ExternalProvider {
    type Err = CorvusError;

    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "github" | "gh" => Ok(Self::GitHub),
            "linear" => Ok(Self::Linear),
            _ => Err(CorvusError::Config(format!(
                "ExternalProvider desconocido '{s}'. Usa: github o linear"
            ))),
        }
    }
}

/// Incidencia o tarea normalizada obtenida de GitHub o Linear sin exponer secretos al LLM.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExternalIssue {
    pub provider: ExternalProvider,
    pub id: String,
    pub number_or_key: String,
    pub title: String,
    pub body: String,
    pub state: String,
    pub url: String,
    #[serde(default)]
    pub labels: Vec<String>,
    #[serde(default)]
    pub author: Option<String>,
}

/// Resultado de publicar un comentario en una incidencia externa vía `EgressProxy`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExternalCommentResult {
    pub provider: ExternalProvider,
    pub issue_ref: String,
    pub comment_id: String,
    #[serde(default)]
    pub url: Option<String>,
}

/// Dispositivo remoto emparejado para alertas y aprobaciones Inbox cifradas E2EE.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairedDeviceInfo {
    pub device_id: String,
    pub name: String,
    pub public_key_b64: String,
    pub paired_at: DateTime<Utc>,
    pub last_seq: u64,
    pub revoked: bool,
}

/// Ticket temporal de emparejamiento generado por `corvusd`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemotePairingTicket {
    pub pairing_code: String,
    pub server_pubkey_b64: String,
    pub fingerprint_sha256: String,
    pub pairing_uri: String,
    pub expires_at: DateTime<Utc>,
}

/// Sobre cifrado extremo a extremo (`X25519` + `HKDF-SHA256` + `ChaCha20-Poly1305`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EncryptedEnvelope {
    pub device_id: String,
    pub seq: u64,
    pub nonce_b64: String,
    pub ciphertext_b64: String,
    pub sender_pubkey_b64: String,
}

/// Severidad de una alerta generada para dispositivos remotos emparejados.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RemoteAlertSeverity {
    Info,
    Warning,
    Critical,
}

impl fmt::Display for RemoteAlertSeverity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Info => write!(f, "info"),
            Self::Warning => write!(f, "warning"),
            Self::Critical => write!(f, "critical"),
        }
    }
}

/// Alerta sanitizada para notificación móvil cifrada.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteAlert {
    pub id: String,
    pub severity: RemoteAlertSeverity,
    pub title: String,
    pub summary: String,
    #[serde(default)]
    pub proposal_id: Option<String>,
    pub created_at: DateTime<Utc>,
}

/// Elemento resumido de Inbox enviado por canal remoto E2EE (sin flotantes para preservar `Eq`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteInboxItem {
    pub id: String,
    pub kind: InboxProposalKind,
    pub title: String,
    pub sanitized_summary: String,
    pub recommended_action: String,
    pub confidence_pct: u8,
    pub status: InboxProposalStatus,
}

/// Comandos autenticados enviados dentro del sobre cifrado E2EE.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "cmd", content = "args", rename_all = "snake_case")]
pub enum RemoteCommand {
    Ping,
    ListPendingInbox,
    DecideInbox {
        proposal_id: String,
        approve: bool,
        #[serde(default)]
        note: Option<String>,
    },
    ListAlerts,
}

/// Respuestas cifradas E2EE devueltas al dispositivo móvil autorizado.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "reply", content = "data", rename_all = "snake_case")]
pub enum RemoteReply {
    Pong {
        server_version: String,
    },
    PendingInbox(Vec<RemoteInboxItem>),
    InboxDecided {
        proposal_id: String,
        approved: bool,
        status: String,
    },
    Alerts(Vec<RemoteAlert>),
    Error {
        code: String,
        message: String,
    },
}

/// Estado agregado del subsistema remoto E2EE y su gateway opcional.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteStatus {
    pub server_pubkey_b64: String,
    pub fingerprint_sha256: String,
    pub gateway_bind: Option<String>,
    pub paired_devices: usize,
    pub active_devices: usize,
    pub pending_alerts: usize,
}

/// Tipo de proveedor LLM soportado de forma nativa por Corvus.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderKind {
    Ollama,
    #[serde(rename = "openai", alias = "open_ai")]
    OpenAi,
    Anthropic,
    Gemini,
    #[serde(rename = "openai_compatible", alias = "open_ai_compatible")]
    OpenAiCompatible,
}

impl fmt::Display for ProviderKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Ollama => write!(f, "ollama"),
            Self::OpenAi => write!(f, "openai"),
            Self::Anthropic => write!(f, "anthropic"),
            Self::Gemini => write!(f, "gemini"),
            Self::OpenAiCompatible => write!(f, "openai_compatible"),
        }
    }
}

/// Método de autenticación de una cuenta de proveedor LLM.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthMode {
    None,
    ApiKey,
    #[serde(rename = "oauth_token", alias = "o_auth_token")]
    OAuthToken,
    CliAccount,
}

/// Resumen seguro de una cuenta LLM conectada (nunca incluye el secreto en texto claro).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderAccountSummary {
    pub id: String,
    pub label: String,
    pub provider: ProviderKind,
    pub auth_mode: AuthMode,
    pub base_url: String,
    pub default_model: String,
    #[serde(default)]
    pub models: Vec<String>,
    pub connected: bool,
    #[serde(default)]
    pub masked_credential: Option<String>,
    #[serde(default)]
    pub account_hint: Option<String>,
    #[serde(default)]
    pub oauth_client_id: Option<String>,
    #[serde(default)]
    pub is_active: bool,
}

/// Datos de entrada para crear o actualizar una cuenta LLM (el secreto se redacta en `Debug`).
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderAccountInput {
    pub id: String,
    pub label: String,
    pub provider: ProviderKind,
    pub auth_mode: AuthMode,
    pub base_url: String,
    pub default_model: String,
    #[serde(default)]
    pub models: Vec<String>,
    #[serde(default)]
    pub secret_token: Option<String>,
    #[serde(default)]
    pub account_hint: Option<String>,
    #[serde(default)]
    pub oauth_client_id: Option<String>,
    #[serde(default)]
    pub set_active: bool,
}

impl fmt::Debug for ProviderAccountInput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProviderAccountInput")
            .field("id", &self.id)
            .field("label", &self.label)
            .field("provider", &self.provider)
            .field("auth_mode", &self.auth_mode)
            .field("base_url", &self.base_url)
            .field("default_model", &self.default_model)
            .field("models", &self.models)
            .field(
                "secret_token",
                &self.secret_token.as_ref().map(|_| "[REDACTED]"),
            )
            .field("account_hint", &self.account_hint)
            .field("oauth_client_id", &self.oauth_client_id)
            .field("set_active", &self.set_active)
            .finish()
    }
}

/// Resultado de probar la conectividad y credenciales de una cuenta LLM.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountTestResult {
    pub account_id: String,
    pub ok: bool,
    pub latency_ms: u64,
    pub message: String,
    #[serde(default)]
    pub models: Vec<String>,
}

/// Estado de detección de cuentas CLI externas en el host (Claude Code, Codex, Gemini CLI, gcloud).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CliAccountStatus {
    pub id: String,
    pub label: String,
    pub binary: String,
    pub installed: bool,
    pub authenticated: bool,
    pub detail: String,
    pub login_command: String,
    pub install_hint: String,
}

/// Transporte soportado para conectar servidores MCP externos.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum McpTransport {
    Stdio {
        command: String,
        #[serde(default)]
        args: Vec<String>,
        #[serde(default)]
        env: std::collections::HashMap<String, String>,
    },
    Http {
        url: String,
        #[serde(default)]
        headers: std::collections::HashMap<String, String>,
    },
}

/// Herramienta descubierta mediante `tools/list` en un servidor MCP.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpDiscoveredTool {
    pub name: String,
    pub namespaced_name: String,
    #[serde(default)]
    pub description: String,
    pub parameters_schema: serde_json::Value,
}

/// Configuración persistida de un servidor MCP registrado por el usuario.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpServerConfig {
    pub id: String,
    pub name: String,
    #[serde(default = "default_true_flag")]
    pub enabled: bool,
    pub transport: McpTransport,
    #[serde(default)]
    pub discovered_tools: Vec<McpDiscoveredTool>,
    #[serde(default)]
    pub last_error: Option<String>,
}

/// Tipo de herramienta personalizada definible fácilmente desde la UI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum CustomToolKind {
    SandboxCommand {
        command: String,
        #[serde(default)]
        args_template: Vec<String>,
    },
    HttpEndpoint {
        method: String,
        url_template: String,
        #[serde(default)]
        headers: std::collections::HashMap<String, String>,
    },
}

/// Definición de una herramienta personalizada ejecutable por el agente.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CustomToolConfig {
    pub id: String,
    pub name: String,
    pub description: String,
    #[serde(default = "default_true_flag")]
    pub enabled: bool,
    pub kind: CustomToolKind,
    pub parameters_schema: serde_json::Value,
}

/// Instantánea completa de extensiones (servidores MCP y tools personalizadas).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtensionsSnapshot {
    #[serde(default)]
    pub mcp_servers: Vec<McpServerConfig>,
    #[serde(default)]
    pub custom_tools: Vec<CustomToolConfig>,
}

/// Resumen de una sesión de chat persistida para la vista de Historial + Checkpoints.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatHistorySummary {
    pub session_id: SessionId,
    pub repo_path: PathBuf,
    pub branch_name: String,
    pub model: String,
    pub status: SessionStatus,
    pub created_at: DateTime<Utc>,
    pub title: String,
    pub last_message_preview: String,
    pub message_count: usize,
    pub checkpoint_count: usize,
}

const fn default_true_flag() -> bool {
    true
}
