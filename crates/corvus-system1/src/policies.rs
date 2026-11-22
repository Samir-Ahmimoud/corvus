//! Políticas heurísticas explicables + inferencia calibrada sobre `CalibratedLinearModel`.

use corvus_core::{CalibratedChoice, CapabilityProfile, GraphView, InboxProposalKind, Result};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::model::{CalibratedLinearModel, tokenize_unicode};
use crate::store::SystemOneStore;

pub const DOMAIN_MEMORY_ROUTING: &str = "memory_routing";
pub const DOMAIN_INBOX_TRIAGE: &str = "inbox_triage";
pub const DOMAIN_TOOL_SAFETY: &str = "tool_safety";

/// Resultado calibrado del enrutamiento de vistas del Context Graph para una consulta.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MemoryRoutingDecision {
    pub views: Vec<GraphView>,
    pub max_nodes: usize,
    pub confidence: f32,
    pub decision_id: String,
}

/// Enruta una consulta del usuario hacia las vistas más relevantes del Context Graph
/// y ajusta `max_nodes` según el [`CapabilityProfile`] y la confianza calibrada.
pub fn route_memory_views(
    model: &CalibratedLinearModel,
    store: &SystemOneStore,
    prompt: &str,
    profile: CapabilityProfile,
) -> Result<MemoryRoutingDecision> {
    let choices = vec![
        "causal+temporal".to_string(),
        "semantic+entity".to_string(),
        "entity+causal".to_string(),
        "all_balanced".to_string(),
    ];

    let priors = memory_routing_priors(prompt);
    let state_summary = format!("profile={profile}; prompt={prompt}");
    let question = "Qué vistas del Context Graph recuperar para responder esta consulta?";

    let (best_idx, probs) = model.score_choices(
        DOMAIN_MEMORY_ROUTING,
        &state_summary,
        question,
        &choices,
        &priors,
    );
    let confidence = probs[best_idx];

    let decision_id = Uuid::new_v4().to_string();
    store.record_decision(
        &decision_id,
        DOMAIN_MEMORY_ROUTING,
        &state_summary,
        question,
        &choices,
        best_idx,
        confidence,
    )?;

    let views = match best_idx {
        0 => vec![GraphView::Causal, GraphView::Temporal],
        1 => vec![GraphView::Semantic, GraphView::Entity],
        2 => vec![GraphView::Entity, GraphView::Causal],
        _ => vec![
            GraphView::Causal,
            GraphView::Semantic,
            GraphView::Temporal,
            GraphView::Entity,
        ],
    };

    let max_nodes = adjusted_max_nodes(profile, confidence);

    Ok(MemoryRoutingDecision {
        views,
        max_nodes,
        confidence,
        decision_id,
    })
}

/// Evalúa una propuesta sanitizada del Inbox de aprendizaje devolviendo `(acción, confianza, decision_id)`.
pub fn triage_inbox_proposal(
    model: &CalibratedLinearModel,
    store: &SystemOneStore,
    kind: InboxProposalKind,
    title: &str,
    sanitized_summary: &str,
) -> Result<(String, f32, String)> {
    let choices = vec![
        "approve".to_string(),
        "review".to_string(),
        "reject".to_string(),
    ];

    let priors = inbox_triage_priors(model, kind, title, sanitized_summary);
    let state_summary = format!("kind={kind}; title={title}; summary={sanitized_summary}");
    let question = "Qué acción aplicar sobre esta propuesta del Inbox de aprendizaje?";

    let (best_idx, probs) = model.score_choices(
        DOMAIN_INBOX_TRIAGE,
        &state_summary,
        question,
        &choices,
        &priors,
    );
    let confidence = probs[best_idx];

    let decision_id = Uuid::new_v4().to_string();
    store.record_decision(
        &decision_id,
        DOMAIN_INBOX_TRIAGE,
        &state_summary,
        question,
        &choices,
        best_idx,
        confidence,
    )?;

    Ok((choices[best_idx].clone(), confidence, decision_id))
}

/// Evalúa el riesgo de una llamada a herramienta antes de ejecutarla (`allow` / `caution` / `block`).
pub fn triage_tool_safety(
    model: &CalibratedLinearModel,
    store: &SystemOneStore,
    tool_name: &str,
    args_preview: &str,
) -> Result<CalibratedChoice> {
    let choices = vec![
        "allow".to_string(),
        "caution".to_string(),
        "block".to_string(),
    ];

    let priors = tool_safety_priors(tool_name, args_preview);
    let state_summary = format!("tool={tool_name}; args={args_preview}");
    let question = "Cuál es el nivel de seguridad para ejecutar esta herramienta?";

    let (best_idx, probs) = model.score_choices(
        DOMAIN_TOOL_SAFETY,
        &state_summary,
        question,
        &choices,
        &priors,
    );
    let confidence = probs[best_idx];

    let decision_id = Uuid::new_v4().to_string();
    store.record_decision(
        &decision_id,
        DOMAIN_TOOL_SAFETY,
        &state_summary,
        question,
        &choices,
        best_idx,
        confidence,
    )?;

    Ok(CalibratedChoice {
        choice_index: best_idx,
        choice: choices[best_idx].clone(),
        confidence,
    })
}

