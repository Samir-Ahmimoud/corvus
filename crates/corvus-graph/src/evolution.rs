//! Evolución de memoria A-MEM, invalidación temporal (`Jev-Mem`) e ingesta episódica en 2 capas.

use std::path::Path;

use chrono::Utc;
use corvus_core::{
    CorvusError, EdgeRelation, GraphView, InboxProposal, InboxProposalKind, InboxProposalStatus,
    MemoryLayer, MemoryScope, MemoryStatus, ProjectId, Result, SessionId,
};
use uuid::Uuid;

use crate::sanitizer::sanitize_for_global;
use crate::store::{GraphEdge, GraphNode, GraphStore};

const PROMOTION_MARKERS: &[&str] = &[
    "siempre", "nunca", "always", "never", "recuerda", "prefiero", "remember", "correg",
];

/// Datos de entrada para crear un nodo en el Context Graph con evolución automática de enlaces.
#[derive(Debug, Clone)]
pub struct NewNodeInput {
    pub scope: MemoryScope,
    pub view: GraphView,
    pub layer: MemoryLayer,
    pub title: String,
    pub short_summary: String,
    pub body: String,
    pub tags: Vec<String>,
    pub confidence: f32,
    pub source_session_id: Option<SessionId>,
}

/// Crea un nodo `Active`, lo persiste y enlaza dinámicamente con nodos similares del mismo `MemoryScope`.
pub fn add_node_with_evolution(store: &GraphStore, input: NewNodeInput) -> Result<GraphNode> {
    let now = Utc::now();
    let (title, short_summary, body) = match input.scope {
        MemoryScope::Global => (
            sanitize_for_global(&input.title, None, &[]).sanitized_text,
            sanitize_for_global(&input.short_summary, None, &[]).sanitized_text,
            sanitize_for_global(&input.body, None, &[]).sanitized_text,
        ),
        MemoryScope::Project(_) => (input.title, input.short_summary, input.body),
    };

    let node = GraphNode {
        id: Uuid::new_v4().to_string(),
        scope: input.scope,
        view: input.view,
        layer: input.layer,
        status: MemoryStatus::Active,
        title,
        short_summary,
        body,
        tags: input.tags,
        confidence: input.confidence.clamp(0.0, 1.0),
        valid_from: now,
        valid_to: None,
        created_at: now,
        updated_at: now,
        source_session_id: input.source_session_id,
        human_edited: false,
    };

    store.insert_node(&node)?;
    evolve_links(store, &node)?;
    Ok(node)
}

/// Busca hasta 4 nodos activos similares del mismo `MemoryScope` mediante FTS5 y crea enlaces A-MEM.
pub fn evolve_links(store: &GraphStore, node: &GraphNode) -> Result<usize> {
    let mut query_parts = Vec::new();
    if !node.title.trim().is_empty() {
        query_parts.push(node.title.as_str());
    }
    let tags_joined = node.tags.join(" ");
    if !tags_joined.trim().is_empty() {
        query_parts.push(tags_joined.as_str());
    }
    if !node.short_summary.trim().is_empty() {
        query_parts.push(node.short_summary.as_str());
    }
    let query_text = query_parts.join(" ");
    if query_text.trim().is_empty() {
        return Ok(0);
    }

    let candidates = store.search_fts_in_scope(&query_text, node.scope, 8)?;
    let max_score = candidates.iter().map(|(_, s)| *s).fold(0.0_f32, f32::max);

    let existing_edges = store.list_edges_for_node(&node.id)?;
    let now = Utc::now();
    let mut linked = 0usize;
    let mut created_edges = 0usize;

    for (cand_id, score) in candidates {
        if cand_id == node.id {
            continue;
        }
        if linked >= 4 {
            break;
        }

        let Some(cand) = store.get_node(&cand_id)? else {
            continue;
        };
        if cand.scope != node.scope
            || cand.status != MemoryStatus::Active
            || cand.valid_to.is_some()
        {
            continue;
        }

        let norm = if max_score > 0.0 {
            score / max_score
        } else {
            0.5
        };
        let weight = (0.45 + 0.45 * norm).clamp(0.35, 0.95);

        let forward_rel =
            if node.layer != MemoryLayer::Episodic && cand.layer == MemoryLayer::Episodic {
                EdgeRelation::DerivedFrom
            } else {
                EdgeRelation::RelatesTo
            };

        if !has_active_edge(&existing_edges, &node.id, &cand.id, forward_rel) {
            store.insert_edge(&GraphEdge {
                id: Uuid::new_v4().to_string(),
                from_node: node.id.clone(),
                to_node: cand.id.clone(),
                relation: forward_rel,
                view: node.view,
                weight,
                valid_from: now,
                valid_to: None,
                reason: "Evolución automática A-MEM por similitud en el mismo ámbito".to_string(),
                created_at: now,
            })?;
            created_edges += 1;
        }

        if !has_active_edge(&existing_edges, &cand.id, &node.id, EdgeRelation::RelatesTo) {
            store.insert_edge(&GraphEdge {
                id: Uuid::new_v4().to_string(),
                from_node: cand.id.clone(),
                to_node: node.id.clone(),
                relation: EdgeRelation::RelatesTo,
                view: cand.view,
                weight: (weight * 0.9).clamp(0.30, 0.90),
                valid_from: now,
                valid_to: None,
                reason: "Enlace inverso A-MEM en el mismo ámbito".to_string(),
                created_at: now,
            })?;
            created_edges += 1;
        }

        linked += 1;
    }

    Ok(created_edges)
}

