//! Núcleo de contratos, tipos, errores y protocolo IPC de `corvus`.

pub mod error;
pub mod ipc;
pub mod traits;
pub mod types;

pub use error::{CorvusError, Result};
pub use ipc::{
    HealthStatus, IpcPayload, IpcRequest, IpcResponse, default_db_path, default_runtime_dir,
    default_skills_dir, default_socket_path, default_vault_path,
};
pub use traits::{
    AgentBackend, AgentRunRequest, AgentRunResult, CalibratedChoice, ChatMessage, ChatRole,
    CompiledLlmRequest, DecisionPlane, GraphView, LlmProvider, LlmResponse, LlmUsage, MemoryGraph,
    MemoryNodeSummary, MemoryQuery, MemoryScope, ModelInfo, SandboxExecOutput, SandboxExecRequest,
    SandboxProvider, SkillDescriptor, SkillRegistry, SkillStatus, ToolCallRequest, ToolDefinition,
    TypedDecisionQuery,
};
pub use types::{
    AccountTestResult, AuthMode, ChatHistorySummary, CliAccountStatus, CustomToolConfig,
    CustomToolKind, ExtensionsSnapshot, McpDiscoveredTool, McpServerConfig, McpTransport,
    ProviderAccountInput, ProviderAccountSummary, ProviderKind,
};
pub use types::{
    AgentEvent, AgentEventEnvelope, ByoaPreset, ByoaPresetInfo, ByoaRunResult, CapabilityProfile,
    CdpTargetInfo, CheckpointId, CheckpointInfo, CircuitBreakerConfig, DagPipelineSpec,
    DagRunReport, DagStepKind, DagStepResult, DagStepSpec, DagStepStatus, DesignNodeSnapshot,
    DiffAnnotation, DiffSummary, DomBoxModel, EdgeRelation, EncryptedEnvelope,
    ExternalCommentResult, ExternalIssue, ExternalProvider, FanOutCandidateResult,
    FanOutCandidateSpec, FanOutReport, FanOutSpec, FileChangeStatus, FileDiffStat, GraphStats,
    InboxProposal, InboxProposalKind, InboxProposalStatus, MemoryLayer, MemoryStatus,
    NetworkPolicy, PairedDeviceInfo, ProfileCapabilities, ProjectId, ProjectPolicy, RemoteAlert,
    RemoteAlertSeverity, RemoteCommand, RemoteInboxItem, RemotePairingTicket, RemoteReply,
    RemoteStatus, ResourceLimits, SandboxPolicy, SecretMetadata, SessionId, SessionStatus,
    SessionSummary, SkillExecOutput, SkillExecutionMode, SkillManifest, SkillPermissions,
    SkillRecord, SkillScanFinding, SkillScanReport, SkillScanSeverity, SkillScanVerdict,
    SystemOneMetrics, TaskId, VaultSyncReport, WorktreeInfo,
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

    #[test]
    fn project_id_from_repo_path_is_deterministic_and_distinct() {
        let a1 = ProjectId::from_repo_path(std::path::Path::new("/tmp/corvus-repo-a"));
        let a2 = ProjectId::from_repo_path(std::path::Path::new("/tmp/corvus-repo-a"));
        let b = ProjectId::from_repo_path(std::path::Path::new("/tmp/corvus-repo-b"));
        assert_eq!(a1, a2);
        assert_ne!(a1, b);
    }

    #[test]
    fn hito2_enums_and_ipc_roundtrip_work() {
        assert_eq!(GraphView::from_str("causal").unwrap(), GraphView::Causal);
        assert_eq!(
            MemoryLayer::from_str("procedural").unwrap(),
            MemoryLayer::Procedural
        );
        assert_eq!(
            EdgeRelation::from_str("invalidates").unwrap(),
            EdgeRelation::Invalidates
        );

        let req = IpcRequest::MemoryQuery {
            repo_path: PathBuf::from("/tmp/repo"),
            query: "errores de borrow checker".to_string(),
            views: vec![GraphView::Causal, GraphView::Temporal],
            max_nodes: Some(5),
            include_global: true,
        };
        let encoded = serde_json::to_string(&req).unwrap();
        let decoded: IpcRequest = serde_json::from_str(&encoded).unwrap();
        assert_eq!(req, decoded);

        let metrics = SystemOneMetrics {
            total_decisions: 12,
            labeled_examples: 8,
            accuracy: 0.875,
            brier_score: 0.11,
            model_version: 2,
            last_trained_at: None,
        };
        let resp = IpcResponse::ok(IpcPayload::SystemOneMetrics(metrics));
        let resp_json = serde_json::to_string(&resp).unwrap();
        let resp_decoded: IpcResponse = serde_json::from_str(&resp_json).unwrap();
        assert_eq!(resp, resp_decoded);
    }

    #[test]
    fn hito3_contracts_and_ipc_roundtrip_work() {
        assert_eq!(
            SkillStatus::from_str("quarantined").unwrap(),
            SkillStatus::Quarantined
        );
        assert_eq!(
            SkillExecutionMode::from_str("wasm").unwrap(),
            SkillExecutionMode::Wasm
        );
        assert_eq!(
            ByoaPreset::from_str("claude").unwrap(),
            ByoaPreset::ClaudeCode
        );

        let pipeline = DagPipelineSpec::from_toml_str(
            r#"
name = "verify-flow"
[[steps]]
id = "build"
kind = "sandbox_command"
command = "cargo"
args = ["check"]

[[steps]]
id = "review"
kind = "agent"
depends_on = ["build"]
prompt = "Revisa {{prev.build.output}}"
"#,
        )
        .expect("debe parsear DAG TOML");
        assert_eq!(pipeline.name, "verify-flow");
        assert_eq!(pipeline.steps.len(), 2);
        assert_eq!(pipeline.steps[1].kind, DagStepKind::Agent);

        let req = IpcRequest::FanOutRun {
            spec: Box::new(FanOutSpec {
                repo_path: PathBuf::from("/tmp/repo"),
                prompt: "Implementa test".to_string(),
                candidates: vec![FanOutCandidateSpec {
                    label: "compact".to_string(),
                    model: "gemma4:e4b-it-qat".to_string(),
                    profile: CapabilityProfile::LocalCompact,
                    byoa_preset: Some(ByoaPreset::Codex),
                }],
                network_policy: NetworkPolicy::DenyAll,
                verify_command: Some(vec!["cargo".to_string(), "test".to_string()]),
                cleanup_worktrees: true,
            }),
        };
        let encoded = serde_json::to_string(&req).unwrap();
        let decoded: IpcRequest = serde_json::from_str(&encoded).unwrap();
        assert_eq!(req, decoded);

        let event = AgentEventEnvelope::new(
            SessionId::new(),
            AgentEvent::SkillQuarantined {
                name: "rust-audit".to_string(),
                version: "0.1.0".to_string(),
                risk_score: 42,
            },
        );
        let ev_json = serde_json::to_string(&event).unwrap();
        let ev_decoded: AgentEventEnvelope = serde_json::from_str(&ev_json).unwrap();
        assert_eq!(event, ev_decoded);
    }

    #[test]
    fn hito4_contracts_and_ipc_roundtrip_work() {
        assert_eq!(
            ExternalProvider::from_str("github").unwrap(),
            ExternalProvider::GitHub
        );
        assert_eq!(
            ExternalProvider::from_str("linear").unwrap(),
            ExternalProvider::Linear
        );

        let req = IpcRequest::ConnectorListIssues {
            provider: ExternalProvider::GitHub,
            target: "owner/repo".to_string(),
            secret_name: "GITHUB_TOKEN".to_string(),
            api_base_url: None,
            limit: Some(10),
        };
        let decoded: IpcRequest =
            serde_json::from_str(&serde_json::to_string(&req).unwrap()).unwrap();
        assert_eq!(req, decoded);

        let cmd = RemoteCommand::DecideInbox {
            proposal_id: "prop-1".to_string(),
            approve: true,
            note: Some("aprobado desde móvil".to_string()),
        };
        let cmd_decoded: RemoteCommand =
            serde_json::from_str(&serde_json::to_string(&cmd).unwrap()).unwrap();
        assert_eq!(cmd, cmd_decoded);

        let env_req = IpcRequest::RemoteProcessEnvelope {
            envelope: Box::new(EncryptedEnvelope {
                device_id: "dev-1".to_string(),
                seq: 1,
                nonce_b64: "AAAAAAAAAAAAAAAA".to_string(),
                ciphertext_b64: "BBBB".to_string(),
                sender_pubkey_b64: "CCCC".to_string(),
            }),
        };
        let env_decoded: IpcRequest =
            serde_json::from_str(&serde_json::to_string(&env_req).unwrap()).unwrap();
        assert_eq!(env_req, env_decoded);

        let event = AgentEventEnvelope::new(
            SessionId::new(),
            AgentEvent::DesignContextCaptured {
                selector: "#hero".to_string(),
                page_url: "http://127.0.0.1:3000".to_string(),
            },
        );
        let ev_decoded: AgentEventEnvelope =
            serde_json::from_str(&serde_json::to_string(&event).unwrap()).unwrap();
        assert_eq!(event, ev_decoded);
    }

    #[test]
    fn provider_kind_and_auth_mode_wire_names_and_aliases() {
        assert_eq!(
            serde_json::to_string(&ProviderKind::OpenAi).unwrap(),
            "\"openai\""
        );
        assert_eq!(
            serde_json::to_string(&ProviderKind::OpenAiCompatible).unwrap(),
            "\"openai_compatible\""
        );
        assert_eq!(
            serde_json::to_string(&AuthMode::OAuthToken).unwrap(),
            "\"oauth_token\""
        );
        assert_eq!(
            serde_json::to_string(&AuthMode::ApiKey).unwrap(),
            "\"api_key\""
        );
        assert_eq!(serde_json::to_string(&AuthMode::None).unwrap(), "\"none\"");
        assert_eq!(
            serde_json::to_string(&AuthMode::CliAccount).unwrap(),
            "\"cli_account\""
        );

        assert_eq!(
            serde_json::from_str::<ProviderKind>("\"open_ai\"").unwrap(),
            ProviderKind::OpenAi
        );
        assert_eq!(
            serde_json::from_str::<ProviderKind>("\"open_ai_compatible\"").unwrap(),
            ProviderKind::OpenAiCompatible
        );
        assert_eq!(
            serde_json::from_str::<AuthMode>("\"o_auth_token\"").unwrap(),
            AuthMode::OAuthToken
        );
    }
}
