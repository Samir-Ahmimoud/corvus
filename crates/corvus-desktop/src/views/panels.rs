//! Paneles ADE (Diff, Inbox, Skills, Orquestación, Memoria, Integraciones) con estilo ORCA.

use std::str::FromStr;

use corvus_core::{
    CapabilityProfile, DagStepStatus, DiffSummary, ExternalProvider, FanOutCandidateSpec,
    FanOutSpec, FileChangeStatus, InboxProposalStatus, NetworkPolicy, RemoteAlertSeverity,
    SkillScanVerdict, SkillStatus,
};
use egui::{Color32, RichText};

use crate::ipc::DesktopCommand;
use crate::state::DesktopState;
use crate::theme::{ThemePalette, card_frame};

/// Texto atenuado con el color secundario de la paleta.
fn muted(text: impl Into<String>, pal: &ThemePalette) -> RichText {
    RichText::new(text.into()).color(pal.text_muted)
}

/// Trunca `text` a `max_chars` caracteres añadiendo `…` si se recorta.
pub(super) fn truncate_chars(text: &str, max_chars: usize) -> String {
    let mut out: String = text.chars().take(max_chars).collect();
    if text.chars().count() > max_chars {
        out.push('…');
    }
    out
}

/// Primeros 8 caracteres de un identificador.
pub(super) fn short_id(id: &str) -> String {
    id.chars().take(8).collect()
}

/// Etiqueta y color de la política de red de una sesión.
pub(super) fn network_label(policy: &NetworkPolicy, pal: &ThemePalette) -> (String, Color32) {
    match policy {
        NetworkPolicy::DenyAll => ("DENY_ALL".to_string(), pal.success),
        NetworkPolicy::Allowlist(hosts) => (format!("ALLOWLIST({})", hosts.len()), pal.warning),
    }
}

fn proposal_status(status: InboxProposalStatus, pal: &ThemePalette) -> (&'static str, Color32) {
    match status {
        InboxProposalStatus::Pending => ("PENDING", pal.warning),
        InboxProposalStatus::Approved => ("APPROVED", pal.success),
        InboxProposalStatus::Rejected => ("REJECTED", pal.danger),
    }
}

fn skill_status(status: SkillStatus, pal: &ThemePalette) -> (&'static str, Color32) {
    match status {
        SkillStatus::Active => ("ACTIVE", pal.success),
        SkillStatus::Quarantined => ("QUARANTINED", pal.warning),
        SkillStatus::Rejected => ("REJECTED", pal.danger),
        SkillStatus::Superseded => ("SUPERSEDED", pal.text_muted),
    }
}

/// Comando de refresco global reutilizable desde la barra superior y el inspector.
pub(super) fn refresh_command(state: &DesktopState) -> DesktopCommand {
    DesktopCommand::RefreshAll {
        selected_session: state.selected_session,
        repo_path: state.active_repo_path(),
    }
}