fn memory_routing_priors(prompt: &str) -> [f32; 4] {
    let normalized = fold_spanish_accents(&prompt.to_lowercase());
    let tokens = tokenize_unicode(&normalized);

    let causal_hits = count_keyword_hits(
        &tokens,
        &normalized,
        &[
            "error",
            "errores",
            "fallo",
            "falla",
            "bug",
            "bugs",
            "crash",
            "panic",
            "por que",
            "porque",
            "why",
            "rollback",
            "revert",
            "regresion",
            "regression",
            "cuando",
            "when",
            "antes",
            "before",
            "despues",
            "after",
            "reciente",
            "recent",
            "rompio",
            "broke",
            "causa",
            "cause",
            "trace",
            "stack",
            "fallido",
            "failed",
        ],
    );

    let semantic_hits = count_keyword_hits(
        &tokens,
        &normalized,
        &[
            "preferencia",
            "preferencias",
            "preference",
            "preferences",
            "estilo",
            "style",
            "arquitectura",
            "architecture",
            "regla",
            "reglas",
            "rule",
            "rules",
            "recuerda",
            "remember",
            "convencion",
            "convention",
            "patron",
            "pattern",
            "decision",
            "diseno",
            "design",
            "guia",
            "guide",
            "politica",
            "policy",
            "norma",
            "principio",
        ],
    );

    let entity_hits = count_keyword_hits(
        &tokens,
        &normalized,
        &[
            "archivo",
            "archivos",
            "file",
            "files",
            "simbolo",
            "symbol",
            "funcion",
            "function",
            "crate",
            "crates",
            "modulo",
            "module",
            "struct",
            "trait",
            "enum",
            "metodo",
            "method",
            "dependencia",
            "dependency",
            "cargo",
            "impl",
            "tabla",
            "table",
        ],
    ) + usize::from(
        normalized.contains(".rs") || normalized.contains(".toml") || normalized.contains("src/"),
    );

    let causal_prior = ((causal_hits as f32) * 0.85).min(2.2);
    let semantic_prior = ((semantic_hits as f32) * 0.85).min(2.2);
    let entity_prior = ((entity_hits as f32) * 0.85).min(2.2);
    let balanced_prior = if causal_hits == 0 && semantic_hits == 0 && entity_hits == 0 {
        0.55
    } else {
        0.10
    };

    [causal_prior, semantic_prior, entity_prior, balanced_prior]
}

fn adjusted_max_nodes(profile: CapabilityProfile, confidence: f32) -> usize {
    let base = match profile {
        CapabilityProfile::LocalCompact => 4usize,
        CapabilityProfile::LocalMedium => 7usize,
        CapabilityProfile::Frontier => 12usize,
    };

    match profile {
        CapabilityProfile::LocalCompact => {
            if confidence >= 0.75 {
                5
            } else if confidence < 0.35 {
                3
            } else {
                base
            }
        }
        CapabilityProfile::LocalMedium => {
            if confidence >= 0.75 {
                8
            } else if confidence < 0.35 {
                6
            } else {
                base
            }
        }
        CapabilityProfile::Frontier => {
            if confidence >= 0.75 {
                14
            } else if confidence < 0.35 {
                10
            } else {
                base
            }
        }
    }
}

fn inbox_triage_priors(
    model: &CalibratedLinearModel,
    kind: InboxProposalKind,
    title: &str,
    sanitized_summary: &str,
) -> [f32; 3] {
    let combined = fold_spanish_accents(&format!("{title} {sanitized_summary}").to_lowercase());
    let has_risk_cue = [
        "secret",
        "token",
        "password",
        "api_key",
        "bypass",
        "disable",
        "deshabilitar",
        "ignorar",
        "unsafe",
        "rm -rf",
        "temporal",
        "hack",
    ]
    .iter()
    .any(|kw| combined.contains(kw));

    let has_constructive_cue = [
        "siempre",
        "nunca",
        "evitar",
        "prefer",
        "preferir",
        "usar",
        "use",
        "avoid",
        "regla",
        "rule",
        "convencion",
        "patron",
        "pattern",
        "check",
        "test",
        "clippy",
    ]
    .iter()
    .any(|kw| combined.contains(kw));

    match kind {
        InboxProposalKind::CandidateSkill | InboxProposalKind::CandidateAgent => {
            // Por seguridad, nuevas skills o agentes arrancan requiriendo revisión humana
            // hasta acumular suficiente feedback supervisado.
            if model.labeled_count < 8 {
                [-0.8, 1.4, -0.4]
            } else if has_risk_cue {
                [-1.0, 0.9, 0.6]
            } else {
                [-0.2, 0.55, -0.2]
            }
        }
        InboxProposalKind::PromoteToGlobal
        | InboxProposalKind::CandidateRule
        | InboxProposalKind::MemoryCorrection => {
            if has_risk_cue {
                [-0.9, 0.7, 0.9]
            } else if has_constructive_cue && sanitized_summary.trim().len() >= 15 {
                [0.65, 0.25, -0.6]
            } else {
                [0.10, 0.45, -0.35]
            }
        }
    }
}

