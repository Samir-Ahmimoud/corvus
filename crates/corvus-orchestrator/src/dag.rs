//! Motor de ejecución determinista de pipelines DAG declarativos en TOML.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use async_trait::async_trait;
use corvus_core::{
    AgentEvent, AgentRunRequest, CapabilityProfile, CircuitBreakerConfig, CorvusError,
    DagPipelineSpec, DagRunReport, DagStepKind, DagStepResult, DagStepSpec, DagStepStatus,
    LlmProvider, NetworkPolicy, ResourceLimits, Result, SandboxExecRequest, SandboxProvider,
    SessionId, SkillExecOutput,
};
use corvus_git::CheckpointManager;
use corvus_llm::{NativeAgentLoop, WorktreeToolExecutor, default_tools};
use corvus_skills::LocalSkillRegistry;
use petgraph::algo::toposort;
use petgraph::graph::DiGraph;
use tokio::sync::mpsc;
use uuid::Uuid;

/// Reglas base aplicadas a pasos `DagStepKind::Agent` en el runtime nativo.
const DEFAULT_DAG_SYSTEM_RULES: &str = "Eres corvus ejecutando un paso de pipeline DAG sobre un Git worktree aislado. Inspecciona lo necesario, realiza los cambios solicitados y verifica resultados antes de responder.";

/// Abstracción para ejecutar skills dentro de [`DagEngine`], permitiendo probar pasos
/// de tipo `Skill` sin acoplarse al almacenamiento concreto en disco.
#[async_trait]
pub trait DagSkillExecutor: Send + Sync {
    /// Ejecuta una skill por nombre con entrada textual y contexto opcional de worktree/sandbox.
    async fn execute_skill(
        &self,
        name: &str,
        input: &str,
        worktree_path: Option<&Path>,
        sandbox: Option<&dyn SandboxProvider>,
    ) -> Result<SkillExecOutput>;
}

#[async_trait]
impl DagSkillExecutor for LocalSkillRegistry {
    async fn execute_skill(
        &self,
        name: &str,
        input: &str,
        worktree_path: Option<&Path>,
        sandbox: Option<&dyn SandboxProvider>,
    ) -> Result<SkillExecOutput> {
        LocalSkillRegistry::execute_skill(self, name, input, worktree_path, sandbox).await
    }
}

/// Motor de validación topológica y ejecución secuencial con shadow checkpoints para DAGs.
#[derive(Debug, Clone, Copy, Default)]
pub struct DagEngine;

impl DagEngine {
    /// Crea una instancia de [`DagEngine`].
    #[must_use]
    pub const fn new() -> Self {
        Self
    }

    /// Valida la integridad del grafo y calcula un orden topológico válido de índices de `spec.steps`.
    pub fn topological_order(spec: &DagPipelineSpec) -> Result<Vec<usize>> {
        if spec.name.trim().is_empty() {
            return Err(CorvusError::Config(
                "El nombre del pipeline DAG no puede estar vacío".to_string(),
            ));
        }
        if spec.steps.is_empty() {
            return Err(CorvusError::Config(
                "El pipeline DAG debe definir al menos un paso".to_string(),
            ));
        }

        let mut id_to_idx = HashMap::with_capacity(spec.steps.len());
        for (idx, step) in spec.steps.iter().enumerate() {
            if step.id.trim().is_empty() {
                return Err(CorvusError::Config(format!(
                    "El paso en índice {idx} tiene un 'id' vacío"
                )));
            }
            if id_to_idx.insert(step.id.clone(), idx).is_some() {
                return Err(CorvusError::Config(format!(
                    "ID de paso duplicado en el pipeline DAG: '{}'",
                    step.id
                )));
            }
        }

        let mut graph = DiGraph::<usize, ()>::with_capacity(spec.steps.len(), spec.steps.len());
        let nodes: Vec<_> = (0..spec.steps.len())
            .map(|idx| graph.add_node(idx))
            .collect();

        for (step_idx, step) in spec.steps.iter().enumerate() {
            for dep_id in &step.depends_on {
                let Some(&dep_idx) = id_to_idx.get(dep_id) else {
                    return Err(CorvusError::Config(format!(
                        "El paso '{}' depende de '{}' que no existe en el pipeline DAG",
                        step.id, dep_id
                    )));
                };
                graph.add_edge(nodes[dep_idx], nodes[step_idx], ());
            }
        }

        let sorted = toposort(&graph, None).map_err(|_| {
            CorvusError::Config("El pipeline DAG contiene un ciclo de dependencias".to_string())
        })?;

        Ok(sorted.into_iter().map(|node| graph[node]).collect())
    }

