//! Auto-generación sanitizada de borradores de skills (`SkillManifest` + `SKILL.md`) desde el Context Graph.

use std::fmt::Write as _;

use corvus_core::{
    GraphView, ProjectId, Result, SkillExecutionMode, SkillManifest, SkillPermissions,
};
use corvus_graph::{ContextGraph, sanitize_for_global};

use crate::manifest::validate_skill_name;

/// Genera un borrador de skill `PromptOnly` a partir del Context Graph, sanitizando rutas y secretos.
pub fn draft_skill_from_graph(
    graph: &ContextGraph,
    project_id: ProjectId,
    skill_name: &str,
    query: &str,
) -> Result<(SkillManifest, String)> {
    validate_skill_name(skill_name)?;

    let effective_query = if query.trim().is_empty() {
        "procedimientos y buenas prácticas"
    } else {
        query.trim()
    };

    let nodes = graph.retrieve_with_views(
        project_id,
        effective_query,
        vec![GraphView::Semantic, GraphView::Causal, GraphView::Temporal],
        6,
        true,
    )?;

    let sanitized_query = sanitize_text(effective_query);
    let description = format!(
        "Skill auto-generada desde el Context Graph para: {}",
        truncate_single_line(&sanitized_query, 120)
    );

    let manifest = SkillManifest {
        name: skill_name.to_string(),
        version: "0.1.0".to_string(),
        description: description.clone(),
        author: Some("corvus-graph-generator".to_string()),
        execution_mode: SkillExecutionMode::PromptOnly,
        entrypoint: None,
        sha256: None,
        source_url: None,
        permissions: SkillPermissions::default(),
        tags: vec!["auto-generated".to_string(), "graph-derived".to_string()],
    };

    let mut md = String::new();
    let _ = writeln!(md, "# Skill: {skill_name}\n");
    let _ = writeln!(md, "{description}\n");
    let _ = writeln!(md, "## Objetivo\n");
    let _ = writeln!(
        md,
        "Aplicar el conocimiento verificado relacionado con `{sanitized_query}` manteniendo aislamiento Zero-Trust.\n"
    );

    if nodes.is_empty() {
        let _ = writeln!(md, "## Procedimiento base\n");
        let _ = writeln!(
            md,
            "No se encontraron nodos previos en el Context Graph para `{sanitized_query}`."
        );
        let _ = writeln!(
            md,
            "1. Analiza el contexto relevante dentro del worktree asignado antes de modificar archivos."
        );
        let _ = writeln!(
            md,
            "2. Verifica los cambios ejecutando comprobaciones locales deterministas en sandbox."
        );
        let _ = writeln!(
            md,
            "3. Resume hallazgos y lecciones aprendidas sin incluir rutas privadas ni credenciales."
        );
    } else {
        let _ = writeln!(md, "## Conocimiento y reglas recuperadas\n");
        for (idx, node) in nodes.iter().enumerate() {
            let title = sanitize_text(&node.title);
            let summary = sanitize_text(&node.short_summary);
            let _ = writeln!(md, "### {}. {} (`{}`)", idx + 1, title, node.view);
            let _ = writeln!(md, "- Resumen: {summary}");
            if let Some(body) = node.body.as_deref()
                && !body.trim().is_empty()
            {
                let clean_body = sanitize_text(body.trim());
                let _ = writeln!(md, "- Detalle: {clean_body}");
            }
            let _ = writeln!(md);
        }
    }

    let _ = writeln!(
        md,
        "> Nota: Borrador auto-generado en estado `quarantined`; requiere auditoría y aprobación humana antes de activarse."
    );

    Ok((manifest, md))
}

fn sanitize_text(raw: &str) -> String {
    sanitize_for_global(raw, None, &[]).sanitized_text
}

fn truncate_single_line(text: &str, max_chars: usize) -> String {
    let single_line: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut out = String::new();
    for (idx, ch) in single_line.chars().enumerate() {
        if idx >= max_chars {
            out.push_str("...");
            break;
        }
        out.push(ch);
    }
    out
}