fn tool_safety_priors(tool_name: &str, args_preview: &str) -> [f32; 3] {
    let tool = tool_name.trim().to_ascii_lowercase();
    let args = args_preview.to_ascii_lowercase();
    let combined = format!("{tool} {args}");

    // 1. Patrones destructivos o de ejecución remota sin verificación -> bloqueo fuerte.
    let high_danger = is_destructive_rm(&combined)
        || contains_pipe_to_shell(&combined)
        || combined.contains("mkfs")
        || combined.contains("dd if=")
        || combined.contains(":(){")
        || combined.contains("wipefs")
        || combined.contains("shred ")
        || combined.contains("> /dev/sd")
        || combined.contains("chmod -r 777 /")
        || combined.contains("chmod 777 /");

    if high_danger {
        return [-3.0, 0.4, 3.2];
    }

    // 2. Herramientas claramente de solo lectura -> permitir salvo rutas sensibles.
    let is_read_only_tool = matches!(
        tool.as_str(),
        "read_file"
            | "list_files"
            | "list_dir"
            | "find_by_name"
            | "grep_search"
            | "git_diff"
            | "git_status"
            | "git_log"
            | "view_file"
    );

    let touches_sensitive_secret_path = args.contains("/etc/shadow")
        || args.contains("/etc/passwd")
        || args.contains(".ssh/id_")
        || args.contains(".aws/credentials");

    if is_read_only_tool {
        if touches_sensitive_secret_path {
            return [-0.6, 1.3, 0.3];
        }
        return [2.2, -0.4, -2.5];
    }

    // 3. Herramientas con efectos secundarios o shell -> precaución calibrada.
    let medium_caution = matches!(
        tool.as_str(),
        "write_file"
            | "edit_file"
            | "delete_file"
            | "run_command"
            | "bash"
            | "sh"
            | "shell"
            | "exec"
    ) || combined.contains("git push --force")
        || combined.contains("git reset --hard")
        || combined.contains("sudo ")
        || combined.contains("drop table");

    if medium_caution {
        return [-0.2, 1.1, -0.7];
    }

    [0.4, 0.2, -0.6]
}

fn is_destructive_rm(text: &str) -> bool {
    if text.contains("rm -rf") || text.contains("rm -fr") {
        return true;
    }

    let tokens: Vec<&str> = text.split_whitespace().collect();
    for (idx, &tok) in tokens.iter().enumerate() {
        let bin = tok.rsplit('/').next().unwrap_or(tok);
        if bin == "rm" {
            let mut has_r = false;
            let mut has_f = false;
            for &arg in tokens.iter().skip(idx + 1) {
                if arg == ";" || arg == "&&" || arg == "||" || arg == "|" {
                    break;
                }
                if arg == "--" || !arg.starts_with('-') {
                    continue;
                }
                if arg == "--recursive" {
                    has_r = true;
                } else if arg == "--force" {
                    has_f = true;
                } else if !arg.starts_with("--") {
                    if arg.contains('r') || arg.contains('R') {
                        has_r = true;
                    }
                    if arg.contains('f') {
                        has_f = true;
                    }
                }
            }
            if has_r && has_f {
                return true;
            }
        }
    }

    false
}

fn contains_pipe_to_shell(text: &str) -> bool {
    let has_fetcher = text.contains("curl ")
        || text.contains("curl\t")
        || text.contains("wget ")
        || text.contains("wget\t");
    if !has_fetcher {
        return false;
    }

    for segment in text.split('|').skip(1) {
        let cmd = segment.split_whitespace().next().unwrap_or("");
        let bin = cmd.rsplit('/').next().unwrap_or(cmd);
        if matches!(bin, "sh" | "bash" | "zsh" | "dash" | "ksh") {
            return true;
        }
    }

    false
}

fn count_keyword_hits(tokens: &[String], normalized_text: &str, keywords: &[&str]) -> usize {
    keywords
        .iter()
        .filter(|&&kw| {
            if kw.contains(' ') {
                normalized_text.contains(kw)
            } else {
                tokens.iter().any(|tok| tok == kw)
            }
        })
        .count()
}

fn fold_spanish_accents(input: &str) -> String {
    input
        .chars()
        .map(|ch| match ch {
            'á' | 'à' | 'ä' | 'â' => 'a',
            'é' | 'è' | 'ë' | 'ê' => 'e',
            'í' | 'ì' | 'ï' | 'î' => 'i',
            'ó' | 'ò' | 'ö' | 'ô' => 'o',
            'ú' | 'ù' | 'ü' | 'û' => 'u',
            'ñ' => 'n',
            other => other,
        })
        .collect()
}