/// Pestaña Diff: resumen, anotaciones de revisión y parche unificado coloreado.
pub fn render_diff_tab(
    ui: &mut egui::Ui,
    state: &mut DesktopState,
    commands: &mut Vec<DesktopCommand>,
) {
    let pal = state.settings.appearance.theme.palette();
    let density = state.settings.appearance.density;
    let Some(session_id) = state.selected_session else {
        ui.label(muted(
            "Selecciona una sesión para inspeccionar y anotar su diff.",
            &pal,
        ));
        return;
    };

    ui.horizontal_wrapped(|ui| {
        ui.heading("Diff del Worktree");
        if let Some(diff) = &state.diff {
            ui.label(RichText::new(format!("+{}", diff.total_additions)).color(pal.success));
            ui.label(RichText::new(format!("-{}", diff.total_deletions)).color(pal.danger));
            ui.label(muted(format!("({} archivos)", diff.files.len()), &pal));
        }
        if ui
            .add_enabled(!state.busy, egui::Button::new("↻ Refrescar"))
            .clicked()
        {
            commands.push(DesktopCommand::RefreshSession(session_id));
        }
    });

    card_frame(&pal, density).show(ui, |ui| {
        ui.label(RichText::new("Anotar línea del diff").strong());
        ui.horizontal_wrapped(|ui| {
            ui.label("Archivo:");
            ui.add(
                egui::TextEdit::singleline(&mut state.diff_ann_file)
                    .hint_text("src/lib.rs")
                    .desired_width(180.0),
            );
            ui.label("Línea:");
            ui.add(
                egui::TextEdit::singleline(&mut state.diff_ann_line)
                    .hint_text("12")
                    .desired_width(60.0),
            );
            ui.label("Comentario:");
            ui.add(
                egui::TextEdit::singleline(&mut state.diff_ann_comment)
                    .hint_text("Detalle de revisión")
                    .desired_width(240.0),
            );
            if ui
                .add_enabled(!state.busy, egui::Button::new("Añadir anotación"))
                .clicked()
            {
                let file_path = state.diff_ann_file.trim().to_string();
                let comment = state.diff_ann_comment.trim().to_string();
                match state.diff_ann_line.trim().parse::<u32>() {
                    Ok(line) if !file_path.is_empty() && !comment.is_empty() => {
                        state.diff_ann_comment.clear();
                        commands.push(DesktopCommand::AnnotateDiff {
                            session_id,
                            file_path,
                            line,
                            comment,
                        });
                    }
                    _ => {
                        state.status_line =
                            "Error: indica archivo, línea numérica (>0) y comentario".to_string();
                    }
                }
            }
            let pending = state
                .diff_annotations
                .iter()
                .filter(|a| !a.resolved)
                .count();
            if ui
                .add_enabled(
                    !state.busy && pending > 0,
                    egui::Button::new(format!("Enviar revisión ({pending})")),
                )
                .clicked()
            {
                commands.push(DesktopCommand::SendDiffReview(session_id));
            }
        });
    });

    if !state.diff_annotations.is_empty() {
        ui.collapsing(
            format!("Anotaciones ({})", state.diff_annotations.len()),
            |ui| {
                for ann in &state.diff_annotations {
                    let (badge, color) = if ann.resolved {
                        ("RESUELTA", pal.success)
                    } else {
                        ("PENDIENTE", pal.warning)
                    };
                    ui.horizontal_wrapped(|ui| {
                        ui.label(RichText::new(format!("[{badge}]")).color(color).strong());
                        ui.label(
                            RichText::new(format!("{}:{}", ann.file_path, ann.line))
                                .color(pal.accent)
                                .monospace(),
                        );
                        ui.label(&ann.comment);
                    });
                }
            },
        );
    }

    ui.separator();

    let Some(diff) = &state.diff else {
        ui.label(muted("Sin diff cargado todavía.", &pal));
        return;
    };
    if diff.files.is_empty() && diff.unified_patch.trim().is_empty() {
        ui.label(muted("Worktree limpio (sin cambios pendientes).", &pal));
        return;
    }

    egui::ScrollArea::vertical()
        .id_salt("diff_patch_scroll")
        .show(ui, |ui| {
            for file in &diff.files {
                let tag = match file.status {
                    FileChangeStatus::Modified => "M",
                    FileChangeStatus::Added => "A",
                    FileChangeStatus::Deleted => "D",
                    FileChangeStatus::Renamed => "R",
                    FileChangeStatus::Untracked => "?",
                };
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(format!("[{tag}]"))
                            .color(pal.warning)
                            .monospace()
                            .strong(),
                    );
                    ui.label(RichText::new(&file.path).monospace());
                    ui.label(
                        muted(format!("+{} -{}", file.additions, file.deletions), &pal).small(),
                    );
                });
            }
            if !diff.unified_patch.trim().is_empty() {
                ui.separator();
                render_unified_patch(ui, diff, &pal);
            }
        });
}

fn render_unified_patch(ui: &mut egui::Ui, diff: &DiffSummary, pal: &ThemePalette) {
    for raw in diff.unified_patch.lines() {
        let color = if raw.starts_with("@@") {
            pal.accent
        } else if raw.starts_with("+++")
            || raw.starts_with("---")
            || raw.starts_with("diff ")
            || raw.starts_with("index ")
        {
            pal.warning
        } else if raw.starts_with('+') {
            pal.success
        } else if raw.starts_with('-') {
            pal.danger
        } else {
            pal.text_secondary
        };
        ui.label(RichText::new(raw).color(color).monospace());
    }
}

