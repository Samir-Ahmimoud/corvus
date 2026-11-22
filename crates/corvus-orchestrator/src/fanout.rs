//! Orquestación paralela Fan-Out ("Best-of-N") sobre N Git worktrees aislados.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Instant;

use corvus_core::{
    AgentRunRequest, CircuitBreakerConfig, CorvusError, DiffSummary, FanOutCandidateResult,
    FanOutCandidateSpec, FanOutReport, FanOutSpec, LlmProvider, ResourceLimits, Result,
    SandboxExecRequest, SandboxProvider, SessionId,
};
use corvus_git::WorktreeManager;
use corvus_llm::{NativeAgentLoop, WorktreeToolExecutor, default_tools};
use corvus_sandbox::SecretVault;
use tokio::sync::RwLock;
use tokio::task::JoinSet;
use uuid::Uuid;

use crate::byoa::ByoaAgentBackend;

/// Máximo de candidatos paralelos permitidos en una ejecución Fan-Out.
const MAX_FANOUT_CANDIDATES: usize = 8;

/// Reglas base aplicadas a candidatos ejecutados mediante el runtime nativo.
const DEFAULT_FANOUT_SYSTEM_RULES: &str = "Eres corvus, un agente de ingeniería de software seguro operando sobre un Git worktree aislado. Usa las herramientas disponibles para implementar la solución solicitada y verifica tus cambios en el sandbox antes de responder.";

/// Ejecutor de carreras paralelas Fan-Out ("Best-of-N").
#[derive(Debug, Clone, Copy, Default)]
pub struct FanOutRunner;

impl FanOutRunner {
    /// Crea una instancia de [`FanOutRunner`].
    #[must_use]
    pub const fn new() -> Self {
        Self
    }

    /// Ejecuta hasta 8 candidatos en paralelo sobre worktrees aislados y selecciona el ganador.
    pub async fn run(
        spec: FanOutSpec,
        llm_provider: Arc<dyn LlmProvider>,
        sandbox: Arc<dyn SandboxProvider>,
        vault: Arc<RwLock<SecretVault>>,
        memory_snippets: Vec<String>,
    ) -> Result<FanOutReport> {
        validate_fanout_spec(&spec)?;

        let run_id = Uuid::new_v4().to_string();
        let total_start = Instant::now();
        let shared_memory = Arc::new(memory_snippets);

        let mut prepared = Vec::with_capacity(spec.candidates.len());
        for (idx, candidate) in spec.candidates.iter().cloned().enumerate() {
            let session_id = SessionId::new();
            let wt_res =
                WorktreeManager::create_worktree_async(spec.repo_path.clone(), session_id, None)
                    .await;
            prepared.push((idx, candidate, session_id, wt_res));
        }

        let mut indexed_results = Vec::with_capacity(spec.candidates.len());
        let mut join_set = JoinSet::new();
        for (idx, candidate, session_id, wt_res) in prepared {
            let wt = match wt_res {
                Ok(info) => info,
                Err(err) => {
                    let backend = candidate_backend_name(&candidate);
                    indexed_results.push((
                        idx,
                        FanOutCandidateResult {
                            label: candidate.label,
                            session_id,
                            branch_name: String::new(),
                            worktree_path: std::path::PathBuf::new(),
                            backend,
                            success: false,
                            final_response: String::new(),
                            total_tokens: 0,
                            duration_ms: 0,
                            verify_exit_code: None,
                            verify_output: None,
                            diff: DiffSummary::default(),
                            score: -1000,
                            error: Some(err.to_string()),
                        },
                    ));
                    continue;
                }
            };

            let prompt = spec.prompt.clone();
            let network_policy = spec.network_policy.clone();
            let verify_command = spec.verify_command.clone();
            let llm = Arc::clone(&llm_provider);
            let sbx = Arc::clone(&sandbox);
            let vlt = Arc::clone(&vault);
            let mem = Arc::clone(&shared_memory);

            join_set.spawn(async move {
                let res = run_candidate(
                    wt,
                    prompt,
                    network_policy,
                    verify_command,
                    candidate,
                    llm,
                    sbx,
                    vlt,
                    mem,
                )
                .await;
                (idx, res)
            });
        }

        while let Some(joined) = join_set.join_next().await {
            let (idx, candidate_result) = joined.map_err(|e| {
                CorvusError::Sandbox(format!("Fallo en tarea paralela Fan-Out: {e}"))
            })?;
            indexed_results.push((idx, candidate_result));
        }

        indexed_results.sort_by_key(|(idx, _)| *idx);
        let candidates: Vec<FanOutCandidateResult> =
            indexed_results.into_iter().map(|(_, res)| res).collect();

        if spec.cleanup_worktrees {
            for cand in &candidates {
                if !cand.worktree_path.as_os_str().is_empty()
                    && let Err(err) = WorktreeManager::remove_worktree_async(
                        spec.repo_path.clone(),
                        cand.worktree_path.clone(),
                        (!cand.branch_name.is_empty()).then(|| cand.branch_name.clone()),
                        true,
                    )
                    .await
                {
                    tracing::warn!(
                        session_id = %cand.session_id,
                        worktree = %cand.worktree_path.display(),
                        error = %err,
                        "No se pudo limpiar el worktree temporal tras Fan-Out"
                    );
                }
            }
        }

        let winner_label = select_winner(&candidates);
        let total_duration_ms =
            u64::try_from(total_start.elapsed().as_millis()).unwrap_or(u64::MAX);

        Ok(FanOutReport {
            run_id,
            prompt: spec.prompt,
            winner_label,
            candidates,
            total_duration_ms,
        })
    }
}

