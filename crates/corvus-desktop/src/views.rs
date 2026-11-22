//! Vistas y componentes de interfaz en `egui` para `corvus-desktop`.

use std::path::PathBuf;
use std::str::FromStr;

use corvus_core::{
    AgentEvent, AgentEventEnvelope, CapabilityProfile, DagStepStatus, DiffSummary,
    ExternalProvider, FanOutCandidateSpec, FanOutSpec, FileChangeStatus, InboxProposalStatus,
    NetworkPolicy, RemoteAlertSeverity, SessionId, SessionStatus, SkillScanVerdict, SkillStatus,
};
use egui::{Color32, RichText};

use crate::ipc::DesktopCommand;
use crate::state::{DesktopState, DesktopTab};

const COLOR_CYAN: Color32 = Color32::from_rgb(70, 210, 230);
const COLOR_AMBER: Color32 = Color32::from_rgb(245, 190, 65);
const COLOR_MUTED: Color32 = Color32::from_rgb(150, 155, 165);
const COLOR_MAGENTA: Color32 = Color32::from_rgb(205, 130, 235);

/// Renderiza toda la interfaz de escritorio y devuelve los comandos IPC disparados en este frame.
pub fn render_workspace(ui: &mut egui::Ui, state: &mut DesktopState) -> Vec<DesktopCommand> {
    let mut commands = Vec::new();

    egui::Panel::top("top_bar").show(ui, |ui| {
        render_top_bar(ui, state, &mut commands);
    });

    egui::Panel::bottom("bottom_bar").show(ui, |ui| {
        render_bottom_bar(ui, state);
    });

    egui::Panel::left("sidebar")
        .default_size(255.0)
        .min_size(210.0)
        .show(ui, |ui| {
            render_sidebar(ui, state, &mut commands);
        });

    egui::CentralPanel::default().show(ui, |ui| {
        render_central_panel(ui, state, &mut commands);
    });

    commands
}

fn render_top_bar(ui: &mut egui::Ui, state: &DesktopState, commands: &mut Vec<DesktopCommand>) {
    ui.horizontal_wrapped(|ui| {
        ui.label(RichText::new("CORVUS").color(COLOR_CYAN).strong());
        ui.label(RichText::new("ADE Zero-Trust").color(COLOR_MUTED));
        ui.separator();

        match &state.health {
            Some(health) => {
                ui.label(
                    RichText::new(format!(
                        "corvusd: OK (v{}, PID {})",
                        health.version, health.pid
                    ))
                    .color(Color32::GREEN)
                    .strong(),
                );
                let caps = format!(
                    "git:{} bwrap:{} ollama:{} act:{}",
                    yes_no(health.git_available),
                    yes_no(health.bwrap_available),
                    yes_no(health.ollama_reachable),
                    health.active_sessions
                );
                ui.label(RichText::new(caps).color(COLOR_MUTED).small());
            }
            None => {
                ui.label(
                    RichText::new("corvusd: DESCONECTADO")
                        .color(Color32::RED)
                        .strong(),
                );
            }
        }

        ui.separator();
        ui.label(
            RichText::new(format!("Modelo: {}", state.active_model_label())).color(Color32::YELLOW),
        );

        if let Some(session) = state.current_session() {
            let (net_text, net_color) = format_network_policy(&session.network_policy);
            ui.label(RichText::new(format!("Red: {net_text}")).color(net_color));
        }

        ui.separator();
        let s1_label = match &state.system1_metrics {
            Some(m) if m.labeled_examples > 0 => format!(
                "System-One: {} ej. ({:.0}% acc · v{})",
                m.labeled_examples,
                m.accuracy * 100.0,
                m.model_version
            ),
            Some(m) => format!(
                "System-One: {} ej. (v{})",
                m.labeled_examples, m.model_version
            ),
            None => "System-One: sin métricas".to_string(),
        };
        ui.label(RichText::new(s1_label).color(COLOR_CYAN));

        let pending_inbox = state.pending_inbox_count();
        let inbox_color = if pending_inbox > 0 {
            Color32::YELLOW
        } else {
            Color32::GREEN
        };
        ui.label(
            RichText::new(format!("Inbox: {pending_inbox}"))
                .color(inbox_color)
                .strong(),
        );

        let remote_alerts = state.remote_alerts_count();
        let alert_color = if remote_alerts > 0 {
            COLOR_AMBER
        } else {
            COLOR_MUTED
        };
        ui.label(
            RichText::new(format!("Alertas E2EE: {remote_alerts}"))
                .color(alert_color)
                .strong(),
        );

        if state.busy {
            ui.label(
                RichText::new("[EJECUTANDO...]")
                    .color(Color32::YELLOW)
                    .strong(),
            );
        }

        if ui
            .add_enabled(!state.busy, egui::Button::new("Refrescar"))
            .clicked()
        {
            commands.push(DesktopCommand::RefreshAll {
                selected_session: state.selected_session,
                repo_path: state.active_repo_path(),
            });
        }
    });
}

fn render_bottom_bar(ui: &mut egui::Ui, state: &DesktopState) {
    ui.horizontal_wrapped(|ui| {
        let status_color = if state.status_line.starts_with("Error:") {
            Color32::RED
        } else if state.busy {
            Color32::YELLOW
        } else {
            Color32::LIGHT_GRAY
        };
        ui.label(RichText::new("Estado:").color(COLOR_MUTED));
        ui.label(RichText::new(&state.status_line).color(status_color));
        ui.separator();
        ui.label(
            RichText::new(format!("Socket: {}", state.socket_path.display()))
                .color(COLOR_MUTED)
                .small(),
        );
    });
}