/// Pestaña Inbox de aprendizaje con atajos `[A]` aprobar y `[X]` rechazar.
pub fn render_inbox_tab(
    ui: &mut egui::Ui,
    state: &mut DesktopState,
    commands: &mut Vec<DesktopCommand>,
) {
    let pal = state.settings.appearance.theme.palette();
    let density = state.settings.appearance.density;

    if !ui.ctx().egui_wants_keyboard_input()
        && !state.busy
        && let Some(target) = state.target_pending_proposal()
    {
        let (approve_key, reject_key) = ui
            .ctx()
            .input(|i| (i.key_pressed(egui::Key::A), i.key_pressed(egui::Key::X)));
        if approve_key || reject_key {
            commands.push(DesktopCommand::DecideInbox {
                proposal_id: target.id.clone(),
                approve: approve_key,
            });
        }
    }

    ui.horizontal_wrapped(|ui| {
        ui.heading(format!(
            "Inbox de Aprendizaje ({} pendientes / {})",
            state.pending_inbox_count(),
            state.inbox_proposals.len()
        ));
        ui.label(
            RichText::new("Atajos: [A] Aprobar · [X] Rechazar")
                .color(pal.accent)
                .small(),
        );
    });

    if let Some(m) = &state.system1_metrics {
        ui.label(
            muted(
                format!(
                    "System-One v{} · decisiones: {} · etiquetados: {} · precisión: {:.1}% · Brier: {:.3}",
                    m.model_version,
                    m.total_decisions,
                    m.labeled_examples,
                    m.accuracy * 100.0,
                    m.brier_score
                ),
                &pal,
            )
            .small(),
        );
    }
    ui.separator();

    if state.inbox_proposals.is_empty() {
        ui.label(muted("No hay propuestas en el Inbox todavía.", &pal));
        return;
    }

    let mut selected_idx = None;
    egui::ScrollArea::vertical()
        .id_salt("inbox_proposals_scroll")
        .show(ui, |ui| {
            for (idx, prop) in state.inbox_proposals.iter().enumerate() {
                let is_selected = idx == state.selected_proposal;
                let (badge, badge_color) = proposal_status(prop.status, &pal);
                let is_pending = prop.status == InboxProposalStatus::Pending;
                let actionable = !state.busy && is_pending;

                card_frame(&pal, density).show(ui, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(
                            RichText::new(format!("[{badge}]"))
                                .color(badge_color)
                                .strong(),
                        );
                        ui.label(RichText::new(prop.kind.to_string()).color(pal.accent));
                        if ui
                            .selectable_label(is_selected, RichText::new(&prop.title).strong())
                            .clicked()
                        {
                            selected_idx = Some(idx);
                        }
                    });
                    ui.label(&prop.sanitized_summary);
                    if !prop.rationale.trim().is_empty() {
                        ui.label(muted(format!("Motivo: {}", prop.rationale), &pal).small());
                    }

                    let pct = (prop.confidence.clamp(0.0, 1.0) * 100.0).round();
                    let rec_color = match prop.recommended_action.as_str() {
                        "approve" => pal.success,
                        "reject" => pal.danger,
                        _ => pal.warning,
                    };
                    ui.horizontal_wrapped(|ui| {
                        ui.label(
                            RichText::new(format!(
                                "System-One sugiere: {} ({pct:.0}%)",
                                prop.recommended_action
                            ))
                            .color(rec_color)
                            .strong()
                            .small(),
                        );
                        for (label, approve) in [("Aprobar [A]", true), ("Rechazar [X]", false)] {
                            if ui
                                .add_enabled(actionable, egui::Button::new(label))
                                .clicked()
                            {
                                selected_idx = Some(idx);
                                commands.push(DesktopCommand::DecideInbox {
                                    proposal_id: prop.id.clone(),
                                    approve,
                                });
                            }
                        }
                    });
                });
                ui.add_space(4.0);
            }
        });

    if let Some(idx) = selected_idx {
        state.selected_proposal = idx;
    }
}