fn validate_fanout_spec(spec: &FanOutSpec) -> Result<()> {
    if !spec.repo_path.is_dir() {
        return Err(CorvusError::Git(format!(
            "El repositorio indicado para Fan-Out no existe o no es un directorio: {}",
            spec.repo_path.display()
        )));
    }
    if spec.prompt.trim().is_empty() {
        return Err(CorvusError::Config(
            "El prompt de Fan-Out no puede estar vacío".to_string(),
        ));
    }
    if spec.candidates.is_empty() {
        return Err(CorvusError::Config(
            "Fan-Out requiere al menos un candidato".to_string(),
        ));
    }
    if spec.candidates.len() > MAX_FANOUT_CANDIDATES {
        return Err(CorvusError::Config(format!(
            "Fan-Out admite como máximo {MAX_FANOUT_CANDIDATES} candidatos (recibidos {})",
            spec.candidates.len()
        )));
    }

    let mut seen_labels = HashSet::with_capacity(spec.candidates.len());
    for candidate in &spec.candidates {
        if candidate.label.trim().is_empty() {
            return Err(CorvusError::Config(
                "Cada candidato de Fan-Out debe tener una etiqueta 'label' no vacía".to_string(),
            ));
        }
        if !seen_labels.insert(candidate.label.as_str()) {
            return Err(CorvusError::Config(format!(
                "Etiqueta de candidato duplicada en Fan-Out: '{}'",
                candidate.label
            )));
        }
    }

    if let Some(cmd) = &spec.verify_command
        && let Some(bin) = cmd.first()
        && bin.trim().is_empty()
    {
        return Err(CorvusError::Config(
            "El comando de verificación de Fan-Out no puede estar vacío".to_string(),
        ));
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn run_candidate(
    wt: corvus_core::WorktreeInfo,
    prompt: String,
    network_policy: corvus_core::NetworkPolicy,
    verify_command: Option<Vec<String>>,
    candidate: FanOutCandidateSpec,
    llm_provider: Arc<dyn LlmProvider>,
    sandbox: Arc<dyn SandboxProvider>,
    vault: Arc<RwLock<SecretVault>>,
    memory_snippets: Arc<Vec<String>>,
) -> FanOutCandidateResult {
    let started = Instant::now();
    let session_id = wt.session_id;

    let req = AgentRunRequest {
        session_id,
        worktree_path: wt.worktree_path.clone(),
        model: candidate.model.clone(),
        profile: candidate.profile,
        prompt,
        network: network_policy.clone(),
        circuit_breaker: CircuitBreakerConfig::default(),
    };

    let backend_name = candidate_backend_name(&candidate);
    let (success, final_response, total_tokens, error) = match candidate.byoa_preset {
        Some(preset) => {
            let backend = ByoaAgentBackend::new(preset).with_vault(vault);
            match backend.run_byoa(&req).await {
                Ok(out) => {
                    let ok = !out.timed_out && out.exit_code == 0;
                    let err_msg = if out.timed_out {
                        Some("Tiempo de espera agotado en agente BYOA".to_string())
                    } else if out.exit_code != 0 {
                        Some(format!("Agente BYOA finalizó con código {}", out.exit_code))
                    } else {
                        None
                    };
                    (ok, out.output, 0, err_msg)
                }
                Err(err) => (false, String::new(), 0, Some(err.to_string())),
            }
        }
        None => {
            let executor = Arc::new(WorktreeToolExecutor::new(
                wt.worktree_path.clone(),
                Arc::clone(&sandbox),
                network_policy.clone(),
                ResourceLimits::default(),
            ));
            let agent = NativeAgentLoop::new(llm_provider, executor);
            match agent
                .run(
                    &req,
                    DEFAULT_FANOUT_SYSTEM_RULES,
                    memory_snippets.as_slice(),
                    &[],
                    &default_tools(),
                    None,
                )
                .await
            {
                Ok(run_res) => {
                    let ok = run_res.tripped_breaker.is_none();
                    (
                        ok,
                        run_res.final_response,
                        run_res.total_tokens,
                        run_res.tripped_breaker,
                    )
                }
                Err(err) => (false, String::new(), 0, Some(err.to_string())),
            }
        }
    };

    let (verify_exit_code, verify_output) = match verify_command {
        Some(cmd) if !cmd.is_empty() => {
            let verify_req = SandboxExecRequest {
                worktree_path: wt.worktree_path.clone(),
                command: cmd[0].clone(),
                args: cmd[1..].to_vec(),
                env: HashMap::new(),
                network: network_policy,
                limits: ResourceLimits::default(),
            };
            match sandbox.execute(verify_req).await {
                Ok(out) => {
                    let code = if out.timed_out { -1 } else { out.exit_code };
                    let combined = combine_sandbox_output(&out.stdout, &out.stderr);
                    (Some(code), Some(combined))
                }
                Err(err) => (
                    Some(-1),
                    Some(format!("Error ejecutando verificación en sandbox: {err}")),
                ),
            }
        }
        _ => (None, None),
    };

    let diff = WorktreeManager::diff_async(wt.worktree_path.clone())
        .await
        .unwrap_or_default();

    let score = compute_candidate_score(success, verify_exit_code, &diff, total_tokens);

    let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);

    FanOutCandidateResult {
        label: candidate.label,
        session_id,
        branch_name: wt.branch_name,
        worktree_path: wt.worktree_path,
        backend: backend_name,
        success,
        final_response,
        total_tokens,
        duration_ms,
        verify_exit_code,
        verify_output,
        diff,
        score,
        error,
    }
}

fn candidate_backend_name(candidate: &FanOutCandidateSpec) -> String {
    match &candidate.byoa_preset {
        Some(preset) => format!("byoa:{preset}"),
        None => "native".to_string(),
    }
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

fn compute_candidate_score(
    success: bool,
    verify_exit_code: Option<i32>,
    diff: &DiffSummary,
    total_tokens: usize,
) -> i32 {
    let mut score: i32 = 0;
    if success {
        score += 1000;
    }
    match verify_exit_code {
        Some(0) => score += 1000,
        Some(_) => score -= 500,
        None => {}
    }
    if !diff.files.is_empty() {
        score += 50;
    }
    let token_penalty = i32::try_from(total_tokens / 1000).unwrap_or(i32::MAX / 2);
    score.saturating_sub(token_penalty)
}

fn select_winner(candidates: &[FanOutCandidateResult]) -> Option<String> {
    let passing = candidates
        .iter()
        .enumerate()
        .filter(|(_, c)| c.success && c.verify_exit_code.unwrap_or(0) == 0);

    let best_passing = passing
        .max_by(|(idx_a, a), (idx_b, b)| a.score.cmp(&b.score).then_with(|| idx_b.cmp(idx_a)));

    if let Some((_, winner)) = best_passing {
        return Some(winner.label.clone());
    }

    candidates
        .iter()
        .enumerate()
        .max_by(|(idx_a, a), (idx_b, b)| a.score.cmp(&b.score).then_with(|| idx_b.cmp(idx_a)))
        .map(|(_, winner)| winner.label.clone())
}