/// Invalida temporalmente un nodo antiguo y crea su reemplazo causal `Invalidates`.
///
/// Valida que el nodo objetivo pertenezca a `project_id` o a `MemoryScope::Global` (nunca a otro
/// proyecto). Si el nodo corregido pertenecía al proyecto y la corrección es generalizable,
/// genera automáticamente una propuesta sanitizada en `inbox_proposals`.
pub fn record_correction(
    store: &GraphStore,
    project_id: ProjectId,
    target_node_id: &str,
    new_title: &str,
    new_summary: &str,
    new_body: &str,
    reason: &str,
) -> Result<(GraphNode, String)> {
    let target = store.get_node(target_node_id)?.ok_or_else(|| {
        CorvusError::NotFound(format!("Nodo objetivo '{target_node_id}' no encontrado"))
    })?;

    if let MemoryScope::Project(owner_pid) = target.scope
        && owner_pid != project_id
    {
        return Err(CorvusError::PolicyDenied(format!(
            "Aislamiento de memoria: el proyecto {project_id} no puede corregir el nodo '{target_node_id}' perteneciente al proyecto {owner_pid}"
        )));
    }

    let now = Utc::now();
    store.invalidate_node(target_node_id, now, MemoryStatus::Superseded)?;
    let _ = store.invalidate_edges_from(target_node_id, now)?;

    let (title, summary, body) = match target.scope {
        MemoryScope::Global => (
            sanitize_for_global(new_title, None, &[]).sanitized_text,
            sanitize_for_global(new_summary, None, &[]).sanitized_text,
            sanitize_for_global(new_body, None, &[]).sanitized_text,
        ),
        MemoryScope::Project(_) => (
            new_title.to_string(),
            new_summary.to_string(),
            new_body.to_string(),
        ),
    };

    let new_node = GraphNode {
        id: Uuid::new_v4().to_string(),
        scope: target.scope,
        view: target.view,
        layer: MemoryLayer::Semantic,
        status: MemoryStatus::Active,
        title,
        short_summary: summary,
        body,
        tags: target.tags.clone(),
        confidence: 1.0,
        valid_from: now,
        valid_to: None,
        created_at: now,
        updated_at: now,
        source_session_id: target.source_session_id,
        human_edited: false,
    };

    store.insert_node(&new_node)?;
    store.insert_edge(&GraphEdge {
        id: Uuid::new_v4().to_string(),
        from_node: new_node.id.clone(),
        to_node: target.id.clone(),
        relation: EdgeRelation::Invalidates,
        view: GraphView::Causal,
        weight: 1.0,
        valid_from: now,
        valid_to: None,
        reason: reason.to_string(),
        created_at: now,
    })?;

    let _ = evolve_links(store, &new_node)?;

    if matches!(target.scope, MemoryScope::Project(_)) {
        let san_title = sanitize_for_global(new_title, None, &[]);
        let san_summary = sanitize_for_global(new_summary, None, &[]);
        let san_body = sanitize_for_global(new_body, None, &[]);
        let san_reason = sanitize_for_global(reason, None, &[]);

        if has_meaningful_content(&san_summary.sanitized_text)
            || has_meaningful_content(&san_body.sanitized_text)
        {
            let total_redactions = san_title.redactions
                + san_summary.redactions
                + san_body.redactions
                + san_reason.redactions;
            let rationale = if total_redactions > 0 {
                format!(
                    "Corrección generalizable detectada ({}). Se aplicaron {total_redactions} redacción(es) de sanitización.",
                    san_reason.sanitized_text
                )
            } else {
                format!(
                    "Corrección generalizable detectada: {}",
                    san_reason.sanitized_text
                )
            };

            let proposal = InboxProposal {
                id: Uuid::new_v4().to_string(),
                kind: InboxProposalKind::MemoryCorrection,
                project_id: Some(project_id),
                source_node_id: Some(new_node.id.clone()),
                title: san_title.sanitized_text,
                sanitized_summary: san_summary.sanitized_text,
                sanitized_body: san_body.sanitized_text,
                rationale,
                recommended_action: "promote_to_global".to_string(),
                confidence: 0.78,
                status: InboxProposalStatus::Pending,
                created_at: now,
                decided_at: None,
            };
            store.insert_proposal(&proposal)?;
        }
    }

    Ok((new_node, target.id))
}

