//! Contratos portables (`traits`) entre el núcleo y los adaptadores de plataforma,
//! modelos, agentes, memoria en grafo, plano System-One y registro de skills.

use std::collections::HashMap;
use std::fmt;
use std::path::PathBuf;
use std::str::FromStr;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::{CorvusError, Result};
use crate::types::{
    CapabilityProfile, CircuitBreakerConfig, NetworkPolicy, ProjectId, ResourceLimits, SessionId,
};

/// Solicitud de ejecución de comando dentro de un sandbox aislado.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxExecRequest {
    pub worktree_path: PathBuf,
    pub command: String,
    pub args: Vec<String>,
    pub env: HashMap<String, String>,
    pub network: NetworkPolicy,
    pub limits: ResourceLimits,
}

/// Resultado de ejecutar un comando dentro del sandbox.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxExecOutput {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
    pub timed_out: bool,
    pub truncated: bool,
    pub duration_ms: u64,
}

/// Contrato portable de sandboxing (D-07/D-14).
#[async_trait]
pub trait SandboxProvider: Send + Sync {
    /// Ejecuta un comando aislado sobre el worktree indicado.
    async fn execute(&self, req: SandboxExecRequest) -> Result<SandboxExecOutput>;

    /// Nombre legible del proveedor (p. ej. `linux-bwrap`).
    fn name(&self) -> &'static str;

    /// Indica si el proveedor está disponible y operativo en el sistema actual.
    fn is_available(&self) -> bool;
}

/// Rol dentro de una conversación con un modelo LLM.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ChatRole {
    System,
    User,
    Assistant,
    Tool,
}

/// Mensaje estándar independiente del proveedor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatMessage {
    pub role: ChatRole,
    pub content: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_name: Option<String>,
}

/// Definición única de herramienta agnóstica de modelo.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolDefinition {
    pub name: String,
    pub description: String,
    pub parameters_schema: Value,
    #[serde(default)]
    pub essential: bool,
}

/// Llamada a herramienta solicitada por un modelo.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolCallRequest {
    pub id: String,
    pub name: String,
    pub arguments: Value,
}

/// Petición ya compilada por `ContextCompiler` según el `CapabilityProfile`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CompiledLlmRequest {
    pub model: String,
    pub profile: CapabilityProfile,
    pub messages: Vec<ChatMessage>,
    pub tools: Vec<ToolDefinition>,
    pub max_context_tokens: usize,
    pub temperature: Option<f32>,
    pub use_native_tools: bool,
}

/// Contabilidad de tokens por turno.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct LlmUsage {
    pub prompt_tokens: usize,
    pub completion_tokens: usize,
    pub total_tokens: usize,
}

/// Respuesta normalizada de cualquier proveedor LLM.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LlmResponse {
    pub content: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking: Option<String>,
    pub tool_calls: Vec<ToolCallRequest>,
    pub usage: LlmUsage,
    pub raw_finish_reason: Option<String>,
}

/// Metadatos básicos de un modelo disponible en el proveedor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelInfo {
    pub name: String,
    pub size_bytes: Option<u64>,
    pub parameter_size: Option<String>,
    pub context_length: Option<usize>,
    pub suggested_profile: CapabilityProfile,
}

/// Contrato agnóstico de proveedor de modelos (Ollama local, APIs cloud, etc.).
#[async_trait]
pub trait LlmProvider: Send + Sync {
    async fn chat(&self, req: CompiledLlmRequest) -> Result<LlmResponse>;
    async fn list_models(&self) -> Result<Vec<ModelInfo>>;
    fn provider_name(&self) -> &'static str;
}

/// Petición unificada hacia cualquier backend de agente (Nativo o BYOA).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentRunRequest {
    pub session_id: SessionId,
    pub worktree_path: PathBuf,
    pub model: String,
    pub profile: CapabilityProfile,
    pub prompt: String,
    pub network: NetworkPolicy,
    pub circuit_breaker: CircuitBreakerConfig,
}

/// Resultado consolidado de una ejecución de agente.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentRunResult {
    pub final_response: String,
    pub iterations: usize,
    pub total_tokens: usize,
    pub tripped_breaker: Option<String>,
}