    /// Ejecuta un pipeline DAG validado sobre un worktree usando [`LocalSkillRegistry`].
    #[allow(clippy::too_many_arguments)]
    pub async fn run(
        spec: &DagPipelineSpec,
        session_id: SessionId,
        worktree_path: &Path,
        llm_provider: Arc<dyn LlmProvider>,
        sandbox: Arc<dyn SandboxProvider>,
        skills: Arc<LocalSkillRegistry>,
        default_model: &str,
        default_profile: CapabilityProfile,
        network_policy: NetworkPolicy,
        memory_snippets: &[String],
        events: Option<&mpsc::Sender<AgentEvent>>,
    ) -> Result<DagRunReport> {
        let skill_executor: Arc<dyn DagSkillExecutor> = skills;
        Self::run_with_skill_executor(
            spec,
            session_id,
            worktree_path,
            llm_provider,
            sandbox,
            skill_executor,
            default_model,
            default_profile,
            network_policy,
            memory_snippets,
            events,
        )
        .await
    }

    /// Variante genérica de [`Self::run`] parametrizada por [`DagSkillExecutor`].
    #[allow(clippy::too_many_arguments)]
    pub async fn run_with_skill_executor(
        spec: &DagPipelineSpec,
        session_id: SessionId,
        worktree_path: &Path,
        llm_provider: Arc<dyn LlmProvider>,
        sandbox: Arc<dyn SandboxProvider>,
        skills: Arc<dyn DagSkillExecutor>,
        default_model: &str,
        default_profile: CapabilityProfile,
        network_policy: NetworkPolicy,
        memory_snippets: &[String],
        events: Option<&mpsc::Sender<AgentEvent>>,
    ) -> Result<DagRunReport> {
        let order = Self::topological_order(spec)?;
        let run_id = Uuid::new_v4().to_string();
        let total_start = Instant::now();
        let execution_order: Vec<String> = order
            .iter()
            .map(|&idx| spec.steps[idx].id.clone())
            .collect();

        let mut prev_outputs: HashMap<String, String> = HashMap::with_capacity(order.len());
        let mut blocked_dependents: HashSet<String> = HashSet::new();
        let mut results: Vec<DagStepResult> = Vec::with_capacity(order.len());

        for &step_idx in &order {
            let step = &spec.steps[step_idx];
            if step
                .depends_on
                .iter()
                .any(|dep_id| blocked_dependents.contains(dep_id))
            {
                blocked_dependents.insert(step.id.clone());
                let skipped = DagStepResult {
                    step_id: step.id.clone(),
                    kind: step.kind,
                    status: DagStepStatus::Skipped,
                    checkpoint_id: None,
                    output: String::new(),
                    exit_code: None,
                    duration_ms: 0,
                    error: Some(
                        "Omitido porque una dependencia previa falló o fue omitida".to_string(),
                    ),
                };
                emit_event(
                    events,
                    AgentEvent::DagStepFinished {
                        pipeline: spec.name.clone(),
                        step_id: step.id.clone(),
                        status: DagStepStatus::Skipped,
                    },
                )
                .await;
                results.push(skipped);
                continue;
            }

            let step_start = Instant::now();
            let checkpoint = CheckpointManager::create_checkpoint_async(
                worktree_path.to_path_buf(),
                session_id,
                format!("dag-{}", step.id),
            )
            .await?;

            emit_event(
                events,
                AgentEvent::CheckpointCreated {
                    checkpoint_id: checkpoint.id.clone(),
                    label: checkpoint.label.clone(),
                    tree_hash: checkpoint.tree_hash.clone(),
                },
            )
            .await;

            let outcome = execute_step(
                step,
                session_id,
                worktree_path,
                &llm_provider,
                &sandbox,
                &skills,
                default_model,
                default_profile,
                &network_policy,
                memory_snippets,
                &prev_outputs,
                events,
            )
            .await;

            if outcome.status == DagStepStatus::Failed && !step.continue_on_error {
                blocked_dependents.insert(step.id.clone());
            }

            prev_outputs.insert(step.id.clone(), outcome.output.clone());
            emit_event(
                events,
                AgentEvent::DagStepFinished {
                    pipeline: spec.name.clone(),
                    step_id: step.id.clone(),
                    status: outcome.status,
                },
            )
            .await;

            results.push(DagStepResult {
                step_id: step.id.clone(),
                kind: step.kind,
                status: outcome.status,
                checkpoint_id: Some(checkpoint.id),
                output: outcome.output,
                exit_code: outcome.exit_code,
                duration_ms: u64::try_from(step_start.elapsed().as_millis()).unwrap_or(u64::MAX),
                error: outcome.error,
            });
        }

        let succeeded = results
            .iter()
            .all(|step| step.status == DagStepStatus::Succeeded);
        let total_duration_ms =
            u64::try_from(total_start.elapsed().as_millis()).unwrap_or(u64::MAX);

        Ok(DagRunReport {
            run_id,
            pipeline_name: spec.name.clone(),
            session_id,
            succeeded,
            execution_order,
            steps: results,
            total_duration_ms,
        })
    }
}