/// Pestaña de registro Zero-Trust de Skills WASM.
pub fn render_skills_tab(
    ui: &mut egui::Ui,
    state: &DesktopState,
    commands: &mut Vec<DesktopCommand>,
) {
    let pal = state.settings.appearance.theme.palette();
    let density = state.settings.appearance.density;
    ui.heading(format!(
        "Skills Zero-Trust ({} en cuarentena / {})",
        state.quarantined_skills_count(),
        state.skills.len()
    ));
    ui.separator();

    if state.skills.is_empty() {
        ui.label(muted("No hay skills instaladas.", &pal));
        return;
    }

    egui::ScrollArea::vertical()
        .id_salt("skills_list_scroll")
        .show(ui, |ui| {
            for skill in &state.skills {
                let (tag, tag_color) = skill_status(skill.status, &pal);
                let verdict_color = match skill.scan_report.verdict {
                    SkillScanVerdict::Safe => pal.success,
                    SkillScanVerdict::Review => pal.warning,
                    SkillScanVerdict::Block => pal.danger,
                };
                card_frame(&pal, density).show(ui, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(RichText::new(format!("[{tag}]")).color(tag_color).strong());
                        ui.label(RichText::new(&skill.manifest.name).strong());
                        ui.label(
                            RichText::new(format!("v{}", skill.manifest.version)).color(pal.accent),
                        );
                        ui.label(muted(
                            format!("modo: {}", skill.manifest.execution_mode),
                            &pal,
                        ));
                        ui.label(
                            RichText::new(format!(
                                "Risk Score: {} ({})",
                                skill.scan_report.risk_score, skill.scan_report.verdict
                            ))
                            .color(verdict_color)
                            .strong(),
                        );
                    });
                    if !skill.manifest.description.trim().is_empty() {
                        ui.label(&skill.manifest.description);
                    }
                    for finding in &skill.scan_report.findings {
                        ui.label(
                            muted(
                                format!(
                                    "  • [{} / {}] {}",
                                    finding.severity, finding.code, finding.message
                                ),
                                &pal,
                            )
                            .small(),
                        );
                    }
                    ui.horizontal(|ui| {
                        let can_approve = !state.busy && skill.status != SkillStatus::Active;
                        let can_reject = !state.busy && skill.status != SkillStatus::Rejected;
                        for (label, enabled, approve) in [
                            ("Aprobar", can_approve, true),
                            ("Rechazar", can_reject, false),
                        ] {
                            if ui.add_enabled(enabled, egui::Button::new(label)).clicked() {
                                commands.push(DesktopCommand::DecideSkill {
                                    name: skill.manifest.name.clone(),
                                    approve,
                                });
                            }
                        }
                    });
                });
                ui.add_space(4.0);
            }
        });
}

/// Pestaña de orquestación: Fan-Out Best-of-N y pipelines DAG.
pub fn render_orchestration_tab(
    ui: &mut egui::Ui,
    state: &mut DesktopState,
    commands: &mut Vec<DesktopCommand>,
) {
    let pal = state.settings.appearance.theme.palette();
    egui::ScrollArea::vertical()
        .id_salt("orchestration_scroll")
        .show(ui, |ui| {
            render_fanout_section(ui, state, commands, &pal);
            ui.separator();
            render_dag_section(ui, state, commands, &pal);
        });
}

fn render_fanout_section(
    ui: &mut egui::Ui,
    state: &mut DesktopState,
    commands: &mut Vec<DesktopCommand>,
    pal: &ThemePalette,
) {
    let density = state.settings.appearance.density;
    ui.heading("Fan-Out Best-of-N");
    card_frame(pal, density).show(ui, |ui| {
        ui.label("Prompt paralelo:");
        ui.add(
            egui::TextEdit::singleline(&mut state.fanout_prompt)
                .hint_text("Implementa test unitario para el parser")
                .desired_width(f32::INFINITY),
        );
        ui.label("Candidatos CSV (etiqueta=modelo@perfil):");
        ui.add(
            egui::TextEdit::singleline(&mut state.fanout_candidates_csv)
                .hint_text("compact=gemma4:e4b-it-qat@local-compact")
                .desired_width(f32::INFINITY),
        );

        if ui
            .add_enabled(!state.busy, egui::Button::new("Ejecutar Fan-Out"))
            .clicked()
        {
            let prompt = state.fanout_prompt.trim().to_string();
            let candidates =
                parse_fanout_candidates(&state.fanout_candidates_csv, &state.new_session_model);
            match (
                state.active_repo_path(),
                prompt.is_empty(),
                candidates.is_empty(),
            ) {
                (None, _, _) => {
                    state.status_line =
                        "Error: selecciona una sesión o indica un repositorio base".to_string();
                }
                (_, true, _) => {
                    state.status_line =
                        "Error: indica un prompt para la carrera Fan-Out".to_string();
                }
                (_, _, true) => {
                    state.status_line = "Error: indica al menos un candidato válido".to_string();
                }
                (Some(repo_path), false, false) => {
                    commands.push(DesktopCommand::RunFanOut(FanOutSpec {
                        repo_path,
                        prompt,
                        candidates,
                        network_policy: NetworkPolicy::DenyAll,
                        verify_command: None,
                        cleanup_worktrees: true,
                    }));
                }
            }
        }
    });

    let Some(report) = &state.fanout_report else {
        return;
    };
    ui.label(
        RichText::new(format!(
            "Run {} · ganador: {} · duración: {} ms",
            report.run_id,
            report.winner_label.as_deref().unwrap_or("ninguno"),
            report.total_duration_ms
        ))
        .color(pal.accent)
        .strong(),
    );
    egui::Grid::new("fanout_results_grid")
        .num_columns(6)
        .striped(true)
        .show(ui, |ui| {
            for head in ["Etiqueta", "Backend", "Rama", "Score", "Tokens", "Estado"] {
                ui.strong(head);
            }
            ui.end_row();
            for cand in &report.candidates {
                ui.label(&cand.label);
                ui.label(&cand.backend);
                ui.label(RichText::new(&cand.branch_name).monospace());
                ui.label(cand.score.to_string());
                ui.label(cand.total_tokens.to_string());
                let (tag, color) = if cand.success {
                    ("OK", pal.success)
                } else {
                    ("FAIL", pal.danger)
                };
                ui.label(RichText::new(tag).color(color).strong());
                ui.end_row();
            }
        });
}