fn render_sidebar(ui: &mut egui::Ui, state: &mut DesktopState, commands: &mut Vec<DesktopCommand>) {
    ui.horizontal(|ui| {
        ui.heading("Sesiones");
        if ui
            .add_enabled(!state.busy, egui::Button::new("↻"))
            .on_hover_text("Refrescar sesiones y estado")
            .clicked()
        {
            commands.push(DesktopCommand::RefreshAll {
                selected_session: state.selected_session,
                repo_path: state.active_repo_path(),
            });
        }
    });

    ui.separator();
    ui.collapsing("Nueva sesión en worktree", |ui| {
        ui.label(RichText::new("Repositorio Git:").small());
        ui.add(
            egui::TextEdit::singleline(&mut state.new_session_repo)
                .hint_text("/ruta/al/repo")
                .desired_width(f32::INFINITY),
        );
        ui.label(RichText::new("Modelo LLM:").small());
        ui.add(
            egui::TextEdit::singleline(&mut state.new_session_model)
                .hint_text("gemma4:e4b-it-qat")
                .desired_width(f32::INFINITY),
        );
        ui.horizontal(|ui| {
            ui.label(RichText::new("Perfil:").small());
            egui::ComboBox::from_id_salt("new_session_profile_combo")
                .selected_text(state.new_session_profile.to_string())
                .show_ui(ui, |ui| {
                    ui.selectable_value(
                        &mut state.new_session_profile,
                        CapabilityProfile::LocalCompact,
                        "local-compact",
                    );
                    ui.selectable_value(
                        &mut state.new_session_profile,
                        CapabilityProfile::LocalMedium,
                        "local-medium",
                    );
                    ui.selectable_value(
                        &mut state.new_session_profile,
                        CapabilityProfile::Frontier,
                        "frontier",
                    );
                });
        });

        if ui
            .add_enabled(!state.busy, egui::Button::new("Crear sesión"))
            .clicked()
        {
            let repo = state.new_session_repo.trim();
            let model = state.new_session_model.trim();
            if repo.is_empty() || model.is_empty() {
                state.status_line = "Error: indica la ruta del repositorio y el modelo".to_string();
            } else {
                commands.push(DesktopCommand::CreateSession {
                    repo_path: PathBuf::from(repo),
                    model: model.to_string(),
                    profile: state.new_session_profile,
                });
            }
        }
    });

    ui.separator();

    if state.sessions.is_empty() {
        ui.label(
            RichText::new("Sin sesiones registradas.\nCrea una arriba o refresca desde corvusd.")
                .color(COLOR_MUTED),
        );
        return;
    }

    let mut clicked_session: Option<SessionId> = None;
    egui::ScrollArea::vertical()
        .id_salt("sidebar_sessions_scroll")
        .show(ui, |ui| {
            for session in &state.sessions {
                let is_selected = state.selected_session == Some(session.session_id);
                let (status_tag, status_color) = format_session_status(session.status);
                let short_id = short_id(&session.session_id.to_string());

                ui.group(|ui| {
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(format!("[{status_tag}]"))
                                .color(status_color)
                                .strong()
                                .small(),
                        );
                        if ui
                            .selectable_label(
                                is_selected,
                                RichText::new(&session.branch_name).strong(),
                            )
                            .clicked()
                        {
                            clicked_session = Some(session.session_id);
                        }
                    });
                    ui.label(
                        RichText::new(format!(
                            "{short_id} · {} · {}",
                            session.model, session.profile
                        ))
                        .color(COLOR_MUTED)
                        .small(),
                    );
                });
                ui.add_space(2.0);
            }
        });

    if let Some(session_id) = clicked_session {
        state.select_session(session_id);
        commands.push(DesktopCommand::RefreshSession(session_id));
    }
}

fn render_central_panel(
    ui: &mut egui::Ui,
    state: &mut DesktopState,
    commands: &mut Vec<DesktopCommand>,
) {
    render_tab_selector(ui, state);
    ui.separator();

    match state.active_tab {
        DesktopTab::Sessions => render_sessions_tab(ui, state, commands),
        DesktopTab::Diff => render_diff_tab(ui, state, commands),
        DesktopTab::Inbox => render_inbox_tab(ui, state, commands),
        DesktopTab::Skills => render_skills_tab(ui, state, commands),
        DesktopTab::Orchestration => render_orchestration_tab(ui, state, commands),
        DesktopTab::Memory => render_memory_tab(ui, state, commands),
        DesktopTab::Hito4Tools => render_hito4_tab(ui, state, commands),
    }
}

fn render_tab_selector(ui: &mut egui::Ui, state: &mut DesktopState) {
    let pending_inbox = state.pending_inbox_count();
    let quarantined_skills = state.quarantined_skills_count();
    let alerts_count = state.remote_alerts_count();

    ui.horizontal_wrapped(|ui| {
        for tab in DesktopTab::ALL {
            let label = match tab {
                DesktopTab::Inbox if pending_inbox > 0 => format!("Inbox ({pending_inbox})"),
                DesktopTab::Skills if quarantined_skills > 0 => {
                    format!("Skills ({quarantined_skills}?)")
                }
                DesktopTab::Hito4Tools if alerts_count > 0 => {
                    format!("CDP / Conectores / E2EE ({alerts_count})")
                }
                _ => tab.title().to_string(),
            };
            ui.selectable_value(&mut state.active_tab, tab, label);
        }
    });
}