struct StepOutcome {
    status: DagStepStatus,
    output: String,
    exit_code: Option<i32>,
    error: Option<String>,
}

#[allow(clippy::too_many_arguments)]
async fn execute_step(
    step: &DagStepSpec,
    session_id: SessionId,
    worktree_path: &Path,
    llm_provider: &Arc<dyn LlmProvider>,
    sandbox: &Arc<dyn SandboxProvider>,
    skills: &Arc<dyn DagSkillExecutor>,
    default_model: &str,
    default_profile: CapabilityProfile,
    network_policy: &NetworkPolicy,
    memory_snippets: &[String],
    prev_outputs: &HashMap<String, String>,
    events: Option<&mpsc::Sender<AgentEvent>>,
) -> StepOutcome {
    match step.kind {
        DagStepKind::Agent => {
            let Some(raw_prompt) = step
                .prompt
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                return StepOutcome {
                    status: DagStepStatus::Failed,
                    output: String::new(),
                    exit_code: None,
                    error: Some(format!(
                        "El paso agent '{}' requiere el campo 'prompt'",
                        step.id
                    )),
                };
            };

            let prompt = interpolate_prev_outputs(raw_prompt, prev_outputs);
            let model = step
                .model
                .clone()
                .unwrap_or_else(|| default_model.to_string());
            let profile = step.profile.unwrap_or(default_profile);

            let executor = Arc::new(WorktreeToolExecutor::new(
                worktree_path.to_path_buf(),
                Arc::clone(sandbox),
                network_policy.clone(),
                ResourceLimits::default(),
            ));
            let agent = NativeAgentLoop::new(Arc::clone(llm_provider), executor);
            let req = AgentRunRequest {
                session_id,
                worktree_path: worktree_path.to_path_buf(),
                model,
                profile,
                prompt,
                network: network_policy.clone(),
                circuit_breaker: CircuitBreakerConfig::default(),
            };

            match agent
                .run(
                    &req,
                    DEFAULT_DAG_SYSTEM_RULES,
                    memory_snippets,
                    &[],
                    &default_tools(),
                    events,
                )
                .await
            {
                Ok(res) if res.tripped_breaker.is_none() => StepOutcome {
                    status: DagStepStatus::Succeeded,
                    output: res.final_response,
                    exit_code: None,
                    error: None,
                },
                Ok(res) => StepOutcome {
                    status: DagStepStatus::Failed,
                    output: res.final_response,
                    exit_code: None,
                    error: res.tripped_breaker,
                },
                Err(err) => StepOutcome {
                    status: DagStepStatus::Failed,
                    output: String::new(),
                    exit_code: None,
                    error: Some(err.to_string()),
                },
            }
        }
        DagStepKind::SandboxCommand => {
            let Some(command) = step
                .command
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                return StepOutcome {
                    status: DagStepStatus::Failed,
                    output: String::new(),
                    exit_code: None,
                    error: Some(format!(
                        "El paso sandbox_command '{}' requiere el campo 'command'",
                        step.id
                    )),
                };
            };

            let args: Vec<String> = step
                .args
                .iter()
                .map(|arg| interpolate_prev_outputs(arg, prev_outputs))
                .collect();

            let req = SandboxExecRequest {
                worktree_path: worktree_path.to_path_buf(),
                command: command.to_string(),
                args,
                env: HashMap::new(),
                network: network_policy.clone(),
                limits: ResourceLimits::default(),
            };

            match sandbox.execute(req).await {
                Ok(out) => {
                    let combined = combine_sandbox_output(&out.stdout, &out.stderr);
                    let code = if out.timed_out { -1 } else { out.exit_code };
                    if !out.timed_out && out.exit_code == 0 {
                        StepOutcome {
                            status: DagStepStatus::Succeeded,
                            output: combined,
                            exit_code: Some(code),
                            error: None,
                        }
                    } else {
                        let reason = if out.timed_out {
                            "Tiempo de espera agotado ejecutando comando en sandbox".to_string()
                        } else {
                            format!("El comando '{command}' finalizó con código {code}")
                        };
                        StepOutcome {
                            status: DagStepStatus::Failed,
                            output: combined,
                            exit_code: Some(code),
                            error: Some(reason),
                        }
                    }
                }
                Err(err) => StepOutcome {
                    status: DagStepStatus::Failed,
                    output: String::new(),
                    exit_code: Some(-1),
                    error: Some(err.to_string()),
                },
            }
        }
        DagStepKind::Skill => {
            let Some(skill_name) = step
                .skill_name
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                return StepOutcome {
                    status: DagStepStatus::Failed,
                    output: String::new(),
                    exit_code: None,
                    error: Some(format!(
                        "El paso skill '{}' requiere el campo 'skill_name'",
                        step.id
                    )),
                };
            };

            let input = step
                .skill_input
                .as_deref()
                .map(|raw| interpolate_prev_outputs(raw, prev_outputs))
                .unwrap_or_default();

            match skills
                .execute_skill(
                    skill_name,
                    &input,
                    Some(worktree_path),
                    Some(sandbox.as_ref()),
                )
                .await
            {
                Ok(out) => {
                    if out.exit_code == 0 {
                        StepOutcome {
                            status: DagStepStatus::Succeeded,
                            output: out.output,
                            exit_code: Some(out.exit_code),
                            error: None,
                        }
                    } else {
                        StepOutcome {
                            status: DagStepStatus::Failed,
                            output: out.output,
                            exit_code: Some(out.exit_code),
                            error: Some(format!(
                                "La skill '{skill_name}' finalizó con código {}",
                                out.exit_code
                            )),
                        }
                    }
                }
                Err(err) => StepOutcome {
                    status: DagStepStatus::Failed,
                    output: String::new(),
                    exit_code: None,
                    error: Some(err.to_string()),
                },
            }
        }
    }
}

