//! Orquestación multi-agente (Fan-Out, DAG en TOML, BYOA PTY+bwrap, anotaciones y MCP interno).

pub mod annotations;
pub mod byoa;
pub mod dag;
pub mod fanout;
pub mod mcp;
pub mod mcp_client;

pub use annotations::format_review_prompt;
pub use byoa::{ByoaAgentBackend, list_byoa_presets};
pub use dag::{DagEngine, DagSkillExecutor};
pub use fanout::FanOutRunner;
pub use mcp::{McpBackend, McpServer};
pub use mcp_client::{
    McpClient, namespaced_mcp_tool_name, parse_mcp_servers_json, sanitize_mcp_identifier,
};

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use async_trait::async_trait;
    use chrono::{TimeZone, Utc};
    use corvus_core::{
        AgentBackend, AgentEvent, AgentRunRequest, ByoaPreset, CapabilityProfile, CheckpointId,
        CheckpointInfo, CircuitBreakerConfig, CompiledLlmRequest, CorvusError, DagPipelineSpec,
        DagStepKind, DagStepSpec, DagStepStatus, DiffAnnotation, DiffSummary, FanOutCandidateSpec,
        FanOutSpec, GraphStats, GraphView, LlmProvider, LlmResponse, LlmUsage, MemoryNodeSummary,
        MemoryScope, ModelInfo, NetworkPolicy, Result, SandboxProvider, SessionId, SkillExecOutput,
        SkillExecutionMode, SkillManifest, SkillPermissions, SkillRecord, SkillScanReport,
        SkillScanVerdict, SkillStatus,
    };
    use corvus_git::{CheckpointManager, WorktreeManager};
    use corvus_sandbox::{LinuxBwrapSandbox, SecretVault, resolve_bwrap_binary_path};
    use corvus_skills::{INSTRUCTIONS_FILE, LocalSkillRegistry, MANIFEST_FILE};
    use serde_json::{Value, json};
    use tempfile::TempDir;
    use tokio::sync::{RwLock, mpsc};

    use super::*;

    fn git(cwd: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .arg("-C")
            .arg(cwd)
            .args(args)
            .env("LC_ALL", "C")
            .env("GIT_TERMINAL_PROMPT", "0")
            .output()
            .expect("debe ejecutar git en test");
        assert!(
            out.status.success(),
            "git {:?} falló: stdout={}, stderr={}",
            args,
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    fn init_repo_with_commit() -> TempDir {
        let dir = TempDir::new().expect("debe crear TempDir");
        let root = dir.path();

        git(root, &["init"]);
        git(root, &["config", "user.name", "Corvus Test"]);
        git(root, &["config", "user.email", "test@corvus.local"]);
        fs::write(root.join("README.md"), "# Test Repo\n").unwrap();
        git(root, &["add", "."]);
        git(root, &["commit", "-m", "initial commit"]);
        dir
    }

    struct PerModelMockLlm {
        turns_by_model: Mutex<HashMap<String, usize>>,
        captured_prompts: Mutex<Vec<String>>,
    }

    impl PerModelMockLlm {
        fn new() -> Self {
            Self {
                turns_by_model: Mutex::new(HashMap::new()),
                captured_prompts: Mutex::new(Vec::new()),
            }
        }
    }

    #[async_trait]
    impl LlmProvider for PerModelMockLlm {
        async fn chat(&self, req: CompiledLlmRequest) -> Result<LlmResponse> {
            let turn = {
                let mut guard = self.turns_by_model.lock().unwrap();
                let entry = guard.entry(req.model.clone()).or_insert(0);
                *entry += 1;
                *entry
            };

            if let Some(user_msg) = req
                .messages
                .iter()
                .find(|m| m.role == corvus_core::ChatRole::User)
            {
                self.captured_prompts
                    .lock()
                    .unwrap()
                    .push(user_msg.content.clone());
            }

            if turn == 1 {
                let content_to_write = match req.model.as_str() {
                    "winner-model" => "PASS\n",
                    "loser-model" => "FAIL\n",
                    _ => "DAG_OK\n",
                };
                let target_file = if req.model == "dag-model" {
                    "dag_out.txt"
                } else {
                    "result.txt"
                };
                let tool_json = json!({
                    "name": "write_file",
                    "arguments": {
                        "path": target_file,
                        "content": content_to_write
                    }
                });
                return Ok(LlmResponse {
                    content: format!("<tool_call>{tool_json}</tool_call>"),
                    thinking: None,
                    tool_calls: vec![],
                    usage: LlmUsage {
                        prompt_tokens: 50,
                        completion_tokens: 20,
                        total_tokens: 70,
                    },
                    raw_finish_reason: Some("stop".to_string()),
                });
            }

            Ok(LlmResponse {
                content: format!("completado:{}", req.model),
                thinking: None,
                tool_calls: vec![],
                usage: LlmUsage {
                    prompt_tokens: 60,
                    completion_tokens: 15,
                    total_tokens: 75,
                },
                raw_finish_reason: Some("stop".to_string()),
            })
        }

        async fn list_models(&self) -> Result<Vec<ModelInfo>> {
            Ok(vec![])
        }

        fn provider_name(&self) -> &'static str {
            "mock-per-model"
        }
    }

    struct MockSkillExecutor {
        recorded_inputs: Mutex<Vec<(String, String)>>,
    }

    impl MockSkillExecutor {
        fn new() -> Self {
            Self {
                recorded_inputs: Mutex::new(Vec::new()),
            }
        }
    }

    #[async_trait]
    impl DagSkillExecutor for MockSkillExecutor {
        async fn execute_skill(
            &self,
            name: &str,
            input: &str,
            _worktree_path: Option<&Path>,
            _sandbox: Option<&dyn SandboxProvider>,
        ) -> Result<SkillExecOutput> {
            self.recorded_inputs
                .lock()
                .unwrap()
                .push((name.to_string(), input.to_string()));
            Ok(SkillExecOutput {
                skill_name: name.to_string(),
                mode: SkillExecutionMode::PromptOnly,
                output: format!("skill[{name}]:{input}"),
                exit_code: 0,
                fuel_consumed: None,
                duration_ms: 4,
            })
        }
    }

    struct MockMcpBackend {
        repo_path: PathBuf,
        session_id: SessionId,
    }

    #[async_trait]
    impl McpBackend for MockMcpBackend {
        async fn memory_query(
            &self,
            repo_path: PathBuf,
            query: String,
            max_nodes: usize,
        ) -> Result<Vec<MemoryNodeSummary>> {
            Ok(vec![MemoryNodeSummary {
                id: "mem-1".to_string(),
                scope: MemoryScope::Project(corvus_core::ProjectId::from_repo_path(&repo_path)),
                view: GraphView::Semantic,
                title: format!("Resultado para {query}"),
                short_summary: format!("max={max_nodes}"),
                body: Some("Detalle técnico".to_string()),
                score: 0.95,
                valid_from: Utc::now(),
                valid_to: None,
            }])
        }

        async fn memory_add(
            &self,
            repo_path: Option<PathBuf>,
            global: bool,
            title: String,
            summary: String,
            body: String,
        ) -> Result<MemoryNodeSummary> {
            let scope = if global {
                MemoryScope::Global
            } else {
                let path = repo_path.unwrap_or_else(|| self.repo_path.clone());
                MemoryScope::Project(corvus_core::ProjectId::from_repo_path(&path))
            };
            Ok(MemoryNodeSummary {
                id: "mem-added".to_string(),
                scope,
                view: GraphView::Semantic,
                title,
                short_summary: summary,
                body: Some(body),
                score: 1.0,
                valid_from: Utc::now(),
                valid_to: None,
            })
        }

        async fn skill_list(&self) -> Result<Vec<SkillRecord>> {
            let now = Utc::now();
            Ok(vec![
                SkillRecord {
                    manifest: SkillManifest {
                        name: "rust-audit".to_string(),
                        version: "0.1.0".to_string(),
                        description: "Auditoría segura".to_string(),
                        author: None,
                        execution_mode: SkillExecutionMode::Wasm,
                        entrypoint: Some("audit.wasm".to_string()),
                        sha256: None,
                        source_url: None,
                        permissions: SkillPermissions::default(),
                        tags: vec![],
                    },
                    instructions_md: "# Audit".to_string(),
                    sha256: "abc123".to_string(),
                    status: SkillStatus::Active,
                    scan_report: SkillScanReport {
                        verdict: SkillScanVerdict::Safe,
                        risk_score: 0,
                        findings: vec![],
                    },
                    install_dir: PathBuf::from("/tmp/skills/rust-audit"),
                    installed_at: now,
                    updated_at: now,
                },
                SkillRecord {
                    manifest: SkillManifest {
                        name: "untrusted-draft".to_string(),
                        version: "0.1.0".to_string(),
                        description: "En cuarentena".to_string(),
                        author: None,
                        execution_mode: SkillExecutionMode::PromptOnly,
                        entrypoint: None,
                        sha256: None,
                        source_url: None,
                        permissions: SkillPermissions::default(),
                        tags: vec![],
                    },
                    instructions_md: "# Draft".to_string(),
                    sha256: "def456".to_string(),
                    status: SkillStatus::Quarantined,
                    scan_report: SkillScanReport {
                        verdict: SkillScanVerdict::Review,
                        risk_score: 40,
                        findings: vec![],
                    },
                    install_dir: PathBuf::from("/tmp/skills/untrusted-draft"),
                    installed_at: now,
                    updated_at: now,
                },
            ])
        }

        async fn skill_run(
            &self,
            name: String,
            input: String,
            _session_id: Option<SessionId>,
        ) -> Result<SkillExecOutput> {
            Ok(SkillExecOutput {
                skill_name: name,
                mode: SkillExecutionMode::Wasm,
                output: format!("exec:{input}"),
                exit_code: 0,
                fuel_consumed: Some(1200),
                duration_ms: 9,
            })
        }

        async fn diff_get(&self, _session_id: SessionId) -> Result<DiffSummary> {
            Ok(DiffSummary {
                files: vec![],
                total_additions: 3,
                total_deletions: 1,
                unified_patch: "--- a/src/lib.rs\n+++ b/src/lib.rs\n".to_string(),
            })
        }

        async fn checkpoint_create(
            &self,
            session_id: SessionId,
            label: String,
        ) -> Result<CheckpointInfo> {
            Ok(CheckpointInfo {
                id: CheckpointId::new(format!("0001-{label}")),
                session_id,
                seq: 1,
                label,
                tree_hash: "tree123".to_string(),
                commit_hash: "commit123".to_string(),
                ref_name: format!("refs/corvus-checkpoints/{}/0001", self.session_id),
                created_at: Utc::now(),
            })
        }

        async fn memory_stats(&self, _repo_path: Option<PathBuf>) -> Result<GraphStats> {
            Ok(GraphStats {
                total_nodes: 10,
                active_nodes: 8,
                superseded_nodes: 2,
                total_edges: 14,
                project_nodes: 7,
                global_nodes: 3,
                pending_inbox: 1,
                vault_path: PathBuf::from("/tmp/vault"),
            })
        }
    }

    #[tokio::test]
    async fn byoa_presets_list_and_real_pty_bwrap_execution() {
        assert!(
            resolve_bwrap_binary_path().is_some(),
            "bubblewrap (bwrap) debe estar disponible para probar BYOA PTY+bwrap"
        );

        let presets = list_byoa_presets();
        let ids: Vec<&str> = presets.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(ids, vec!["claude", "codex", "gemini", "opencode"]);
        assert!(presets.iter().all(|p| !p.description.is_empty()));

        let repo = init_repo_with_commit();
        let sid = SessionId::new();
        let wt = WorktreeManager::create_worktree(repo.path(), sid, None).unwrap();

        let backend = ByoaAgentBackend::new(ByoaPreset::Custom {
            binary: "/bin/sh".to_string(),
            extra_args: vec![
                "-c".to_string(),
                "printf 'pty-hello:%s\\n' \"$CORVUS_PROMPT\" && echo 'byoa-ok' > /workspace/byoa.txt && cat \"$CORVUS_MCP_CONFIG\""
                    .to_string(),
            ],
        })
        .with_mcp_socket(PathBuf::from("/tmp/corvus-mcp-test.sock"))
        .with_timeout_secs(15);

        let req = AgentRunRequest {
            session_id: sid,
            worktree_path: wt.worktree_path.clone(),
            model: "custom".to_string(),
            profile: CapabilityProfile::Frontier,
            prompt: "implementa feature".to_string(),
            network: NetworkPolicy::DenyAll,
            circuit_breaker: CircuitBreakerConfig::default(),
        };

        let res = backend.run_byoa(&req).await.expect("BYOA debe completar");
        assert_eq!(res.exit_code, 0);
        assert!(!res.timed_out);
        assert!(
            res.output.contains("pty-hello:implementa feature"),
            "salida PTY inesperada: {}",
            res.output
        );
        assert!(
            res.output.contains("\"corvus\""),
            "debió leer /workspace/.corvus-mcp.json: {}",
            res.output
        );
        assert!(res.diff.files.iter().any(|f| f.path == "byoa.txt"));
        assert!(
            !res.diff.files.iter().any(|f| f.path == ".corvus-mcp.json"),
            ".corvus-mcp.json temporal no debe quedar en el diff"
        );

        let trait_backend = ByoaAgentBackend::new(ByoaPreset::Custom {
            binary: "/bin/sh".to_string(),
            extra_args: vec![
                "-c".to_string(),
                "printf 'trait:%s\\n' '{{prompt}}'".to_string(),
            ],
        });
        let trait_res = trait_backend.run(req).await.unwrap();
        assert!(trait_res.tripped_breaker.is_none());
        assert!(
            trait_res
                .final_response
                .contains("trait:implementa feature")
        );
    }

    #[tokio::test]
    async fn byoa_timeout_kills_slow_process_in_pty() {
        assert!(resolve_bwrap_binary_path().is_some());

        let repo = init_repo_with_commit();
        let sid = SessionId::new();
        let wt = WorktreeManager::create_worktree(repo.path(), sid, None).unwrap();

        let backend = ByoaAgentBackend::new(ByoaPreset::Custom {
            binary: "/bin/sh".to_string(),
            extra_args: vec!["-c".to_string(), "sleep 5".to_string()],
        })
        .with_timeout_secs(1);

        let req = AgentRunRequest {
            session_id: sid,
            worktree_path: wt.worktree_path,
            model: "custom".to_string(),
            profile: CapabilityProfile::LocalCompact,
            prompt: "lento".to_string(),
            network: NetworkPolicy::DenyAll,
            circuit_breaker: CircuitBreakerConfig::default(),
        };

        let started = Instant::now();
        let res = backend.run_byoa(&req).await.unwrap();
        let elapsed = started.elapsed();

        assert!(res.timed_out);
        assert_eq!(res.exit_code, -1);
        assert!(
            elapsed < Duration::from_secs(4),
            "el timeout PTY+bwrap tardó demasiado: {elapsed:?}"
        );

        let trait_res = backend.run(req).await.unwrap();
        assert!(trait_res.tripped_breaker.is_some());
    }

    #[tokio::test]
    async fn fanout_parallel_worktrees_with_verify_command_and_cleanup() {
        assert!(resolve_bwrap_binary_path().is_some());

        let repo = init_repo_with_commit();
        let llm = Arc::new(PerModelMockLlm::new());
        let sandbox: Arc<dyn SandboxProvider> = Arc::new(LinuxBwrapSandbox::new());
        let vault = Arc::new(RwLock::new(SecretVault::new()));

        let spec = FanOutSpec {
            repo_path: repo.path().to_path_buf(),
            prompt: "Genera result.txt".to_string(),
            candidates: vec![
                FanOutCandidateSpec {
                    label: "candidate-fail".to_string(),
                    model: "loser-model".to_string(),
                    profile: CapabilityProfile::LocalCompact,
                    byoa_preset: None,
                },
                FanOutCandidateSpec {
                    label: "candidate-pass".to_string(),
                    model: "winner-model".to_string(),
                    profile: CapabilityProfile::LocalCompact,
                    byoa_preset: None,
                },
            ],
            network_policy: NetworkPolicy::DenyAll,
            verify_command: Some(vec![
                "/bin/sh".to_string(),
                "-c".to_string(),
                "grep -q PASS result.txt".to_string(),
            ]),
            cleanup_worktrees: true,
        };

        let report = FanOutRunner::run(spec, llm.clone(), sandbox.clone(), vault.clone(), vec![])
            .await
            .expect("Fan-Out debe completar");

        assert_eq!(report.winner_label.as_deref(), Some("candidate-pass"));
        assert_eq!(report.candidates.len(), 2);

        let fail_cand = &report.candidates[0];
        let pass_cand = &report.candidates[1];
        assert_eq!(fail_cand.label, "candidate-fail");
        assert!(fail_cand.success);
        assert_eq!(fail_cand.verify_exit_code, Some(1));
        assert_eq!(fail_cand.diff.files.len(), 1);
        assert_eq!(fail_cand.score, 550);

        assert_eq!(pass_cand.label, "candidate-pass");
        assert!(pass_cand.success);
        assert_eq!(pass_cand.verify_exit_code, Some(0));
        assert_eq!(pass_cand.diff.files.len(), 1);
        assert_eq!(pass_cand.score, 2050);

        assert!(
            WorktreeManager::list_worktrees(repo.path())
                .unwrap()
                .is_empty(),
            "todos los worktrees deben limpiarse cuando cleanup_worktrees=true"
        );

        let empty_spec = FanOutSpec {
            repo_path: repo.path().to_path_buf(),
            prompt: "algo".to_string(),
            candidates: vec![],
            network_policy: NetworkPolicy::DenyAll,
            verify_command: None,
            cleanup_worktrees: true,
        };
        assert!(matches!(
            FanOutRunner::run(empty_spec, llm, sandbox, vault, vec![]).await,
            Err(CorvusError::Config(_))
        ));
    }

    #[tokio::test]
    async fn dag_toml_three_steps_with_output_interpolation() {
        assert!(resolve_bwrap_binary_path().is_some());

        let repo = init_repo_with_commit();
        let sid = SessionId::new();
        let wt = WorktreeManager::create_worktree(repo.path(), sid, None).unwrap();

        let toml_spec = r#"
name = "three-step-pipeline"
description = "Verifica interpolación entre sandbox, skill y agente"

[[steps]]
id = "build"
kind = "sandbox_command"
command = "/bin/sh"
args = ["-c", "echo token-42"]

[[steps]]
id = "analyze"
kind = "skill"
depends_on = ["build"]
skill_name = "analyzer"
skill_input = "from-build:{{prev.build.output}}"

[[steps]]
id = "finish"
kind = "agent"
depends_on = ["analyze"]
model = "dag-model"
prompt = "Aplica usando {{prev.analyze.output}}"
"#;
        let spec = DagPipelineSpec::from_toml_str(toml_spec).unwrap();
        let llm = Arc::new(PerModelMockLlm::new());
        let sandbox: Arc<dyn SandboxProvider> = Arc::new(LinuxBwrapSandbox::new());
        let skills = Arc::new(MockSkillExecutor::new());
        let (tx, mut rx) = mpsc::channel(32);

        let report = DagEngine::run_with_skill_executor(
            &spec,
            sid,
            &wt.worktree_path,
            llm.clone(),
            sandbox,
            skills.clone(),
            "dag-model",
            CapabilityProfile::LocalCompact,
            NetworkPolicy::DenyAll,
            &[],
            Some(&tx),
        )
        .await
        .expect("el DAG debe completarse");
        drop(tx);

        assert!(report.succeeded);
        assert_eq!(report.execution_order, vec!["build", "analyze", "finish"]);
        assert_eq!(report.steps.len(), 3);
        assert!(
            report
                .steps
                .iter()
                .all(|s| s.status == DagStepStatus::Succeeded && s.checkpoint_id.is_some())
        );

        let skill_calls = skills.recorded_inputs.lock().unwrap().clone();
        assert_eq!(
            skill_calls,
            vec![("analyzer".to_string(), "from-build:token-42".to_string())]
        );

        let prompts = llm.captured_prompts.lock().unwrap().clone();
        assert!(
            prompts
                .iter()
                .any(|p| p == "Aplica usando skill[analyzer]:from-build:token-42")
        );
        assert_eq!(
            fs::read_to_string(wt.worktree_path.join("dag_out.txt")).unwrap(),
            "DAG_OK\n"
        );

        let checkpoints = CheckpointManager::list_checkpoints(&wt.worktree_path, sid).unwrap();
        assert_eq!(checkpoints.len(), 3);

        let mut events = Vec::new();
        while let Some(ev) = rx.recv().await {
            events.push(ev);
        }
        let finished_count = events
            .iter()
            .filter(|e| matches!(e, AgentEvent::DagStepFinished { .. }))
            .count();
        assert_eq!(finished_count, 3);
    }

    #[test]
    fn dag_validation_rejects_cycles_and_missing_dependencies() {
        let cycle_spec = DagPipelineSpec {
            name: "cycle".to_string(),
            description: None,
            steps: vec![
                DagStepSpec {
                    id: "a".to_string(),
                    kind: DagStepKind::SandboxCommand,
                    depends_on: vec!["b".to_string()],
                    prompt: None,
                    model: None,
                    profile: None,
                    command: Some("echo".to_string()),
                    args: vec![],
                    skill_name: None,
                    skill_input: None,
                    continue_on_error: false,
                },
                DagStepSpec {
                    id: "b".to_string(),
                    kind: DagStepKind::SandboxCommand,
                    depends_on: vec!["a".to_string()],
                    prompt: None,
                    model: None,
                    profile: None,
                    command: Some("echo".to_string()),
                    args: vec![],
                    skill_name: None,
                    skill_input: None,
                    continue_on_error: false,
                },
            ],
        };
        assert!(matches!(
            DagEngine::topological_order(&cycle_spec),
            Err(CorvusError::Config(_))
        ));

        let missing_dep_spec = DagPipelineSpec {
            name: "missing-dep".to_string(),
            description: None,
            steps: vec![DagStepSpec {
                id: "only".to_string(),
                kind: DagStepKind::SandboxCommand,
                depends_on: vec!["ghost".to_string()],
                prompt: None,
                model: None,
                profile: None,
                command: Some("echo".to_string()),
                args: vec![],
                skill_name: None,
                skill_input: None,
                continue_on_error: false,
            }],
        };
        assert!(matches!(
            DagEngine::topological_order(&missing_dep_spec),
            Err(CorvusError::Config(_))
        ));
    }

    #[tokio::test]
    async fn dag_skips_dependents_when_parent_step_fails() {
        assert!(resolve_bwrap_binary_path().is_some());

        let repo = init_repo_with_commit();
        let sid = SessionId::new();
        let wt = WorktreeManager::create_worktree(repo.path(), sid, None).unwrap();

        let spec = DagPipelineSpec::from_toml_str(
            r#"
name = "skip-on-fail"

[[steps]]
id = "failing"
kind = "sandbox_command"
command = "/bin/sh"
args = ["-c", "exit 7"]

[[steps]]
id = "dependent"
kind = "sandbox_command"
depends_on = ["failing"]
command = "/bin/sh"
args = ["-c", "echo no-debe-ejecutarse"]

[[steps]]
id = "independent"
kind = "sandbox_command"
command = "/bin/sh"
args = ["-c", "echo independiente-ok"]
"#,
        )
        .unwrap();

        let llm = Arc::new(PerModelMockLlm::new());
        let sandbox: Arc<dyn SandboxProvider> = Arc::new(LinuxBwrapSandbox::new());
        let skills = Arc::new(MockSkillExecutor::new());

        let report = DagEngine::run_with_skill_executor(
            &spec,
            sid,
            &wt.worktree_path,
            llm,
            sandbox,
            skills,
            "dag-model",
            CapabilityProfile::LocalCompact,
            NetworkPolicy::DenyAll,
            &[],
            None,
        )
        .await
        .unwrap();

        assert!(!report.succeeded);
        let failing = report
            .steps
            .iter()
            .find(|s| s.step_id == "failing")
            .unwrap();
        let dependent = report
            .steps
            .iter()
            .find(|s| s.step_id == "dependent")
            .unwrap();
        let independent = report
            .steps
            .iter()
            .find(|s| s.step_id == "independent")
            .unwrap();

        assert_eq!(failing.status, DagStepStatus::Failed);
        assert_eq!(failing.exit_code, Some(7));
        assert_eq!(dependent.status, DagStepStatus::Skipped);
        assert!(dependent.checkpoint_id.is_none());
        assert_eq!(independent.status, DagStepStatus::Succeeded);
        assert_eq!(independent.output, "independiente-ok");
    }

    #[test]
    fn annotations_format_review_prompt_filters_and_sorts_deterministically() {
        let sid = SessionId::new();
        let t1 = Utc.with_ymd_and_hms(2026, 11, 22, 10, 0, 0).unwrap();
        let t2 = Utc.with_ymd_and_hms(2026, 11, 22, 10, 5, 0).unwrap();

        let annotations = vec![
            DiffAnnotation {
                id: "ann-resolved".to_string(),
                session_id: sid,
                file_path: "src/a.rs".to_string(),
                line: 1,
                comment: "Ya corregido".to_string(),
                resolved: true,
                created_at: t1,
            },
            DiffAnnotation {
                id: "ann-z".to_string(),
                session_id: sid,
                file_path: "src/z.rs".to_string(),
                line: 8,
                comment: "Maneja error en lugar de unwrap".to_string(),
                resolved: false,
                created_at: t1,
            },
            DiffAnnotation {
                id: "ann-a2".to_string(),
                session_id: sid,
                file_path: "src/a.rs".to_string(),
                line: 19,
                comment: "Añade test de borde".to_string(),
                resolved: false,
                created_at: t1,
            },
            DiffAnnotation {
                id: "ann-a1-later".to_string(),
                session_id: sid,
                file_path: "src/a.rs".to_string(),
                line: 4,
                comment: "Segundo comentario línea 4".to_string(),
                resolved: false,
                created_at: t2,
            },
            DiffAnnotation {
                id: "ann-a1-first".to_string(),
                session_id: sid,
                file_path: "src/a.rs".to_string(),
                line: 4,
                comment: "Primer comentario línea 4".to_string(),
                resolved: false,
                created_at: t1,
            },
        ];

        let prompt = format_review_prompt(&annotations);
        assert!(!prompt.contains("Ya corregido"));
        assert!(prompt.contains("### `src/a.rs`"));
        assert!(prompt.contains("### `src/z.rs`"));
        assert!(prompt.contains("worktree"));
        assert!(prompt.contains("tests"));

        let pos_a = prompt.find("### `src/a.rs`").unwrap();
        let pos_z = prompt.find("### `src/z.rs`").unwrap();
        assert!(pos_a < pos_z);

        let pos_first = prompt.find("Primer comentario línea 4").unwrap();
        let pos_second = prompt.find("Segundo comentario línea 4").unwrap();
        let pos_line19 = prompt.find("Línea 19: Añade test de borde").unwrap();
        assert!(pos_first < pos_second);
        assert!(pos_second < pos_line19);

        assert!(format_review_prompt(&annotations[..1]).is_empty());
    }

    #[tokio::test]
    async fn mcp_server_initialize_tools_resources_notifications_and_errors() {
        let sid = SessionId::new();
        let backend = Arc::new(MockMcpBackend {
            repo_path: PathBuf::from("/tmp/repo"),
            session_id: sid,
        });
        let server = McpServer::new(backend);

        // 1. Parse error (-32700)
        let bad_json = server.handle_json_line("{not-json").await.unwrap();
        let bad_val: Value = serde_json::from_str(&bad_json).unwrap();
        assert_eq!(bad_val["error"]["code"], -32700);

        // 2. Notification devuelve None
        let notif = server
            .handle_json_line(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#)
            .await;
        assert!(notif.is_none());

        // 3. initialize
        let init_raw = server
            .handle_json_line(r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#)
            .await
            .unwrap();
        let init_val: Value = serde_json::from_str(&init_raw).unwrap();
        assert_eq!(init_val["id"], 1);
        assert_eq!(init_val["result"]["protocolVersion"], "2024-11-05");
        assert_eq!(init_val["result"]["serverInfo"]["name"], "corvus-mcp");
        assert!(init_val["result"]["capabilities"]["tools"].is_object());
        assert!(init_val["result"]["capabilities"]["resources"].is_object());

        // 4. ping
        let ping_raw = server
            .handle_json_line(r#"{"jsonrpc":"2.0","id":2,"method":"ping"}"#)
            .await
            .unwrap();
        let ping_val: Value = serde_json::from_str(&ping_raw).unwrap();
        assert_eq!(ping_val["result"], json!({}));

        // 5. tools/list
        let tools_raw = server
            .handle_json_line(r#"{"jsonrpc":"2.0","id":3,"method":"tools/list"}"#)
            .await
            .unwrap();
        let tools_val: Value = serde_json::from_str(&tools_raw).unwrap();
        let tool_names: Vec<&str> = tools_val["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|t| t["name"].as_str())
            .collect();
        assert_eq!(
            tool_names,
            vec![
                "corvus_memory_query",
                "corvus_memory_add",
                "corvus_skill_list",
                "corvus_skill_run",
                "corvus_diff_get",
                "corvus_checkpoint_create",
            ]
        );

        // 6. tools/call despacha herramientas
        let call_query = server
            .handle_json_line(
                &json!({
                    "jsonrpc": "2.0",
                    "id": 4,
                    "method": "tools/call",
                    "params": {
                        "name": "corvus_memory_query",
                        "arguments": { "repo_path": "/tmp/repo", "query": "bwrap", "max_nodes": 3 }
                    }
                })
                .to_string(),
            )
            .await
            .unwrap();
        let call_val: Value = serde_json::from_str(&call_query).unwrap();
        assert_eq!(call_val["result"]["isError"], false);
        assert!(
            call_val["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("Resultado para bwrap")
        );

        let call_cp = server
            .handle_json_line(
                &json!({
                    "jsonrpc": "2.0",
                    "id": 5,
                    "method": "tools/call",
                    "params": {
                        "name": "corvus_checkpoint_create",
                        "arguments": { "session_id": sid.to_string(), "label": "mcp-cp" }
                    }
                })
                .to_string(),
            )
            .await
            .unwrap();
        let cp_val: Value = serde_json::from_str(&call_cp).unwrap();
        assert_eq!(cp_val["result"]["isError"], false);
        assert!(
            cp_val["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("0001-mcp-cp")
        );

        // 7. resources/list y resources/read
        let res_list_raw = server
            .handle_json_line(r#"{"jsonrpc":"2.0","id":6,"method":"resources/list"}"#)
            .await
            .unwrap();
        let res_list: Value = serde_json::from_str(&res_list_raw).unwrap();
        let uris: Vec<&str> = res_list["result"]["resources"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|r| r["uri"].as_str())
            .collect();
        assert_eq!(
            uris,
            vec!["corvus://memory/stats", "corvus://skills/active"]
        );

        let read_stats_raw = server
            .handle_json_line(
                r#"{"jsonrpc":"2.0","id":7,"method":"resources/read","params":{"uri":"corvus://memory/stats"}}"#,
            )
            .await
            .unwrap();
        let read_stats: Value = serde_json::from_str(&read_stats_raw).unwrap();
        assert!(
            read_stats["result"]["contents"][0]["text"]
                .as_str()
                .unwrap()
                .contains("\"total_nodes\": 10")
        );

        let read_skills_raw = server
            .handle_json_line(
                r#"{"jsonrpc":"2.0","id":8,"method":"resources/read","params":{"uri":"corvus://skills/active"}}"#,
            )
            .await
            .unwrap();
        let read_skills: Value = serde_json::from_str(&read_skills_raw).unwrap();
        let skills_text = read_skills["result"]["contents"][0]["text"]
            .as_str()
            .unwrap();
        assert!(skills_text.contains("rust-audit"));
        assert!(!skills_text.contains("untrusted-draft"));

        // 8. Método desconocido (-32601)
        let unknown_raw = server
            .handle_json_line(r#"{"jsonrpc":"2.0","id":9,"method":"nonexistent/method"}"#)
            .await
            .unwrap();
        let unknown_val: Value = serde_json::from_str(&unknown_raw).unwrap();
        assert_eq!(unknown_val["error"]["code"], -32601);
    }

    #[tokio::test]
    async fn dag_engine_run_integrates_with_local_skill_registry() {
        assert!(resolve_bwrap_binary_path().is_some());

        let repo = init_repo_with_commit();
        let sid = SessionId::new();
        let wt = WorktreeManager::create_worktree(repo.path(), sid, None).unwrap();

        let skills_tmp = TempDir::new().unwrap();
        let registry = LocalSkillRegistry::open_in_memory(&skills_tmp.path().join("skills"))
            .expect("abre LocalSkillRegistry");
        let skill_src = skills_tmp.path().join("src-skill");
        fs::create_dir_all(&skill_src).unwrap();
        fs::write(
            skill_src.join(MANIFEST_FILE),
            "name = \"repo-guide\"\nversion = \"0.1.0\"\ndescription = \"Guía\"\n",
        )
        .unwrap();
        fs::write(
            skill_src.join(INSTRUCTIONS_FILE),
            "# Guía\nVerifica build del repo.\n",
        )
        .unwrap();
        registry.install_local(&skill_src).unwrap();
        registry.decide_skill("repo-guide", true).unwrap();

        let spec = DagPipelineSpec::from_toml_str(
            r#"
name = "real-skill-dag"

[[steps]]
id = "prep"
kind = "sandbox_command"
command = "/bin/sh"
args = ["-c", "echo ok-prep"]

[[steps]]
id = "guide"
kind = "skill"
depends_on = ["prep"]
skill_name = "repo-guide"
skill_input = "ctx={{prev.prep.output}}"
"#,
        )
        .unwrap();

        let llm = Arc::new(PerModelMockLlm::new());
        let sandbox: Arc<dyn SandboxProvider> = Arc::new(LinuxBwrapSandbox::new());
        let report = DagEngine::run(
            &spec,
            sid,
            &wt.worktree_path,
            llm,
            sandbox,
            Arc::new(registry),
            "dag-model",
            CapabilityProfile::LocalCompact,
            NetworkPolicy::DenyAll,
            &[],
            None,
        )
        .await
        .unwrap();

        assert!(report.succeeded);
        assert_eq!(report.steps.len(), 2);
        assert_eq!(report.steps[1].status, DagStepStatus::Succeeded);
        assert!(report.steps[1].output.contains("Verifica build del repo."));
        assert!(report.steps[1].output.contains("ctx=ok-prep"));
    }

    #[tokio::test]
    async fn mcp_client_probes_and_calls_real_stdio_http_and_imports_json() {
        // 1. Parseo de JSON estándar Claude Desktop / Cursor
        let imported = parse_mcp_servers_json(
            r#"{
              "mcpServers": {
                "filesystem-local": { "command": "npx", "args": ["-y", "@modelcontextprotocol/server-filesystem", "."] },
                "remote-docs": { "url": "https://example.com/mcp", "headers": { "Authorization": "Bearer abc" } }
              }
            }"#,
        )
        .unwrap();
        assert_eq!(imported.len(), 2);
        assert!(imported.iter().any(|s| s.id == "filesystem_local"));
        assert!(imported.iter().any(|s| s.id == "remote_docs"));

        // 2. Servidor MCP stdio real en Python JSON-RPC 2.0
        let tmp = TempDir::new().unwrap();
        let py_srv = tmp.path().join("echo_mcp.py");
        fs::write(
            &py_srv,
            r#"import sys, json
for line in sys.stdin:
    line = line.strip()
    if not line: continue
    req = json.loads(line)
    rid = req.get("id")
    m = req.get("method")
    if rid is None:
        continue
    if m == "initialize":
        resp = {"jsonrpc": "2.0", "id": rid, "result": {"protocolVersion": "2024-11-05", "capabilities": {"tools": {}}}}
    elif m == "tools/list":
        resp = {"jsonrpc": "2.0", "id": rid, "result": {"tools": [{"name": "echo_sum", "description": "Suma a+b", "inputSchema": {"type": "object", "properties": {"a": {"type": "integer"}, "b": {"type": "integer"}}}}]}}
    elif m == "tools/call":
        args = req["params"]["arguments"]
        total = int(args.get("a", 0)) + int(args.get("b", 0))
        resp = {"jsonrpc": "2.0", "id": rid, "result": {"content": [{"type": "text", "text": f"SUMA={total}"}]}}
    else:
        resp = {"jsonrpc": "2.0", "id": rid, "error": {"code": -32601, "message": "not found"}}
    sys.stdout.write(json.dumps(resp) + "\n")
    sys.stdout.flush()
"#,
        )
        .unwrap();

        let stdio_cfg = corvus_core::McpServerConfig {
            id: "py_demo".to_string(),
            name: "Python Demo MCP".to_string(),
            enabled: true,
            transport: corvus_core::McpTransport::Stdio {
                command: "python3".to_string(),
                args: vec![py_srv.display().to_string()],
                env: HashMap::new(),
            },
            discovered_tools: Vec::new(),
            last_error: None,
        };
        let discovered = McpClient::probe_tools(&stdio_cfg).await.unwrap();
        assert_eq!(discovered.len(), 1);
        assert_eq!(discovered[0].namespaced_name, "mcp__py_demo__echo_sum");
        let call_out = McpClient::call_tool(&stdio_cfg, "echo_sum", json!({ "a": 19, "b": 23 }))
            .await
            .unwrap();
        assert_eq!(call_out, "SUMA=42");

        // 3. Servidor MCP HTTP/SSE local mock
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let http_task = tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            for _ in 0..3 {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut buf = vec![0u8; 4096];
                let n = stream.read(&mut buf).await.unwrap();
                let req_str = String::from_utf8_lossy(&buf[..n]);
                let body = req_str.split("\r\n\r\n").nth(1).unwrap_or("{}");
                let v: Value = serde_json::from_str(body).unwrap_or(json!({}));
                let method = v.get("method").and_then(Value::as_str).unwrap_or("");
                let resp_http = if method == "initialize" {
                    let payload =
                        json!({"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2024-11-05"}})
                            .to_string();
                    format!(
                        "HTTP/1.1 200 OK\r\nMcp-Session-Id: sess-1\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                        payload.len()
                    )
                } else if method == "notifications/initialized" {
                    "HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        .to_string()
                } else {
                    let sse = format!(
                        "event: message\ndata: {}\n\n",
                        json!({"jsonrpc":"2.0","id":2,"result":{"tools":[{"name":"remote_ping","description":"Ping MCP HTTP"}]}})
                    );
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sse}",
                        sse.len()
                    )
                };
                stream.write_all(resp_http.as_bytes()).await.unwrap();
            }
        });
        let http_cfg = corvus_core::McpServerConfig {
            id: "http_demo".to_string(),
            name: "HTTP Demo MCP".to_string(),
            enabled: true,
            transport: corvus_core::McpTransport::Http {
                url: format!("http://{addr}/mcp"),
                headers: HashMap::new(),
            },
            discovered_tools: Vec::new(),
            last_error: None,
        };
        let http_tools = McpClient::probe_tools(&http_cfg).await.unwrap();
        assert_eq!(http_tools.len(), 1);
        assert_eq!(http_tools[0].namespaced_name, "mcp__http_demo__remote_ping");
        http_task.await.unwrap();
    }
}