fn render_sessions_tab(
    ui: &mut egui::Ui,
    state: &mut DesktopState,
    commands: &mut Vec<DesktopCommand>,
) {
    let Some(session) = state.current_session().cloned() else {
        ui.label(
            RichText::new("Selecciona o crea una sesión en la barra lateral para comenzar.")
                .color(COLOR_MUTED),
        );
        return;
    };

    ui.group(|ui| {
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new("Rama:").color(COLOR_MUTED));
            ui.label(RichText::new(&session.branch_name).strong());
            ui.separator();
            ui.label(RichText::new("Worktree:").color(COLOR_MUTED));
            ui.label(RichText::new(session.worktree_path.display().to_string()).monospace());
            ui.separator();
            if ui
                .add_enabled(!state.busy, egui::Button::new("Refrescar sesión"))
                .clicked()
            {
                commands.push(DesktopCommand::RefreshSession(session.session_id));
            }
        });
    });

    ui.add_space(4.0);
    ui.horizontal(|ui| {
        let prompt_resp = ui.add(
            egui::TextEdit::singleline(&mut state.prompt_input)
                .hint_text("Escribe una instrucción para el agente en esta sesión...")
                .desired_width((ui.available_width() - 120.0).max(120.0)),
        );
        let submit_enter =
            prompt_resp.lost_focus() && ui.ctx().input(|i| i.key_pressed(egui::Key::Enter));
        let submit_click = ui
            .add_enabled(!state.busy, egui::Button::new("Enviar Prompt"))
            .clicked();

        if (submit_click || submit_enter) && !state.busy {
            let prompt = state.prompt_input.trim().to_string();
            if prompt.is_empty() {
                state.status_line = "Error: el prompt no puede estar vacío".to_string();
            } else {
                state.prompt_input.clear();
                commands.push(DesktopCommand::SendPrompt {
                    session_id: session.session_id,
                    prompt,
                });
            }
        }
    });

    ui.add_space(4.0);
    ui.collapsing(
        format!("Checkpoints sombra ({})", state.checkpoints.len()),
        |ui| {
            if state.checkpoints.is_empty() {
                ui.label(RichText::new("Sin checkpoints registrados.").color(COLOR_MUTED));
            } else {
                egui::Grid::new("checkpoints_grid")
                    .num_columns(4)
                    .striped(true)
                    .show(ui, |ui| {
                        for cp in &state.checkpoints {
                            ui.label(
                                RichText::new(format!("#{:03} {}", cp.seq, cp.id))
                                    .color(COLOR_MAGENTA)
                                    .monospace(),
                            );
                            ui.label(&cp.label);
                            ui.label(
                                RichText::new(cp.created_at.format("%H:%M:%S").to_string())
                                    .color(COLOR_MUTED),
                            );
                            if ui
                                .add_enabled(!state.busy, egui::Button::new("Rollback"))
                                .clicked()
                            {
                                commands.push(DesktopCommand::Rollback {
                                    session_id: session.session_id,
                                    checkpoint_id: cp.id.clone(),
                                });
                            }
                            ui.end_row();
                        }
                    });
            }
        },
    );

    ui.separator();
    ui.heading(format!("Stream de Eventos ({})", state.events.len()));

    if state.events.is_empty() {
        ui.label(
            RichText::new("Sin eventos registrados para la sesión activa.").color(COLOR_MUTED),
        );
        return;
    }

    egui::ScrollArea::vertical()
        .id_salt("events_stream_scroll")
        .show(ui, |ui| {
            for env in &state.events {
                render_event_row(ui, env);
            }
        });
}