/// Interpola placeholders `{{prev.<id>.output}}` en una sola pasada para evitar sustituciones en cadena.
fn interpolate_prev_outputs(template: &str, prev_outputs: &HashMap<String, String>) -> String {
    const PREFIX: &str = "{{prev.";
    const SUFFIX: &str = ".output}}";

    let mut out = String::with_capacity(template.len());
    let mut rest = template;

    while let Some(start) = rest.find(PREFIX) {
        out.push_str(&rest[..start]);
        let after_prefix = &rest[start + PREFIX.len()..];
        if let Some(end) = after_prefix.find(SUFFIX) {
            let step_id = &after_prefix[..end];
            if !step_id.is_empty()
                && !step_id.contains("{{")
                && let Some(value) = prev_outputs.get(step_id)
            {
                out.push_str(value);
                rest = &after_prefix[end + SUFFIX.len()..];
                continue;
            }
        }
        out.push_str(PREFIX);
        rest = after_prefix;
    }

    out.push_str(rest);
    out
}

fn combine_sandbox_output(stdout: &str, stderr: &str) -> String {
    let out_trim = stdout.trim_end();
    let err_trim = stderr.trim_end();
    match (out_trim.is_empty(), err_trim.is_empty()) {
        (true, true) => String::new(),
        (false, true) => out_trim.to_string(),
        (true, false) => err_trim.to_string(),
        (false, false) => format!("{out_trim}\n{err_trim}"),
    }
}

async fn emit_event(events: Option<&mpsc::Sender<AgentEvent>>, event: AgentEvent) {
    if let Some(tx) = events {
        let _ = tx.send(event).await;
    }
}