/// Registra un episodio de sesión en capa de proyecto (Nivel 1) y propone patrón al Inbox si aplica (Nivel 2).
pub fn ingest_episode(
    store: &GraphStore,
    session_id: SessionId,
    project_id: ProjectId,
    repo_path: &Path,
    prompt: &str,
    response: &str,
    files_changed: usize,
) -> Result<(GraphNode, Option<InboxProposal>)> {
    let episode_title = compact_title(prompt);
    let episode_summary = compact_episode_summary(prompt, response, files_changed);
    let episode_body = compact_episode_body(prompt, response, files_changed);

    let episode_node = add_node_with_evolution(
        store,
        NewNodeInput {
            scope: MemoryScope::Project(project_id),
            view: GraphView::Temporal,
            layer: MemoryLayer::Episodic,
            title: episode_title,
            short_summary: episode_summary,
            body: episode_body,
            tags: vec!["episodio".to_string(), "sesion".to_string()],
            confidence: 0.75,
            source_session_id: Some(session_id),
        },
    )?;

    let prompt_lower = prompt.to_lowercase();
    let matched_marker = PROMOTION_MARKERS
        .iter()
        .copied()
        .find(|marker| prompt_lower.contains(marker));

    let Some(marker) = matched_marker else {
        return Ok((episode_node, None));
    };

    let san_prompt = sanitize_for_global(prompt, Some(repo_path), &[]);
    let san_response = sanitize_for_global(response, Some(repo_path), &[]);
    let total_redactions = san_prompt.redactions + san_response.redactions;

    let kind = if ["siempre", "nunca", "always", "never"].contains(&marker) {
        InboxProposalKind::CandidateRule
    } else {
        InboxProposalKind::PromoteToGlobal
    };

    let sanitized_title = format!(
        "Regla aprendida: {}",
        compact_title(&san_prompt.sanitized_text)
    );
    let sanitized_summary = truncate_chars(san_prompt.sanitized_text.trim(), 220);
    let sanitized_body = if san_response.sanitized_text.trim().is_empty() {
        truncate_chars(san_prompt.sanitized_text.trim(), 1200)
    } else {
        format!(
            "Patrón detectado:\n{}\n\nResultado observado:\n{}",
            truncate_chars(san_prompt.sanitized_text.trim(), 600),
            truncate_chars(san_response.sanitized_text.trim(), 600)
        )
    };

    let rationale = if total_redactions > 0 {
        format!(
            "Marcador '{marker}' detectado en el prompt. Contenido sanitizado con {total_redactions} redacción(es) antes de proponer a Global."
        )
    } else {
        format!("Marcador '{marker}' detectado en el prompt; candidato limpio para memoria Global.")
    };

    let proposal = InboxProposal {
        id: Uuid::new_v4().to_string(),
        kind,
        project_id: Some(project_id),
        source_node_id: Some(episode_node.id.clone()),
        title: sanitized_title,
        sanitized_summary,
        sanitized_body,
        rationale,
        recommended_action: "review_and_promote".to_string(),
        confidence: 0.72,
        status: InboxProposalStatus::Pending,
        created_at: Utc::now(),
        decided_at: None,
    };

    store.insert_proposal(&proposal)?;
    Ok((episode_node, Some(proposal)))
}