fn render_dag_section(
    ui: &mut egui::Ui,
    state: &mut DesktopState,
    commands: &mut Vec<DesktopCommand>,
    pal: &ThemePalette,
) {
    let density = state.settings.appearance.density;
    ui.heading("Pipeline DAG declarativo (TOML)");
    card_frame(pal, density).show(ui, |ui| {
        ui.add(
            egui::TextEdit::multiline(&mut state.dag_toml_input)
                .code_editor()
                .desired_rows(7)
                .desired_width(f32::INFINITY),
        );
        let has_session = state.selected_session.is_some();
        if ui
            .add_enabled(
                !state.busy && has_session,
                egui::Button::new("Ejecutar DAG"),
            )
            .clicked()
            && let Some(session_id) = state.selected_session
        {
            commands.push(DesktopCommand::RunDag {
                session_id,
                pipeline_toml: state.dag_toml_input.clone(),
            });
        }
        if !has_session {
            ui.label(muted("Selecciona una sesión para ejecutar el DAG.", pal).small());
        }
    });

    let Some(dag) = &state.dag_report else {
        return;
    };
    let (state_text, state_color) = if dag.succeeded {
        ("EXITOSO", pal.success)
    } else {
        ("CON FALLOS", pal.danger)
    };
    ui.horizontal_wrapped(|ui| {
        ui.label(
            RichText::new(format!("Pipeline '{}' ({})", dag.pipeline_name, dag.run_id)).strong(),
        );
        ui.label(RichText::new(state_text).color(state_color).strong());
        ui.label(muted(format!("{} ms", dag.total_duration_ms), pal));
    });
    egui::Grid::new("dag_results_grid")
        .num_columns(5)
        .striped(true)
        .show(ui, |ui| {
            for head in ["Paso", "Tipo", "Estado", "Duración", "Salida"] {
                ui.strong(head);
            }
            ui.end_row();
            for step in &dag.steps {
                ui.label(RichText::new(&step.step_id).monospace());
                ui.label(step.kind.to_string());
                let color = match step.status {
                    DagStepStatus::Succeeded => pal.success,
                    DagStepStatus::Failed => pal.danger,
                    DagStepStatus::Skipped => pal.text_muted,
                };
                ui.label(RichText::new(step.status.to_string()).color(color).strong());
                ui.label(format!("{} ms", step.duration_ms));
                let preview = step.error.as_deref().unwrap_or(step.output.as_str());
                ui.label(truncate_chars(preview, 80));
                ui.end_row();
            }
        });
}

/// Pestaña Context Graph temporal y bóveda Obsidian.
pub fn render_memory_tab(
    ui: &mut egui::Ui,
    state: &mut DesktopState,
    commands: &mut Vec<DesktopCommand>,
) {
    let pal = state.settings.appearance.theme.palette();
    let density = state.settings.appearance.density;
    ui.heading("Context Graph temporal y bóveda Obsidian");

    if let Some(stats) = &state.memory_stats {
        card_frame(&pal, density).show(ui, |ui| {
            ui.label(format!(
                "Nodos: {} ({} activos, {} reemplazados) · Aristas: {} · Proyecto: {} · Global: {} · Inbox pendiente: {}",
                stats.total_nodes,
                stats.active_nodes,
                stats.superseded_nodes,
                stats.total_edges,
                stats.project_nodes,
                stats.global_nodes,
                stats.pending_inbox
            ));
            ui.label(muted(format!("Vault Obsidian: {}", stats.vault_path.display()), &pal).small());
        });
    }

    ui.horizontal_wrapped(|ui| {
        ui.add(
            egui::TextEdit::singleline(&mut state.memory_query_input)
                .hint_text("Consulta semántica/causal/temporal...")
                .desired_width(320.0),
        );
        if ui
            .add_enabled(!state.busy, egui::Button::new("Buscar en Context Graph"))
            .clicked()
        {
            let query = state.memory_query_input.trim().to_string();
            match (state.active_repo_path(), query.is_empty()) {
                (None, _) => {
                    state.status_line =
                        "Error: selecciona una sesión o repositorio para consultar memoria"
                            .to_string();
                }
                (_, true) => {
                    state.status_line =
                        "Error: introduce una consulta para el Context Graph".to_string();
                }
                (Some(repo_path), false) => {
                    commands.push(DesktopCommand::QueryMemory { repo_path, query });
                }
            }
        }
        if ui
            .add_enabled(!state.busy, egui::Button::new("Sync Vault Obsidian"))
            .clicked()
        {
            commands.push(DesktopCommand::SyncVault);
        }
    });

    ui.separator();
    if state.memory_nodes.is_empty() {
        ui.label(muted("Sin resultados recuperados del Context Graph.", &pal));
        return;
    }

    egui::ScrollArea::vertical()
        .id_salt("memory_nodes_scroll")
        .show(ui, |ui| {
            for node in &state.memory_nodes {
                card_frame(&pal, density).show(ui, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(
                            RichText::new(format!("[{}]", node.view))
                                .color(pal.accent)
                                .strong(),
                        );
                        ui.label(RichText::new(&node.title).strong());
                        ui.label(
                            RichText::new(format!("score: {:.2}", node.score))
                                .color(pal.warning)
                                .small(),
                        );
                    });
                    ui.label(&node.short_summary);
                    if let Some(body) = &node.body {
                        ui.label(muted(truncate_chars(body, 220), &pal).small());
                    }
                });
                ui.add_space(3.0);
            }
        });
}