fn render_diff_tab(
    ui: &mut egui::Ui,
    state: &mut DesktopState,
    commands: &mut Vec<DesktopCommand>,
) {
    let Some(session_id) = state.selected_session else {
        ui.label(
            RichText::new("Selecciona una sesión para inspeccionar y anotar su diff.")
                .color(COLOR_MUTED),
        );
        return;
    };

    ui.horizontal_wrapped(|ui| {
        ui.heading("Diff del Worktree");
        if let Some(diff) = &state.diff {
            ui.label(RichText::new(format!("+{}", diff.total_additions)).color(Color32::GREEN));
            ui.label(RichText::new(format!("-{}", diff.total_deletions)).color(Color32::RED));
            ui.label(RichText::new(format!("({} archivos)", diff.files.len())).color(COLOR_MUTED));
        }
        if ui
            .add_enabled(!state.busy, egui::Button::new("Refrescar Diff"))
            .clicked()
        {
            commands.push(DesktopCommand::RefreshSession(session_id));
        }
    });

    ui.group(|ui| {
        ui.label(RichText::new("Anotar línea del diff:").strong());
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

            let pending_anns = state
                .diff_annotations
                .iter()
                .filter(|a| !a.resolved)
                .count();
            if ui
                .add_enabled(
                    !state.busy && pending_anns > 0,
                    egui::Button::new(format!("Enviar revisión ({pending_anns})")),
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
                        ("RESUELTA", Color32::GREEN)
                    } else {
                        ("PENDIENTE", Color32::YELLOW)
                    };
                    ui.horizontal_wrapped(|ui| {
                        ui.label(RichText::new(format!("[{badge}]")).color(color).strong());
                        ui.label(
                            RichText::new(format!("{}:{}", ann.file_path, ann.line))
                                .color(COLOR_CYAN)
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
        ui.label(RichText::new("Sin diff cargado todavía.").color(COLOR_MUTED));
        return;
    };

    if diff.files.is_empty() && diff.unified_patch.trim().is_empty() {
        ui.label(RichText::new("Worktree limpio (sin cambios pendientes).").color(COLOR_MUTED));
        return;
    }

    egui::ScrollArea::vertical()
        .id_salt("diff_patch_scroll")
        .show(ui, |ui| {
            for file in &diff.files {
                let status_char = match file.status {
                    FileChangeStatus::Modified => "M",
                    FileChangeStatus::Added => "A",
                    FileChangeStatus::Deleted => "D",
                    FileChangeStatus::Renamed => "R",
                    FileChangeStatus::Untracked => "?",
                };
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(format!("[{status_char}]"))
                            .color(Color32::YELLOW)
                            .monospace()
                            .strong(),
                    );
                    ui.label(RichText::new(&file.path).monospace());
                    ui.label(
                        RichText::new(format!("+{} -{}", file.additions, file.deletions))
                            .color(COLOR_MUTED)
                            .small(),
                    );
                });
            }

            if !diff.unified_patch.trim().is_empty() {
                ui.separator();
                render_colored_unified_patch(ui, diff);
            }
        });
}

fn render_colored_unified_patch(ui: &mut egui::Ui, diff: &DiffSummary) {
    for raw_line in diff.unified_patch.lines() {
        let color = if raw_line.starts_with("@@") {
            COLOR_CYAN
        } else if raw_line.starts_with("+++")
            || raw_line.starts_with("---")
            || raw_line.starts_with("diff ")
            || raw_line.starts_with("index ")
        {
            Color32::YELLOW
        } else if raw_line.starts_with('+') {
            Color32::GREEN
        } else if raw_line.starts_with('-') {
            Color32::RED
        } else {
            Color32::LIGHT_GRAY
        };

        ui.label(RichText::new(raw_line).color(color).monospace());
    }
}

fn render_inbox_tab(
    ui: &mut egui::Ui,
    state: &mut DesktopState,
    commands: &mut Vec<DesktopCommand>,
) {
    // Atajos de teclado [A] Aprobar y [X] Rechazar cuando no hay foco en texto.
    if !ui.ctx().egui_wants_keyboard_input()
        && !state.busy
        && let Some(target) = state.target_pending_proposal()
    {
        let approve_key = ui.ctx().input(|i| i.key_pressed(egui::Key::A));
        let reject_key = ui.ctx().input(|i| i.key_pressed(egui::Key::X));
        if approve_key {
            commands.push(DesktopCommand::DecideInbox {
                proposal_id: target.id.clone(),
                approve: true,
            });
        } else if reject_key {
            commands.push(DesktopCommand::DecideInbox {
                proposal_id: target.id.clone(),
                approve: false,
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
                .color(COLOR_CYAN)
                .small(),
        );
    });

    if let Some(m) = &state.system1_metrics {
        ui.label(
            RichText::new(format!(
                "System-One v{} · decisiones: {} · etiquetados: {} · precisión: {:.1}% · Brier: {:.3}",
                m.model_version,
                m.total_decisions,
                m.labeled_examples,
                m.accuracy * 100.0,
                m.brier_score
            ))
            .color(COLOR_MUTED)
            .small(),
        );
    }

    ui.separator();

    if state.inbox_proposals.is_empty() {
        ui.label(RichText::new("No hay propuestas en el Inbox todavía.").color(COLOR_MUTED));
        return;
    }

    let mut selected_idx = None;
    egui::ScrollArea::vertical()
        .id_salt("inbox_proposals_scroll")
        .show(ui, |ui| {
            for (idx, prop) in state.inbox_proposals.iter().enumerate() {
                let is_selected = idx == state.selected_proposal;
                let (badge_text, badge_color) = format_proposal_status(prop.status);
                let is_pending = prop.status == InboxProposalStatus::Pending;

                ui.group(|ui| {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(
                            RichText::new(format!("[{badge_text}]"))
                                .color(badge_color)
                                .strong(),
                        );
                        ui.label(RichText::new(prop.kind.to_string()).color(COLOR_CYAN));
                        if ui
                            .selectable_label(is_selected, RichText::new(&prop.title).strong())
                            .clicked()
                        {
                            selected_idx = Some(idx);
                        }
                    });

                    ui.label(&prop.sanitized_summary);
                    if !prop.rationale.trim().is_empty() {
                        ui.label(
                            RichText::new(format!("Motivo: {}", prop.rationale))
                                .color(COLOR_MUTED)
                                .small(),
                        );
                    }

                    let pct = (prop.confidence.clamp(0.0, 1.0) * 100.0).round();
                    let rec_color = match prop.recommended_action.as_str() {
                        "approve" => Color32::GREEN,
                        "reject" => Color32::RED,
                        _ => Color32::YELLOW,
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
                        if ui
                            .add_enabled(
                                !state.busy && is_pending,
                                egui::Button::new("Aprobar [A]"),
                            )
                            .clicked()
                        {
                            selected_idx = Some(idx);
                            commands.push(DesktopCommand::DecideInbox {
                                proposal_id: prop.id.clone(),
                                approve: true,
                            });
                        }
                        if ui
                            .add_enabled(
                                !state.busy && is_pending,
                                egui::Button::new("Rechazar [X]"),
                            )
                            .clicked()
                        {
                            selected_idx = Some(idx);
                            commands.push(DesktopCommand::DecideInbox {
                                proposal_id: prop.id.clone(),
                                approve: false,
                            });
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

fn render_skills_tab(ui: &mut egui::Ui, state: &DesktopState, commands: &mut Vec<DesktopCommand>) {
    ui.heading(format!(
        "Registro Zero-Trust de Skills ({} en cuarentena / {})",
        state.quarantined_skills_count(),
        state.skills.len()
    ));
    ui.separator();

    if state.skills.is_empty() {
        ui.label(RichText::new("No hay skills instaladas.").color(COLOR_MUTED));
        return;
    }

    egui::ScrollArea::vertical()
        .id_salt("skills_list_scroll")
        .show(ui, |ui| {
            for skill in &state.skills {
                let (status_tag, status_color) = format_skill_status(skill.status);
                let verdict_color = match skill.scan_report.verdict {
                    SkillScanVerdict::Safe => Color32::GREEN,
                    SkillScanVerdict::Review => Color32::YELLOW,
                    SkillScanVerdict::Block => Color32::RED,
                };

                ui.group(|ui| {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(
                            RichText::new(format!("[{status_tag}]"))
                                .color(status_color)
                                .strong(),
                        );
                        ui.label(RichText::new(&skill.manifest.name).strong());
                        ui.label(
                            RichText::new(format!("v{}", skill.manifest.version)).color(COLOR_CYAN),
                        );
                        ui.label(
                            RichText::new(format!("modo: {}", skill.manifest.execution_mode))
                                .color(COLOR_MUTED),
                        );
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

                    if !skill.scan_report.findings.is_empty() {
                        for finding in &skill.scan_report.findings {
                            ui.label(
                                RichText::new(format!(
                                    "  • [{} / {}] {}",
                                    finding.severity, finding.code, finding.message
                                ))
                                .color(COLOR_MUTED)
                                .small(),
                            );
                        }
                    }

                    ui.horizontal(|ui| {
                        let can_approve = !state.busy && skill.status != SkillStatus::Active;
                        let can_reject = !state.busy && skill.status != SkillStatus::Rejected;

                        if ui
                            .add_enabled(can_approve, egui::Button::new("Aprobar"))
                            .clicked()
                        {
                            commands.push(DesktopCommand::DecideSkill {
                                name: skill.manifest.name.clone(),
                                approve: true,
                            });
                        }
                        if ui
                            .add_enabled(can_reject, egui::Button::new("Rechazar"))
                            .clicked()
                        {
                            commands.push(DesktopCommand::DecideSkill {
                                name: skill.manifest.name.clone(),
                                approve: false,
                            });
                        }
                    });
                });
                ui.add_space(4.0);
            }
        });
}

fn render_orchestration_tab(
    ui: &mut egui::Ui,
    state: &mut DesktopState,
    commands: &mut Vec<DesktopCommand>,
) {
    egui::ScrollArea::vertical()
        .id_salt("orchestration_scroll")
        .show(ui, |ui| {
            ui.heading("Fan-Out Best-of-N");
            ui.group(|ui| {
                ui.label("Prompt paralelo:");
                ui.add(
                    egui::TextEdit::singleline(&mut state.fanout_prompt)
                        .hint_text("Implementa test unitario para el parser")
                        .desired_width(f32::INFINITY),
                );
                ui.label("Candidatos CSV (etiqueta=modelo@perfil):");
                ui.add(
                    egui::TextEdit::singleline(&mut state.fanout_candidates_csv)
                        .hint_text("compact=gemma4:e4b-it-qat@local-compact,medium=qwen2.5-coder:14b@local-medium")
                        .desired_width(f32::INFINITY),
                );

                if ui
                    .add_enabled(!state.busy, egui::Button::new("Ejecutar Fan-Out"))
                    .clicked()
                {
                    let prompt = state.fanout_prompt.trim().to_string();
                    let candidates = parse_fanout_candidates(
                        &state.fanout_candidates_csv,
                        &state.new_session_model,
                    );
                    match (state.active_repo_path(), prompt.is_empty(), candidates.is_empty()) {
                        (None, _, _) => {
                            state.status_line =
                                "Error: selecciona una sesión o indica un repositorio base"
                                    .to_string();
                        }
                        (_, true, _) => {
                            state.status_line =
                                "Error: indica un prompt para la carrera Fan-Out".to_string();
                        }
                        (_, _, true) => {
                            state.status_line =
                                "Error: indica al menos un candidato válido".to_string();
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

            if let Some(report) = &state.fanout_report {
                ui.label(
                    RichText::new(format!(
                        "Run {} · ganador: {} · duración: {} ms",
                        report.run_id,
                        report.winner_label.as_deref().unwrap_or("ninguno"),
                        report.total_duration_ms
                    ))
                    .color(COLOR_CYAN)
                    .strong(),
                );
                egui::Grid::new("fanout_results_grid")
                    .num_columns(6)
                    .striped(true)
                    .show(ui, |ui| {
                        ui.strong("Etiqueta");
                        ui.strong("Backend");
                        ui.strong("Rama");
                        ui.strong("Score");
                        ui.strong("Tokens");
                        ui.strong("Estado");
                        ui.end_row();

                        for cand in &report.candidates {
                            ui.label(&cand.label);
                            ui.label(&cand.backend);
                            ui.label(RichText::new(&cand.branch_name).monospace());
                            ui.label(cand.score.to_string());
                            ui.label(cand.total_tokens.to_string());
                            let (tag, color) = if cand.success {
                                ("OK", Color32::GREEN)
                            } else {
                                ("FAIL", Color32::RED)
                            };
                            ui.label(RichText::new(tag).color(color).strong());
                            ui.end_row();
                        }
                    });
            }

            ui.separator();
            ui.heading("Pipeline DAG Declarativo (TOML)");
            ui.group(|ui| {
                ui.add(
                    egui::TextEdit::multiline(&mut state.dag_toml_input)
                        .code_editor()
                        .desired_rows(7)
                        .desired_width(f32::INFINITY),
                );
                let has_session = state.selected_session.is_some();
                if ui
                    .add_enabled(!state.busy && has_session, egui::Button::new("Ejecutar DAG"))
                    .clicked()
                    && let Some(session_id) = state.selected_session
                {
                    commands.push(DesktopCommand::RunDag {
                        session_id,
                        pipeline_toml: state.dag_toml_input.clone(),
                    });
                }
                if !has_session {
                    ui.label(
                        RichText::new("Selecciona una sesión en la barra lateral para ejecutar el DAG.")
                            .color(COLOR_MUTED)
                            .small(),
                    );
                }
            });

            if let Some(dag) = &state.dag_report {
                let (state_text, state_color) = if dag.succeeded {
                    ("EXITOSO", Color32::GREEN)
                } else {
                    ("CON FALLOS", Color32::RED)
                };
                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        RichText::new(format!("Pipeline '{}' ({})", dag.pipeline_name, dag.run_id))
                            .strong(),
                    );
                    ui.label(RichText::new(state_text).color(state_color).strong());
                    ui.label(
                        RichText::new(format!("{} ms", dag.total_duration_ms)).color(COLOR_MUTED),
                    );
                });

                egui::Grid::new("dag_results_grid")
                    .num_columns(5)
                    .striped(true)
                    .show(ui, |ui| {
                        ui.strong("Paso");
                        ui.strong("Tipo");
                        ui.strong("Estado");
                        ui.strong("Duración");
                        ui.strong("Salida");
                        ui.end_row();

                        for step in &dag.steps {
                            ui.label(RichText::new(&step.step_id).monospace());
                            ui.label(step.kind.to_string());
                            let st_color = match step.status {
                                DagStepStatus::Succeeded => Color32::GREEN,
                                DagStepStatus::Failed => Color32::RED,
                                DagStepStatus::Skipped => COLOR_MUTED,
                            };
                            ui.label(RichText::new(step.status.to_string()).color(st_color).strong());
                            ui.label(format!("{} ms", step.duration_ms));
                            let preview = step
                                .error
                                .as_deref()
                                .unwrap_or(step.output.as_str());
                            ui.label(truncate_chars(preview, 80));
                            ui.end_row();
                        }
                    });
            }
        });
}

fn render_memory_tab(
    ui: &mut egui::Ui,
    state: &mut DesktopState,
    commands: &mut Vec<DesktopCommand>,
) {
    ui.heading("Context Graph Temporal & Bóveda Obsidian");

    if let Some(stats) = &state.memory_stats {
        ui.group(|ui| {
            ui.horizontal_wrapped(|ui| {
                ui.label(format!(
                    "Nodos: {} ({} activos, {} reemplazados)",
                    stats.total_nodes, stats.active_nodes, stats.superseded_nodes
                ));
                ui.separator();
                ui.label(format!("Aristas: {}", stats.total_edges));
                ui.separator();
                ui.label(format!(
                    "Proyecto: {} · Global: {} · Inbox pendiente: {}",
                    stats.project_nodes, stats.global_nodes, stats.pending_inbox
                ));
            });
            ui.label(
                RichText::new(format!("Vault Obsidian: {}", stats.vault_path.display()))
                    .color(COLOR_MUTED)
                    .small(),
            );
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
            match (
                state.active_repo_path(),
                state.memory_query_input.trim().is_empty(),
            ) {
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
                    commands.push(DesktopCommand::QueryMemory {
                        repo_path,
                        query: state.memory_query_input.trim().to_string(),
                    });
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
        ui.label(RichText::new("Sin resultados recuperados del Context Graph.").color(COLOR_MUTED));
        return;
    }

    egui::ScrollArea::vertical()
        .id_salt("memory_nodes_scroll")
        .show(ui, |ui| {
            for node in &state.memory_nodes {
                ui.group(|ui| {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(
                            RichText::new(format!("[{}]", node.view))
                                .color(COLOR_CYAN)
                                .strong(),
                        );
                        ui.label(RichText::new(&node.title).strong());
                        ui.label(
                            RichText::new(format!("score: {:.2}", node.score))
                                .color(Color32::YELLOW)
                                .small(),
                        );
                    });
                    ui.label(&node.short_summary);
                    if let Some(body) = &node.body {
                        ui.label(
                            RichText::new(truncate_chars(body, 220))
                                .color(COLOR_MUTED)
                                .small(),
                        );
                    }
                });
                ui.add_space(3.0);
            }
        });
}

fn render_hito4_tab(
    ui: &mut egui::Ui,
    state: &mut DesktopState,
    commands: &mut Vec<DesktopCommand>,
) {
    egui::ScrollArea::vertical()
        .id_salt("hito4_tools_scroll")
        .show(ui, |ui| {
            render_cdp_section(ui, state, commands);
            ui.separator();
            render_connectors_section(ui, state, commands);
            ui.separator();
            render_remote_e2ee_section(ui, state, commands);
        });
}

fn render_cdp_section(
    ui: &mut egui::Ui,
    state: &mut DesktopState,
    commands: &mut Vec<DesktopCommand>,
) {
    ui.heading("Design Mode (CDP)");
    ui.group(|ui| {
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
                        .color(COLOR_CYAN)
                        .small(),
                );
                ui.label(RichText::new(&target.title).strong());
                ui.label(RichText::new(&target.url).color(COLOR_MUTED).small());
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
                .color(COLOR_CYAN)
                .strong(),
            );
            if let Some(bb) = snap.bounding_box {
                ui.label(
                    RichText::new(format!(
                        "Box: x={} y={} {}x{} px",
                        bb.x, bb.y, bb.width, bb.height
                    ))
                    .color(COLOR_MUTED)
                    .small(),
                );
            }
            if !snap.computed_styles.is_empty() {
                let styles_preview: Vec<String> = snap
                    .computed_styles
                    .iter()
                    .take(6)
                    .map(|(k, v)| format!("{k}: {v}"))
                    .collect();
                ui.label(
                    RichText::new(format!("Estilos: {}", styles_preview.join(" | ")))
                        .color(COLOR_MUTED)
                        .small(),
                );
            }
            ui.label(
                RichText::new(truncate_chars(&snap.outer_html, 260))
                    .monospace()
                    .small(),
            );
            if let Some(reply) = &state.design_prompt_response {
                ui.label(RichText::new(format!("Agente: {reply}")).color(Color32::GREEN));
            }
        }
    });
}

fn render_connectors_section(
    ui: &mut egui::Ui,
    state: &mut DesktopState,
    commands: &mut Vec<DesktopCommand>,
) {
    ui.heading("Conectores Secretless (GitHub / Linear)");
    ui.group(|ui| {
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
            ui.label(
                RichText::new("Sin incidencias cargadas desde conectores.").color(COLOR_MUTED),
            );
        } else {
            egui::Grid::new("external_issues_grid")
                .num_columns(4)
                .striped(true)
                .show(ui, |ui| {
                    ui.strong("Ref");
                    ui.strong("Estado");
                    ui.strong("Título");
                    ui.strong("Etiquetas");
                    ui.end_row();

                    for issue in &state.external_issues {
                        ui.label(
                            RichText::new(format!("{} {}", issue.provider, issue.number_or_key))
                                .color(COLOR_CYAN)
                                .monospace(),
                        );
                        ui.label(&issue.state);
                        ui.label(&issue.title);
                        ui.label(RichText::new(issue.labels.join(", ")).color(COLOR_MUTED));
                        ui.end_row();
                    }
                });
        }
    });
}

fn render_remote_e2ee_section(
    ui: &mut egui::Ui,
    state: &DesktopState,
    commands: &mut Vec<DesktopCommand>,
) {
    ui.heading("Acceso Remoto & Alertas E2EE");
    ui.group(|ui| {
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
                .color(COLOR_CYAN),
            );
            if let Some(bind) = &status.gateway_bind {
                ui.label(
                    RichText::new(format!("Gateway: {bind}"))
                        .color(COLOR_MUTED)
                        .small(),
                );
            }
        }

        if let Some(ticket) = &state.pairing_ticket {
            ui.group(|ui| {
                ui.label(
                    RichText::new(format!("Código de emparejamiento: {}", ticket.pairing_code))
                        .color(Color32::GREEN)
                        .strong(),
                );
                ui.label(
                    RichText::new(format!("URI: {}", ticket.pairing_uri))
                        .monospace()
                        .small(),
                );
                ui.label(
                    RichText::new(format!("Expira: {}", ticket.expires_at))
                        .color(COLOR_MUTED)
                        .small(),
                );
            });
        }

        if !state.remote_devices.is_empty() {
            ui.label(RichText::new("Dispositivos emparejados:").strong());
            for dev in &state.remote_devices {
                ui.horizontal_wrapped(|ui| {
                    let (tag, color) = if dev.revoked {
                        ("REVOCADO", Color32::RED)
                    } else {
                        ("ACTIVO", Color32::GREEN)
                    };
                    ui.label(RichText::new(format!("[{tag}]")).color(color).strong());
                    ui.label(RichText::new(&dev.name).strong());
                    ui.label(
                        RichText::new(format!("({}) seq={}", dev.device_id, dev.last_seq))
                            .color(COLOR_MUTED)
                            .small(),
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
                let sev_color = match alert.severity {
                    RemoteAlertSeverity::Info => COLOR_CYAN,
                    RemoteAlertSeverity::Warning => Color32::YELLOW,
                    RemoteAlertSeverity::Critical => Color32::RED,
                };
                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        RichText::new(format!("[{}]", alert.severity))
                            .color(sev_color)
                            .strong(),
                    );
                    ui.label(RichText::new(&alert.title).strong());
                    ui.label(&alert.summary);
                });
            }
        }
    });
}

fn render_event_row(ui: &mut egui::Ui, env: &AgentEventEnvelope) {
    let ts = env.timestamp.format("%H:%M:%S").to_string();
    let (tag, color, detail) = format_agent_event(&env.event);
    ui.horizontal_wrapped(|ui| {
        ui.label(RichText::new(ts).color(COLOR_MUTED).monospace().small());
        ui.label(
            RichText::new(format!("[{tag}]"))
                .color(color)
                .monospace()
                .strong(),
        );
        ui.label(detail);
    });
}

fn format_agent_event(event: &AgentEvent) -> (&'static str, Color32, String) {
    match event {
        AgentEvent::SessionCreated {
            repo_path,
            model,
            profile,
        } => (
            "SESIÓN",
            COLOR_CYAN,
            format!("{} ({model}, {profile})", repo_path.display()),
        ),
        AgentEvent::WorktreePrepared {
            worktree_path,
            branch_name,
        } => (
            "WORKTREE",
            COLOR_CYAN,
            format!("{branch_name} -> {}", worktree_path.display()),
        ),
        AgentEvent::CheckpointCreated {
            checkpoint_id,
            label,
            ..
        } => (
            "CHECKPOINT",
            COLOR_MAGENTA,
            format!("{checkpoint_id} ({label})"),
        ),
        AgentEvent::PromptSubmitted { prompt } => ("PROMPT", Color32::LIGHT_BLUE, prompt.clone()),
        AgentEvent::LlmTurnStarted {
            iteration,
            model,
            estimated_tokens,
        } => (
            "LLM",
            Color32::GRAY,
            format!("turno #{iteration} ({model}, ~{estimated_tokens} tok)"),
        ),
        AgentEvent::ToolCallRequested {
            tool_name,
            arguments_preview,
        } => (
            "TOOL->",
            Color32::YELLOW,
            format!("{tool_name}({arguments_preview})"),
        ),
        AgentEvent::ToolCallCompleted {
            tool_name,
            success,
            output_preview,
        } => (
            if *success { "TOOL OK" } else { "TOOL ERR" },
            if *success {
                Color32::GREEN
            } else {
                Color32::RED
            },
            format!("{tool_name}: {output_preview}"),
        ),
        AgentEvent::ToolCallBlocked { tool_name, reason } => {
            ("BLOQUEADO", Color32::RED, format!("{tool_name}: {reason}"))
        }
        AgentEvent::AssistantMessage {
            content,
            tokens_used,
        } => (
            "ASISTENTE",
            Color32::GREEN,
            format!("({tokens_used} tok) {content}"),
        ),
        AgentEvent::DiffUpdated {
            files_changed,
            total_additions,
            total_deletions,
        } => (
            "DIFF",
            COLOR_CYAN,
            format!("{files_changed} archivos (+{total_additions} -{total_deletions})"),
        ),
        AgentEvent::CheckpointRolledBack { checkpoint_id } => (
            "ROLLBACK",
            COLOR_MAGENTA,
            format!("revertido a {checkpoint_id}"),
        ),
        AgentEvent::CircuitBreakerTriggered { reason } => (
            "BREAKER",
            Color32::RED,
            format!("circuit breaker activado: {reason}"),
        ),
        AgentEvent::SessionFinished { status } => {
            ("FIN", COLOR_MUTED, format!("estado final: {status:?}"))
        }
        AgentEvent::ErrorOccurred { message } => ("ERROR", Color32::RED, message.clone()),
        AgentEvent::MemoryRetrieved {
            nodes_count,
            views,
            used_summaries_only,
        } => {
            let views_str: Vec<String> = views.iter().map(ToString::to_string).collect();
            let mode = if *used_summaries_only {
                "resúmenes"
            } else {
                "completo"
            };
            (
                "MEMORIA<-",
                COLOR_CYAN,
                format!("{nodes_count} nodos [{}] ({mode})", views_str.join(",")),
            )
        }
        AgentEvent::MemoryRecorded {
            node_id,
            layer,
            is_global,
        } => {
            let scope = if *is_global { "global" } else { "proyecto" };
            (
                "MEMORIA+",
                Color32::GREEN,
                format!("{node_id} ({layer}, {scope})"),
            )
        }
        AgentEvent::InboxProposalCreated {
            proposal_id,
            kind,
            title,
        } => (
            "INBOX+",
            Color32::YELLOW,
            format!("{proposal_id} [{kind}] {title}"),
        ),
        AgentEvent::InboxProposalDecided {
            proposal_id,
            approved,
        } => (
            if *approved { "INBOX OK" } else { "INBOX NO" },
            if *approved {
                Color32::GREEN
            } else {
                Color32::RED
            },
            format!("propuesta {proposal_id}"),
        ),
        AgentEvent::SystemOneTrained {
            labeled_examples,
            accuracy_pct,
        } => (
            "SYSTEM-1",
            COLOR_MAGENTA,
            format!("entrenado: {labeled_examples} ej. ({accuracy_pct}% acc)"),
        ),
        AgentEvent::SkillQuarantined {
            name,
            version,
            risk_score,
        } => (
            "SKILL?",
            Color32::YELLOW,
            format!("{name} v{version} en cuarentena (riesgo {risk_score})"),
        ),
        AgentEvent::SkillStatusChanged { name, status } => {
            let (_, color) = format_skill_status(*status);
            ("SKILL", color, format!("{name} -> {status}"))
        }
        AgentEvent::SkillExecuted {
            name,
            mode,
            success,
        } => (
            if *success { "SKILL OK" } else { "SKILL ERR" },
            if *success {
                Color32::GREEN
            } else {
                Color32::RED
            },
            format!("{name} ({mode})"),
        ),
        AgentEvent::ByoaExecuted {
            preset,
            exit_code,
            duration_ms,
        } => (
            "BYOA",
            if *exit_code == 0 {
                COLOR_CYAN
            } else {
                Color32::RED
            },
            format!("{preset} exit={exit_code} ({duration_ms} ms)"),
        ),
        AgentEvent::FanOutCompleted {
            run_id,
            candidates,
            winner,
        } => (
            "FANOUT",
            Color32::LIGHT_BLUE,
            format!(
                "{run_id}: {candidates} cand., ganador={}",
                winner.as_deref().unwrap_or("ninguno")
            ),
        ),
        AgentEvent::DagStepFinished {
            pipeline,
            step_id,
            status,
        } => {
            let color = match status {
                DagStepStatus::Succeeded => Color32::GREEN,
                DagStepStatus::Failed => Color32::RED,
                DagStepStatus::Skipped => COLOR_MUTED,
            };
            ("DAG", color, format!("{pipeline}/{step_id} -> {status}"))
        }
        AgentEvent::DiffAnnotated { file_path, line } => {
            ("ANOT", COLOR_MAGENTA, format!("{file_path}:{line}"))
        }
        AgentEvent::DesignContextCaptured { selector, page_url } => {
            ("CDP", COLOR_CYAN, format!("{selector} @ {page_url}"))
        }
        AgentEvent::ExternalIssueImported {
            provider,
            issue_ref,
        } => ("ISSUE", COLOR_CYAN, format!("{provider} #{issue_ref}")),
        AgentEvent::RemoteInboxDecided {
            device_id,
            proposal_id,
            approved,
        } => (
            if *approved { "E2EE OK" } else { "E2EE NO" },
            if *approved {
                Color32::GREEN
            } else {
                Color32::RED
            },
            format!("disp={device_id} prop={proposal_id}"),
        ),
    }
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

fn format_network_policy(policy: &NetworkPolicy) -> (String, Color32) {
    match policy {
        NetworkPolicy::DenyAll => ("DENY_ALL".to_string(), Color32::GREEN),
        NetworkPolicy::Allowlist(hosts) => (format!("ALLOWLIST({})", hosts.len()), Color32::YELLOW),
    }
}

fn format_session_status(status: SessionStatus) -> (&'static str, Color32) {
    match status {
        SessionStatus::Active => ("ACTIVA", Color32::GREEN),
        SessionStatus::Busy => ("OCUPADA", Color32::YELLOW),
        SessionStatus::Closed => ("CERRADA", COLOR_MUTED),
        SessionStatus::Error => ("ERROR", Color32::RED),
    }
}

fn format_proposal_status(status: InboxProposalStatus) -> (&'static str, Color32) {
    match status {
        InboxProposalStatus::Pending => ("PENDING", Color32::YELLOW),
        InboxProposalStatus::Approved => ("APPROVED", Color32::GREEN),
        InboxProposalStatus::Rejected => ("REJECTED", Color32::RED),
    }
}

fn format_skill_status(status: SkillStatus) -> (&'static str, Color32) {
    match status {
        SkillStatus::Active => ("ACTIVE", Color32::GREEN),
        SkillStatus::Quarantined => ("QUARANTINED", Color32::YELLOW),
        SkillStatus::Rejected => ("REJECTED", Color32::RED),
        SkillStatus::Superseded => ("SUPERSEDED", COLOR_MUTED),
    }
}

fn short_id(id: &str) -> String {
    id.chars().take(8).collect()
}

fn yes_no(flag: bool) -> &'static str {
    if flag { "sí" } else { "no" }
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    let mut out: String = text.chars().take(max_chars).collect();
    if text.chars().count() > max_chars {
        out.push('…');
    }
    out
}