/// Aprueba o rechaza una propuesta del Inbox; si se aprueba, crea un nodo `Global` `Active`.
pub fn decide_proposal(
    store: &GraphStore,
    proposal_id: &str,
    approve: bool,
    note: Option<&str>,
) -> Result<(InboxProposal, Option<GraphNode>)> {
    let proposal = store.get_proposal(proposal_id)?.ok_or_else(|| {
        CorvusError::NotFound(format!("Propuesta de Inbox '{proposal_id}' no encontrada"))
    })?;

    if proposal.status != InboxProposalStatus::Pending {
        return Err(CorvusError::Config(format!(
            "La propuesta '{proposal_id}' ya fue decidida con estado {}",
            proposal.status
        )));
    }

    let now = Utc::now();
    let new_status = if approve {
        InboxProposalStatus::Approved
    } else {
        InboxProposalStatus::Rejected
    };

    store.update_proposal_status(proposal_id, new_status, Some(now), note)?;
    let updated = store.get_proposal(proposal_id)?.ok_or_else(|| {
        CorvusError::Storage(format!(
            "Error recargando propuesta '{proposal_id}' tras actualizar estado"
        ))
    })?;

    if !approve {
        return Ok((updated, None));
    }

    let layer = match updated.kind {
        InboxProposalKind::CandidateRule | InboxProposalKind::CandidateSkill => {
            MemoryLayer::Procedural
        }
        _ => MemoryLayer::Semantic,
    };

    // Defensa en profundidad: garantiza que todo contenido promovido a Global esté sanitizado.
    let safe_title = sanitize_for_global(&updated.title, None, &[]).sanitized_text;
    let safe_summary = sanitize_for_global(&updated.sanitized_summary, None, &[]).sanitized_text;
    let safe_body = sanitize_for_global(&updated.sanitized_body, None, &[]).sanitized_text;

    let global_node = GraphNode {
        id: Uuid::new_v4().to_string(),
        scope: MemoryScope::Global,
        view: GraphView::Semantic,
        layer,
        status: MemoryStatus::Active,
        title: safe_title,
        short_summary: safe_summary,
        body: safe_body,
        tags: vec!["global".to_string(), updated.kind.to_string()],
        confidence: updated.confidence.max(0.85).clamp(0.0, 1.0),
        valid_from: now,
        valid_to: None,
        created_at: now,
        updated_at: now,
        source_session_id: None,
        human_edited: false,
    };

    store.insert_node(&global_node)?;
    let _ = evolve_links(store, &global_node)?;

    if let Some(ref src_id) = updated.source_node_id
        && store.get_node(src_id)?.is_some()
    {
        store.insert_edge(&GraphEdge {
            id: Uuid::new_v4().to_string(),
            from_node: global_node.id.clone(),
            to_node: src_id.clone(),
            relation: EdgeRelation::DerivedFrom,
            view: GraphView::Semantic,
            weight: 0.90,
            valid_from: now,
            valid_to: None,
            reason: format!("Promovido a Global desde propuesta '{}'", updated.id),
            created_at: now,
        })?;
    }

    Ok((updated, Some(global_node)))
}

fn has_active_edge(
    edges: &[GraphEdge],
    from_node: &str,
    to_node: &str,
    relation: EdgeRelation,
) -> bool {
    edges.iter().any(|e| {
        e.valid_to.is_none()
            && e.from_node == from_node
            && e.to_node == to_node
            && e.relation == relation
    })
}

fn has_meaningful_content(sanitized: &str) -> bool {
    let cleaned = sanitized
        .replace("[REDACTED_PATH]", "")
        .replace("[REDACTED_SECRET]", "")
        .replace("[REDACTED_EMAIL]", "")
        .replace("[REDACTED_IP]", "")
        .replace("[REDACTED_TERM]", "");
    cleaned.chars().filter(|c| c.is_alphanumeric()).count() >= 6
}

fn compact_title(text: &str) -> String {
    let first_line = text
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("Episodio de sesión");
    truncate_chars(first_line, 72)
}

fn compact_episode_summary(prompt: &str, response: &str, files_changed: usize) -> String {
    let p = truncate_chars(prompt.trim(), 110);
    let r = truncate_chars(response.trim(), 100);
    format!("Prompt: {p} | Archivos: {files_changed} | Respuesta: {r}")
}

fn compact_episode_body(prompt: &str, response: &str, files_changed: usize) -> String {
    format!(
        "### Prompt\n{}\n\n### Respuesta\n{}\n\nArchivos modificados: {}",
        truncate_chars(prompt.trim(), 900),
        truncate_chars(response.trim(), 900),
        files_changed
    )
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let keep = max_chars.saturating_sub(3);
    let mut out: String = text.chars().take(keep).collect();
    out.push_str("...");
    out
}