/// Pestaña de integraciones: CDP, conectores Secretless y acceso remoto E2EE.
pub fn render_integrations_tab(
    ui: &mut egui::Ui,
    state: &mut DesktopState,
    commands: &mut Vec<DesktopCommand>,
) {
    let pal = state.settings.appearance.theme.palette();
    egui::ScrollArea::vertical()
        .id_salt("integrations_scroll")
        .show(ui, |ui| {
            render_cdp_section(ui, state, commands, &pal);
            ui.separator();
            render_connectors_section(ui, state, commands, &pal);
            ui.separator();
            render_remote_section(ui, state, commands, &pal);
        });
}

fn render_cdp_section(
    ui: &mut egui::Ui,
    state: &mut DesktopState,
    commands: &mut Vec<DesktopCommand>,
    pal: &ThemePalette,
) {
    let density = state.settings.appearance.density;
    ui.heading("Design Mode (CDP)");
    card_frame(pal, density).show(ui, |ui| {
        ui.horizontal_wrapped(|ui| {
            ui.label("CDP HTTP URL:");
            ui.add(
                egui::TextEdit::singleline(&mut state.cdp_http_url)
                    .hint_text("http://127.0.0.1:9222")
                    .desired_width(220.0),
            );
            if ui
                .add_enabled(!state.busy, egui::Button::new("Descubrir targets CDP"))
                .clicked()
            {
                let url = state.cdp_http_url.trim().to_string();
                if url.is_empty() {
                    state.status_line = "Error: indica la URL HTTP de CDP".to_string();
                } else {
                    commands.push(DesktopCommand::DiscoverDesignTargets(url));
                }
            }
        });

        let mut picked_ws: Option<String> = None;
        for target in &state.cdp_targets {
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    RichText::new(format!("[{}]", target.target_type))
                        .color(pal.accent)
                        .small(),
                );
                ui.label(RichText::new(&target.title).strong());
                ui.label(muted(&target.url, pal).small());
                if let Some(ws) = &target.websocket_debugger_url
                    && ui.small_button("Usar WS").clicked()
                {
                    picked_ws = Some(ws.clone());
                }
            });
        }
        if let Some(ws) = picked_ws {
            state.cdp_ws_url = ws;
        }

        ui.horizontal_wrapped(|ui| {
            ui.label("WS URL:");
            ui.add(
                egui::TextEdit::singleline(&mut state.cdp_ws_url)
                    .hint_text("ws://127.0.0.1:9222/devtools/page/...")
                    .desired_width(250.0),
            );
            ui.label("Selector CSS:");
            ui.add(
                egui::TextEdit::singleline(&mut state.cdp_selector)
                    .hint_text("#hero")
                    .desired_width(130.0),
            );
        });
        ui.horizontal_wrapped(|ui| {
            ui.label("Instrucción opcional:");
            ui.add(
                egui::TextEdit::singleline(&mut state.cdp_instruction)
                    .hint_text("Ajustar contraste y padding")
                    .desired_width(280.0),
            );
            if ui
                .add_enabled(!state.busy, egui::Button::new("Inspeccionar DOM"))
                .clicked()
            {
                let ws_url = state.cdp_ws_url.trim().to_string();
                let selector = state.cdp_selector.trim().to_string();
                if ws_url.is_empty() || selector.is_empty() {
                    state.status_line = "Error: indica WebSocket URL y selector CSS".to_string();
                } else {
                    let instruction = (!state.cdp_instruction.trim().is_empty())
                        .then(|| state.cdp_instruction.trim().to_string());
                    commands.push(DesktopCommand::InspectDesign {
                        ws_url,
                        selector,
                        session_id: state.selected_session,
                        instruction,
                    });
                }
            }
        });

        if let Some(snap) = &state.design_snapshot {
            ui.separator();
            ui.label(
                RichText::new(format!(
                    "<{}> {} — {} ({})",
                    snap.tag_name, snap.selector, snap.page_title, snap.page_url
                ))
                .color(pal.accent)
                .strong(),
            );
            if let Some(bb) = snap.bounding_box {
                ui.label(
                    muted(
                        format!("Box: x={} y={} {}x{} px", bb.x, bb.y, bb.width, bb.height),
                        pal,
                    )
                    .small(),
                );
            }
            if !snap.computed_styles.is_empty() {
                let preview: Vec<String> = snap
                    .computed_styles
                    .iter()
                    .take(6)
                    .map(|(k, v)| format!("{k}: {v}"))
                    .collect();
                ui.label(muted(format!("Estilos: {}", preview.join(" | ")), pal).small());
            }
            ui.label(
                RichText::new(truncate_chars(&snap.outer_html, 260))
                    .monospace()
                    .small(),
            );
            if let Some(reply) = &state.design_prompt_response {
                ui.label(RichText::new(format!("Agente: {reply}")).color(pal.success));
            }
        }
    });
}

