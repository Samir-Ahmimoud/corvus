//! Núcleo de contratos, tipos, errores y protocolo IPC de `corvus`.

pub mod error;
pub mod ipc;
pub mod traits;
pub mod types;

pub use error::{CorvusError, Result};
pub use ipc::{
    HealthStatus, IpcPayload, IpcRequest, IpcResponse, default_db_path, default_runtime_dir,
    default_socket_path,
};
pub use traits::{
    AgentBackend, AgentRunRequest, AgentRunResult, CalibratedChoice, ChatMessage, ChatRole,
    CompiledLlmRequest, DecisionPlane, GraphView, LlmProvider, LlmResponse, LlmUsage, MemoryGraph,
    MemoryNodeSummary, MemoryQuery, MemoryScope, ModelInfo, SandboxExecOutput, SandboxExecRequest,
    SandboxProvider, SkillDescriptor, SkillRegistry, SkillStatus, ToolCallRequest, ToolDefinition,
    TypedDecisionQuery,
};
pub use types::{
    AgentEvent, AgentEventEnvelope, CapabilityProfile, CheckpointId, CheckpointInfo,
    CircuitBreakerConfig, DiffSummary, FileChangeStatus, FileDiffStat, NetworkPolicy,
    ProfileCapabilities, ProjectId, ProjectPolicy, ResourceLimits, SandboxPolicy, SecretMetadata,
    SessionId, SessionStatus, SessionSummary, TaskId, WorktreeInfo,
};

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::str::FromStr;

    #[test]
    fn capability_profile_defaults_match_spec() {
        let compact = CapabilityProfile::LocalCompact.capabilities();
        assert_eq!(compact.effective_context_tokens, 8192);
        assert_eq!(compact.max_tools_exposed, 5);
        assert!(!compact.prefer_native_tool_calling);
        assert!(compact.summary_only_memory);

        let medium = CapabilityProfile::LocalMedium.capabilities();
        assert_eq!(medium.effective_context_tokens, 16_384);
        assert_eq!(medium.max_tools_exposed, 12);
        assert!(medium.prefer_native_tool_calling);
        assert!(medium.summary_only_memory);

        let frontier = CapabilityProfile::Frontier.capabilities();
        assert_eq!(frontier.effective_context_tokens, 65_536);
        assert_eq!(frontier.max_tools_exposed, 64);
        assert!(frontier.prefer_native_tool_calling);
        assert!(!frontier.summary_only_memory);

        assert_eq!(
            CapabilityProfile::from_str("local-compact").unwrap(),
            CapabilityProfile::LocalCompact
        );
    }

    #[test]
    fn project_policy_parses_partial_and_full_toml() {
        let toml_cfg = r#"
allowed_secret_names = ["GITHUB_TOKEN"]

[sandbox.network]
mode = "allowlist"
hosts = ["crates.io", "github.com"]

[sandbox.limits]
timeout_secs = 90
max_output_bytes = 524288
max_memory_mb = 2048

[circuit_breaker]
max_iterations = 10
max_total_tokens = 32000
"#;
        let policy = ProjectPolicy::from_toml_str(toml_cfg).expect("debe parsear TOML válido");
        assert_eq!(
            policy.sandbox.network,
            NetworkPolicy::Allowlist(vec!["crates.io".into(), "github.com".into()])
        );
        assert_eq!(policy.sandbox.limits.timeout_secs, 90);
        assert_eq!(policy.circuit_breaker.max_iterations, 10);
        assert_eq!(policy.circuit_breaker.max_repeated_errors, 3);
        assert_eq!(
            policy.allowed_secret_names,
            vec!["GITHUB_TOKEN".to_string()]
        );
    }

    #[test]
    fn ipc_roundtrip_serialization_works() {
        let session_id = SessionId::new();
        let req = IpcRequest::CreateSession {
            repo_path: PathBuf::from("/tmp/repo"),
            branch_name: Some("feat/test".to_string()),
            model: "gemma4:e4b-it-qat".to_string(),
            profile: CapabilityProfile::LocalCompact,
            network_policy: NetworkPolicy::DenyAll,
        };
        let encoded = serde_json::to_string(&req).unwrap();
        let decoded: IpcRequest = serde_json::from_str(&encoded).unwrap();
        assert_eq!(req, decoded);

        let resp = IpcResponse::ok(IpcPayload::RolledBack {
            session_id,
            checkpoint_id: CheckpointId::new("0001-init"),
        });
        let resp_json = serde_json::to_string(&resp).unwrap();
        let resp_decoded: IpcResponse = serde_json::from_str(&resp_json).unwrap();
        assert_eq!(resp, resp_decoded);
    }
}