/// Contrato común para el Runtime Nativo en Rust y futuros adaptadores BYOA (D-08).
#[async_trait]
pub trait AgentBackend: Send + Sync {
    async fn run(&self, req: AgentRunRequest) -> Result<AgentRunResult>;
    fn backend_name(&self) -> &'static str;
}

/// Cuatro vistas del Context Graph estilo Jev-Mem (D-10, Hito 2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GraphView {
    Semantic,
    Temporal,
    Causal,
    Entity,
}

impl fmt::Display for GraphView {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Semantic => write!(f, "semantic"),
            Self::Temporal => write!(f, "temporal"),
            Self::Causal => write!(f, "causal"),
            Self::Entity => write!(f, "entity"),
        }
    }
}

impl FromStr for GraphView {
    type Err = CorvusError;

    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "semantic" => Ok(Self::Semantic),
            "temporal" => Ok(Self::Temporal),
            "causal" => Ok(Self::Causal),
            "entity" => Ok(Self::Entity),
            _ => Err(CorvusError::Config(format!(
                "GraphView desconocida '{s}'. Usa: semantic, temporal, causal o entity"
            ))),
        }
    }
}

/// Dos capas aisladas de memoria (D-12, Hito 2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryScope {
    Project(ProjectId),
    Global,
}

/// Resumen compacto de un nodo recuperado del Context Graph.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MemoryNodeSummary {
    pub id: String,
    pub scope: MemoryScope,
    pub view: GraphView,
    pub title: String,
    pub short_summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
    pub score: f32,
    pub valid_from: DateTime<Utc>,
    pub valid_to: Option<DateTime<Utc>>,
}

/// Consulta estructurada al Context Graph.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryQuery {
    pub project_id: ProjectId,
    pub query: String,
    pub views: Vec<GraphView>,
    pub max_nodes: usize,
    pub include_global: bool,
}

/// Contrato del Context Graph Temporal para el Hito 2 (D-10/D-12).
#[async_trait]
pub trait MemoryGraph: Send + Sync {
    async fn retrieve(&self, query: MemoryQuery) -> Result<Vec<MemoryNodeSummary>>;
}

/// Pregunta estructurada tipada para el plano System-One local (D-11, Hito 2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TypedDecisionQuery {
    pub state_summary: String,
    pub question: String,
    pub choices: Vec<String>,
}

/// Decisión calibrada devuelta por System-One (sin generación libre de texto).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CalibratedChoice {
    pub choice_index: usize,
    pub choice: String,
    pub confidence: f32,
}

/// Contrato del plano de decisiones System-One 100% local (D-11, Hito 2).
#[async_trait]
pub trait DecisionPlane: Send + Sync {
    async fn decide(&self, query: TypedDecisionQuery) -> Result<CalibratedChoice>;
}

/// Estado de seguridad y ciclo de vida de una skill (D-15, Hito 3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SkillStatus {
    Quarantined,
    Active,
    Rejected,
    Superseded,
}

impl fmt::Display for SkillStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Quarantined => write!(f, "quarantined"),
            Self::Active => write!(f, "active"),
            Self::Rejected => write!(f, "rejected"),
            Self::Superseded => write!(f, "superseded"),
        }
    }
}

impl FromStr for SkillStatus {
    type Err = CorvusError;

    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "quarantined" => Ok(Self::Quarantined),
            "active" => Ok(Self::Active),
            "rejected" => Ok(Self::Rejected),
            "superseded" => Ok(Self::Superseded),
            _ => Err(CorvusError::Config(format!(
                "SkillStatus desconocido '{s}'. Usa: quarantined, active, rejected o superseded"
            ))),
        }
    }
}

/// Descriptor declarativo unificado de skill (D-15, Hito 3).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillDescriptor {
    pub name: String,
    pub version: String,
    pub sha256: String,
    pub status: SkillStatus,
    pub source_url: Option<String>,
}

/// Contrato para el registro de skills Zero-Trust del Hito 3 (D-15).
#[async_trait]
pub trait SkillRegistry: Send + Sync {
    async fn list_skills(&self) -> Result<Vec<SkillDescriptor>>;
}