fn render_connectors_section(
    ui: &mut egui::Ui,
    state: &mut DesktopState,
    commands: &mut Vec<DesktopCommand>,
    pal: &ThemePalette,
) {
    let density = state.settings.appearance.density;
    ui.heading("Conectores Secretless (GitHub / Linear)");
    card_frame(pal, density).show(ui, |ui| {
        ui.horizontal_wrapped(|ui| {
            ui.label("Proveedor:");
            egui::ComboBox::from_id_salt("connector_provider_combo")
                .selected_text(state.connector_provider.to_string())
                .show_ui(ui, |ui| {
                    ui.selectable_value(
                        &mut state.connector_provider,
                        ExternalProvider::GitHub,
                        "github",
                    );
                    ui.selectable_value(
                        &mut state.connector_provider,
                        ExternalProvider::Linear,
                        "linear",
                    );
                });
            ui.label("Destino:");
            ui.add(
                egui::TextEdit::singleline(&mut state.connector_target)
                    .hint_text("owner/repo o TEAM")
                    .desired_width(170.0),
            );
            ui.label("Secreto Vault:");
            ui.add(
                egui::TextEdit::singleline(&mut state.connector_secret)
                    .hint_text("GITHUB_TOKEN")
                    .desired_width(140.0),
            );
            ui.label("API Base (opc.):");
            ui.add(
                egui::TextEdit::singleline(&mut state.connector_api_base)
                    .hint_text("https://api.github.com")
                    .desired_width(170.0),
            );
            if ui
                .add_enabled(!state.busy, egui::Button::new("Listar incidencias"))
                .clicked()
            {
                let target = state.connector_target.trim().to_string();
                let secret = state.connector_secret.trim().to_string();
                if target.is_empty() || secret.is_empty() {
                    state.status_line =
                        "Error: indica destino y nombre de secreto en la bóveda".to_string();
                } else {
                    let api_base = (!state.connector_api_base.trim().is_empty())
                        .then(|| state.connector_api_base.trim().to_string());
                    commands.push(DesktopCommand::ListExternalIssues {
                        provider: state.connector_provider,
                        target,
                        secret_name: secret,
                        api_base,
                    });
                }
            }
        });

        if state.external_issues.is_empty() {
            ui.label(muted("Sin incidencias cargadas desde conectores.", pal));
            return;
        }
        egui::Grid::new("external_issues_grid")
            .num_columns(4)
            .striped(true)
            .show(ui, |ui| {
                for head in ["Ref", "Estado", "Título", "Etiquetas"] {
                    ui.strong(head);
                }
                ui.end_row();
                for issue in &state.external_issues {
                    ui.label(
                        RichText::new(format!("{} {}", issue.provider, issue.number_or_key))
                            .color(pal.accent)
                            .monospace(),
                    );
                    ui.label(&issue.state);
                    ui.label(&issue.title);
                    ui.label(muted(issue.labels.join(", "), pal));
                    ui.end_row();
                }
            });
    });
}

fn render_remote_section(
    ui: &mut egui::Ui,
    state: &DesktopState,
    commands: &mut Vec<DesktopCommand>,
    pal: &ThemePalette,
) {
    let density = state.settings.appearance.density;
    ui.heading("Acceso remoto y alertas E2EE");
    card_frame(pal, density).show(ui, |ui| {
        ui.horizontal_wrapped(|ui| {
            if ui
                .add_enabled(!state.busy, egui::Button::new("Actualizar estado E2EE"))
                .clicked()
            {
                commands.push(DesktopCommand::RemoteRefresh);
            }
            if ui
                .add_enabled(!state.busy, egui::Button::new("Iniciar Pairing E2EE"))
                .clicked()
            {
                commands.push(DesktopCommand::RemoteStartPairing);
            }
        });

        if let Some(status) = &state.remote_status {
            ui.label(
                RichText::new(format!(
                    "Fingerprint: {} · dispositivos: {}/{} activos · alertas pendientes: {}",
                    truncate_chars(&status.fingerprint_sha256, 24),
                    status.active_devices,
                    status.paired_devices,
                    status.pending_alerts
                ))
                .color(pal.accent),
            );
            if let Some(bind) = &status.gateway_bind {
                ui.label(muted(format!("Gateway: {bind}"), pal).small());
            }
        }

        if let Some(ticket) = &state.pairing_ticket {
            ui.label(
                RichText::new(format!("Código de emparejamiento: {}", ticket.pairing_code))
                    .color(pal.success)
                    .strong(),
            );
            ui.label(
                RichText::new(format!("URI: {}", ticket.pairing_uri))
                    .monospace()
                    .small(),
            );
            ui.label(muted(format!("Expira: {}", ticket.expires_at), pal).small());
        }

        if !state.remote_devices.is_empty() {
            ui.label(RichText::new("Dispositivos emparejados:").strong());
            for dev in &state.remote_devices {
                ui.horizontal_wrapped(|ui| {
                    let (tag, color) = if dev.revoked {
                        ("REVOCADO", pal.danger)
                    } else {
                        ("ACTIVO", pal.success)
                    };
                    ui.label(RichText::new(format!("[{tag}]")).color(color).strong());
                    ui.label(RichText::new(&dev.name).strong());
                    ui.label(
                        muted(format!("({}) seq={}", dev.device_id, dev.last_seq), pal).small(),
                    );
                    if !dev.revoked
                        && ui
                            .add_enabled(!state.busy, egui::Button::new("Revocar"))
                            .clicked()
                    {
                        commands.push(DesktopCommand::RemoteRevokeDevice(dev.device_id.clone()));
                    }
                });
            }
        }

        if !state.remote_alerts.is_empty() {
            ui.label(RichText::new("Alertas cifradas E2EE:").strong());
            for alert in &state.remote_alerts {
                let color = match alert.severity {
                    RemoteAlertSeverity::Info => pal.accent,
                    RemoteAlertSeverity::Warning => pal.warning,
                    RemoteAlertSeverity::Critical => pal.danger,
                };
                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        RichText::new(format!("[{}]", alert.severity))
                            .color(color)
                            .strong(),
                    );
                    ui.label(RichText::new(&alert.title).strong());
                    ui.label(&alert.summary);
                });
            }
        }
    });
}

/// Parsea una lista CSV de candidatos Fan-Out (`etiqueta=modelo@perfil`).
#[must_use]
pub fn parse_fanout_candidates(csv: &str, default_model: &str) -> Vec<FanOutCandidateSpec> {
    csv.split(',')
        .enumerate()
        .filter_map(|(idx, raw)| {
            let item = raw.trim();
            if item.is_empty() {
                return None;
            }
            let (label, spec_part) = match item.split_once('=') {
                Some((l, rest)) if !l.trim().is_empty() => (l.trim().to_string(), rest.trim()),
                _ => (format!("cand-{}", idx + 1), item),
            };
            let (model_part, profile) = match spec_part.split_once('@') {
                Some((m, p)) => (
                    m.trim(),
                    CapabilityProfile::from_str(p.trim()).unwrap_or_default(),
                ),
                None => (spec_part, CapabilityProfile::LocalCompact),
            };
            let model = if model_part.is_empty() {
                default_model.to_string()
            } else {
                model_part.to_string()
            };
            Some(FanOutCandidateSpec {
                label,
                model,
                profile,
                byoa_preset: None,
            })
        })
        .collect()
}
