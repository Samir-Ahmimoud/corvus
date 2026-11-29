//! Coordinador visual estilo ORCA para `corvus-desktop`: barra de menú superior,
//! barra de herramientas, barra lateral dual (Sesiones / Archivos), tira dinámica
//! de pestañas, inspector derecho, barra de estado y diálogos modales.

pub mod chat;
pub mod editor;
pub mod help;
pub mod panels;
pub mod settings;
pub mod terminal;

use std::path::PathBuf;

use corvus_core::{CapabilityProfile, SessionId, SessionStatus};
use egui::{Color32, RichText};

use crate::ipc::DesktopCommand;
use crate::state::{DesktopState, ModalDialog, NewWorkspaceForm, SidebarSection, TabKind};
use crate::theme::{
    LayoutDensity, MonoFontPreset, ThemePalette, ThemePreset, UiFontPreset, accent_button,
    card_frame, pill_badge, status_dot,
};
use crate::workspace::{NewWorkspaceSpec, create_workspace, save_settings_to};

#[cfg(test)]
pub use panels::parse_fanout_candidates;
use panels::{network_label, refresh_command, short_id, truncate_chars};

/// Renderiza todo el espacio de trabajo ORCA y devuelve los comandos IPC emitidos en este frame.
pub fn render_workspace(ui: &mut egui::Ui, state: &mut DesktopState) -> Vec<DesktopCommand> {
    let mut commands = Vec::new();
    handle_global_shortcuts(ui, state, &mut commands);

    egui::Panel::top("orca_top_bar").show(ui, |ui| {
        render_menu_bar(ui, state, &mut commands);
        ui.separator();
        render_toolbar_strip(ui, state, &mut commands);
    });

    egui::Panel::bottom("orca_bottom_bar").show(ui, |ui| {
        render_bottom_bar(ui, state);
    });

    if state.settings.show_sidebar {
        egui::Panel::left("orca_left_sidebar")
            .default_size(270.0)
            .min_size(215.0)
            .show(ui, |ui| {
                render_left_sidebar(ui, state, &mut commands);
            });
    }

    if state.settings.show_inspector {
        egui::Panel::right("orca_right_inspector")
            .default_size(275.0)
            .min_size(220.0)
            .show(ui, |ui| {
                render_right_inspector(ui, state, &mut commands);
            });
    }

    egui::CentralPanel::default().show(ui, |ui| {
        render_tab_strip(ui, state);
        ui.separator();
        render_active_tab_body(ui, state, &mut commands);
    });

    render_modals(ui, state, &mut commands);

    commands
}

fn handle_global_shortcuts(
    ui: &mut egui::Ui,
    state: &mut DesktopState,
    commands: &mut Vec<DesktopCommand>,
) {
    // Ctrl+S debe funcionar con el foco en el editor, pero el resto de atajos no pueden
    // dispararse mientras el usuario escribe: Ctrl+W cerraba la pestaña y perdía el buffer.
    let typing = ui.ctx().egui_wants_keyboard_input();
    let (ctrl_t, ctrl_n, ctrl_s, ctrl_w, ctrl_b) = ui.ctx().input(|i| {
        let cmd = i.modifiers.command || i.modifiers.ctrl;
        (
            cmd && i.key_pressed(egui::Key::T),
            cmd && i.key_pressed(egui::Key::N),
            cmd && i.key_pressed(egui::Key::S),
            cmd && i.key_pressed(egui::Key::W),
            cmd && i.key_pressed(egui::Key::B),
        )
    });

    if ctrl_t && !typing {
        let _ = state.new_chat_tab();
    }
    if ctrl_n && !typing {
        let _ = state.new_editor_tab();
    }
    if ctrl_b && !typing {
        state.settings.show_sidebar = !state.settings.show_sidebar;
    }
    if ctrl_w && !typing {
        let active_id = state.active_tab_id;
        if state.tabs.iter().any(|t| t.id == active_id && t.closable) {
            state.close_tab(active_id);
        }
    }
    if ctrl_s && let Some(TabKind::Editor(editor_id)) = state.active_tab_kind() {
        trigger_save_editor(state, editor_id, commands);
    }
}

fn trigger_save_editor(
    state: &mut DesktopState,
    editor_id: u64,
    commands: &mut Vec<DesktopCommand>,
) {
    let has_path = state
        .editors
        .iter()
        .find(|d| d.id == editor_id)
        .is_some_and(|d| d.path.is_some());
    if has_path {
        match state.save_editor_tab(editor_id, None) {
            Ok(path) => {
                state.status_line = format!("Archivo guardado en {}", path.display());
            }
            Err(err) => {
                state.status_line = format!("Error: {err:#}");
            }
        }
    } else {
        let default_name = state
            .editors
            .iter()
            .find(|d| d.id == editor_id)
            .map(|d| d.title.clone());
        commands.push(DesktopCommand::SaveFileDialog {
            editor_id,
            initial_dir: Some(state.workspace_root.clone()),
            default_name,
        });
    }
}

fn render_menu_bar(
    ui: &mut egui::Ui,
    state: &mut DesktopState,
    commands: &mut Vec<DesktopCommand>,
) {
    egui::MenuBar::new().ui(ui, |ui| {
        ui.menu_button("Archivo", |ui| {
            if ui.button("Abrir archivo…").clicked() {
                commands.push(DesktopCommand::PickFileDialog {
                    initial_dir: Some(state.workspace_root.clone()),
                });
                ui.close();
            }
            if ui.button("Abrir carpeta / proyecto…").clicked() {
                commands.push(DesktopCommand::PickFolderDialog {
                    initial_dir: Some(state.workspace_root.clone()),
                });
                ui.close();
            }
            if ui.button("Introducir ruta manualmente…").clicked() {
                state.modal = ModalDialog::OpenPath {
                    is_dir: false,
                    value: state.workspace_root.display().to_string(),
                };
                ui.close();
            }
            ui.separator();
            if ui.button("Nuevo archivo (Ctrl+N)").clicked() {
                let _ = state.new_editor_tab();
                ui.close();
            }
            let active_editor = match state.active_tab_kind() {
                Some(TabKind::Editor(id)) => Some(id),
                _ => state.editors.first().map(|e| e.id),
            };
            if ui
                .add_enabled(
                    active_editor.is_some(),
                    egui::Button::new("Guardar (Ctrl+S)"),
                )
                .clicked()
                && let Some(ed_id) = active_editor
            {
                trigger_save_editor(state, ed_id, commands);
                ui.close();
            }
            if ui
                .add_enabled(active_editor.is_some(), egui::Button::new("Guardar como…"))
                .clicked()
                && let Some(ed_id) = active_editor
            {
                let current_val = state
                    .editors
                    .iter()
                    .find(|d| d.id == ed_id)
                    .and_then(|d| d.path.as_ref())
                    .map_or_else(
                        || state.workspace_root.join("nuevo.rs").display().to_string(),
                        |p| p.display().to_string(),
                    );
                state.modal = ModalDialog::SaveAs {
                    editor_id: ed_id,
                    value: current_val,
                };
                ui.close();
            }
            ui.separator();
            if ui.button("Generar nuevo Workspace…").clicked() {
                state.modal = ModalDialog::NewWorkspace(NewWorkspaceForm {
                    parent_dir: state.workspace_root.display().to_string(),
                    name: "mi-proyecto-corvus".to_string(),
                    init_git: true,
                    write_policy: true,
                });
                ui.close();
            }
            ui.separator();
            ui.menu_button("Daemon corvusd", |ui| {
                if ui.button("Iniciar / Reconectar corvusd").clicked() {
                    commands.push(DesktopCommand::EnsureDaemon);
                    ui.close();
                }
                if ui.button("Refrescar estado global").clicked() {
                    commands.push(refresh_command(state));
                    ui.close();
                }
                if ui.button("Detener corvusd").clicked() {
                    commands.push(DesktopCommand::StopDaemon);
                    ui.close();
                }
            });
            ui.separator();
            if ui.button("Salir").clicked() {
                ui.send_viewport_cmd(egui::ViewportCommand::Close);
                ui.close();
            }
        });

        ui.menu_button("Pestañas", |ui| {
            if ui.button("+ Nuevo Chat (Ctrl+T)").clicked() {
                let _ = state.new_chat_tab();
                ui.close();
            }
            if ui.button("+ Nuevo Editor (Ctrl+N)").clicked() {
                let _ = state.new_editor_tab();
                ui.close();
            }
            if ui.button("+ Nueva Terminal (bash / PowerShell)").clicked() {
                let _ = state.new_terminal_tab();
                ui.close();
            }
            if ui.button("+ Abrir URL en Vista previa").clicked() {
                let _ = state.open_url_preview_tab("https://example.com".to_string());
                ui.close();
            }
            ui.separator();
            for (kind, title) in [
                (TabKind::Diff, "Diff & Revisión"),
                (TabKind::Inbox, "Inbox"),
                (TabKind::Skills, "Skills"),
                (TabKind::Orchestration, "Fan-Out & DAG"),
                (TabKind::Memory, "Context Graph"),
                (TabKind::Integrations, "CDP / Conectores / E2EE"),
                (TabKind::Settings, "Configuración"),
                (TabKind::Help, "Ayuda"),
            ] {
                if ui.button(title).clicked() {
                    let _ = state.open_or_focus_singleton_tab(kind, title);
                    ui.close();
                }
            }
            ui.separator();
            let can_close = state.active_tab().is_some_and(|t| t.closable);
            if ui
                .add_enabled(
                    can_close,
                    egui::Button::new("Cerrar pestaña activa (Ctrl+W)"),
                )
                .clicked()
            {
                state.close_tab(state.active_tab_id);
                ui.close();
            }
        });

        ui.menu_button("Estilos", |ui| {
            ui.menu_button("Tema cromático", |ui| {
                for preset in ThemePreset::ALL {
                    let selected = state.settings.appearance.theme == preset;
                    if ui.selectable_label(selected, preset.label()).clicked() {
                        state.settings.appearance.theme = preset;
                        state.style_dirty = true;
                        let _ = save_settings_to(&state.config_path, &state.settings);
                        ui.close();
                    }
                }
            });
            ui.menu_button("Fuente de interfaz (UI)", |ui| {
                for font in UiFontPreset::ALL {
                    let selected = state.settings.appearance.ui_font == font;
                    if ui.selectable_label(selected, font.label()).clicked() {
                        state.settings.appearance.ui_font = font;
                        state.fonts_dirty = true;
                        let _ = save_settings_to(&state.config_path, &state.settings);
                        ui.close();
                    }
                }
            });
            ui.menu_button("Fuente de código (Monospace)", |ui| {
                for font in MonoFontPreset::ALL {
                    let selected = state.settings.appearance.mono_font == font;
                    if ui.selectable_label(selected, font.label()).clicked() {
                        state.settings.appearance.mono_font = font;
                        state.fonts_dirty = true;
                        let _ = save_settings_to(&state.config_path, &state.settings);
                        ui.close();
                    }
                }
            });
            ui.separator();
            if ui.button("Aumentar tamaño de fuente (+)").clicked() {
                state.settings.appearance.ui_font_size =
                    (state.settings.appearance.ui_font_size + 1.0).clamp(11.0, 22.0);
                state.settings.appearance.code_font_size =
                    (state.settings.appearance.code_font_size + 1.0).clamp(10.0, 22.0);
                state.style_dirty = true;
                let _ = save_settings_to(&state.config_path, &state.settings);
                ui.close();
            }
            if ui.button("Reducir tamaño de fuente (-)").clicked() {
                state.settings.appearance.ui_font_size =
                    (state.settings.appearance.ui_font_size - 1.0).clamp(11.0, 22.0);
                state.settings.appearance.code_font_size =
                    (state.settings.appearance.code_font_size - 1.0).clamp(10.0, 22.0);
                state.style_dirty = true;
                let _ = save_settings_to(&state.config_path, &state.settings);
                ui.close();
            }
            if ui.button("Restablecer tipografía").clicked() {
                state.settings.appearance.ui_font_size = 14.5;
                state.settings.appearance.code_font_size = 13.5;
                state.style_dirty = true;
                let _ = save_settings_to(&state.config_path, &state.settings);
                ui.close();
            }
        });

        ui.menu_button("Diseño", |ui| {
            if ui
                .checkbox(
                    &mut state.settings.show_sidebar,
                    "Mostrar barra lateral izquierda (Ctrl+B)",
                )
                .changed()
            {
                let _ = save_settings_to(&state.config_path, &state.settings);
            }
            if ui
                .checkbox(
                    &mut state.settings.show_inspector,
                    "Mostrar panel inspector derecho",
                )
                .changed()
            {
                let _ = save_settings_to(&state.config_path, &state.settings);
            }
            ui.separator();
            ui.menu_button("Densidad visual", |ui| {
                for density in LayoutDensity::ALL {
                    let selected = state.settings.appearance.density == density;
                    if ui.selectable_label(selected, density.label()).clicked() {
                        state.settings.appearance.density = density;
                        state.style_dirty = true;
                        let _ = save_settings_to(&state.config_path, &state.settings);
                        ui.close();
                    }
                }
            });
            ui.separator();
            if ui.button("Modo Enfoque (Solo Chat / Editor)").clicked() {
                state.settings.show_sidebar = false;
                state.settings.show_inspector = false;
                ui.close();
            }
            if ui.button("Modo Estudio Completo (ADE)").clicked() {
                state.settings.show_sidebar = true;
                state.settings.show_inspector = true;
                ui.close();
            }
        });

        ui.menu_button("Voz", |ui| {
            if state.voice_recording {
                if ui.button("⏹ Detener y transcribir (Whisper)").clicked() {
                    commands.push(DesktopCommand::VoiceStopAndTranscribe(Box::new(
                        state.settings.voice.clone(),
                    )));
                    ui.close();
                }
            } else if ui.button("🎙 Grabar micrófono (Whisper STT)").clicked() {
                commands.push(DesktopCommand::VoiceStartRecording(Box::new(
                    state.settings.voice.clone(),
                )));
                ui.close();
            }

            let has_reply = state.last_assistant_reply.is_some();
            if ui
                .add_enabled(
                    has_reply,
                    egui::Button::new("🔊 Leer última respuesta (Piper TTS)"),
                )
                .clicked()
                && let Some(reply) = state.last_assistant_reply.clone()
            {
                commands.push(DesktopCommand::VoiceSpeak {
                    text: reply,
                    settings: Box::new(state.settings.voice.clone()),
                });
                ui.close();
            }
            if ui
                .add_enabled(
                    state.voice_speaking,
                    egui::Button::new("🔇 Detener reproducción de voz"),
                )
                .clicked()
            {
                commands.push(DesktopCommand::VoiceStopPlayback);
                ui.close();
            }
            ui.separator();
            ui.checkbox(
                &mut state.settings.voice.auto_speak_responses,
                "Auto-leer respuestas con Piper",
            );
            ui.checkbox(
                &mut state.settings.voice.auto_send_after_stt,
                "Auto-enviar prompt al transcribir con Whisper",
            );
            ui.separator();
            if ui.button("Diagnosticar entorno de voz").clicked() {
                commands.push(DesktopCommand::VoiceProbe(Box::new(
                    state.settings.voice.clone(),
                )));
                let _ = state.open_or_focus_singleton_tab(TabKind::Settings, "Configuración");
                ui.close();
            }
        });

        if ui.button("Configuración").clicked() {
            let _ = state.open_or_focus_singleton_tab(TabKind::Settings, "Configuración");
        }
        if ui.button("Ayuda").clicked() {
            let _ = state.open_or_focus_singleton_tab(TabKind::Help, "Ayuda");
        }
    });
}

fn render_toolbar_strip(
    ui: &mut egui::Ui,
    state: &mut DesktopState,
    commands: &mut Vec<DesktopCommand>,
) {
    let pal = state.settings.appearance.theme.palette();

    ui.horizontal_wrapped(|ui| {
        ui.label(RichText::new("CORVUS").color(pal.accent).strong());
        ui.separator();

        match &state.health {
            Some(health) => {
                status_dot(ui, pal.success, "corvusd conectado y operativo");
                pill_badge(
                    ui,
                    &format!("corvusd v{} · PID {}", health.version, health.pid),
                    pal.bg_elevated,
                    pal.success,
                );
            }
            None => {
                status_dot(ui, pal.danger, "corvusd desconectado");
                if ui
                    .button(
                        RichText::new("corvusd desconectado · Iniciar")
                            .color(pal.danger)
                            .small()
                            .strong(),
                    )
                    .clicked()
                {
                    commands.push(DesktopCommand::EnsureDaemon);
                }
            }
        }

        pill_badge(
            ui,
            &format!("Modelo: {}", state.active_model_label()),
            pal.accent_soft,
            pal.accent,
        );

        if let Some(session) = state.current_session() {
            let (net_text, net_col) = network_label(&session.network_policy, &pal);
            pill_badge(ui, &format!("Red: {net_text}"), pal.bg_elevated, net_col);
        }

        let pending_inbox = state.pending_inbox_count();
        let inbox_fg = if pending_inbox > 0 {
            pal.warning
        } else {
            pal.text_secondary
        };
        if ui
            .button(
                RichText::new(format!("Inbox ({pending_inbox})"))
                    .color(inbox_fg)
                    .small()
                    .strong(),
            )
            .clicked()
        {
            let _ = state.open_or_focus_singleton_tab(TabKind::Inbox, "Inbox");
        }

        if state.voice_recording {
            if ui
                .button(
                    RichText::new("⏹ Transcribir Whisper")
                        .color(pal.danger)
                        .small()
                        .strong(),
                )
                .clicked()
            {
                commands.push(DesktopCommand::VoiceStopAndTranscribe(Box::new(
                    state.settings.voice.clone(),
                )));
            }
        } else if ui
            .button(RichText::new("🎙 Voz").color(pal.text_primary).small())
            .on_hover_text("Grabar comando de voz con Whisper")
            .clicked()
        {
            commands.push(DesktopCommand::VoiceStartRecording(Box::new(
                state.settings.voice.clone(),
            )));
        }

        if state.voice_speaking
            && ui
                .button(RichText::new("🔇").color(pal.warning).small())
                .on_hover_text("Detener audio de Piper")
                .clicked()
        {
            commands.push(DesktopCommand::VoiceStopPlayback);
        }

        if state.busy {
            pill_badge(ui, "Procesando…", pal.bg_elevated, pal.warning);
        }

        if ui
            .add_enabled(!state.busy, egui::Button::new("↻ Refrescar"))
            .clicked()
        {
            commands.push(refresh_command(state));
        }
    });
}

fn render_bottom_bar(ui: &mut egui::Ui, state: &DesktopState) {
    let pal = state.settings.appearance.theme.palette();
    ui.horizontal_wrapped(|ui| {
        let status_color = if state.status_line.starts_with("Error:") {
            pal.danger
        } else if state.busy {
            pal.warning
        } else {
            pal.text_secondary
        };
        ui.label(
            RichText::new(&state.status_line)
                .color(status_color)
                .small(),
        );
        ui.separator();
        ui.label(
            RichText::new(format!(
                "Workspace: {}",
                truncate_chars(&state.workspace_root.display().to_string(), 42)
            ))
            .color(pal.text_muted)
            .small(),
        );
        ui.separator();
        ui.label(
            RichText::new(format!(
                "Tema: {} · Fuente: {}",
                state.settings.appearance.theme.label(),
                state.settings.appearance.ui_font.label()
            ))
            .color(pal.text_muted)
            .small(),
        );
        ui.separator();
        ui.label(
            RichText::new(format!("Socket: {}", state.socket_path.display()))
                .color(pal.text_muted)
                .small(),
        );
    });
}

fn render_left_sidebar(
    ui: &mut egui::Ui,
    state: &mut DesktopState,
    commands: &mut Vec<DesktopCommand>,
) {
    let pal = state.settings.appearance.theme.palette();
    let density = state.settings.appearance.density;

    ui.horizontal(|ui| {
        ui.selectable_value(
            &mut state.sidebar_section,
            SidebarSection::Sessions,
            RichText::new("Sesiones").strong(),
        );
        ui.selectable_value(
            &mut state.sidebar_section,
            SidebarSection::Files,
            RichText::new("Archivos").strong(),
        );
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if ui
                .button("+ Chat")
                .on_hover_text("Abrir nueva pestaña de Chat")
                .clicked()
            {
                let _ = state.new_chat_tab();
            }
        });
    });
    ui.separator();

    match state.sidebar_section {
        SidebarSection::Sessions => render_sidebar_sessions(ui, state, commands, &pal, density),
        SidebarSection::Files => render_sidebar_files(ui, state, commands, &pal),
    }
}

fn render_sidebar_sessions(
    ui: &mut egui::Ui,
    state: &mut DesktopState,
    commands: &mut Vec<DesktopCommand>,
    pal: &ThemePalette,
    density: LayoutDensity,
) {
    ui.collapsing("Nueva sesión en worktree", |ui| {
        ui.label(
            RichText::new("Repositorio Git")
                .small()
                .color(pal.text_secondary),
        );
        ui.add(
            egui::TextEdit::singleline(&mut state.new_session_repo)
                .hint_text("/ruta/al/repositorio")
                .desired_width(f32::INFINITY),
        );
        ui.label(
            RichText::new("Modelo LLM")
                .small()
                .color(pal.text_secondary),
        );
        ui.add(
            egui::TextEdit::singleline(&mut state.new_session_model)
                .hint_text("gemma4:e4b-it-qat")
                .desired_width(f32::INFINITY),
        );
        ui.horizontal(|ui| {
            ui.label(RichText::new("Perfil").small().color(pal.text_secondary));
            egui::ComboBox::from_id_salt("sidebar_profile_combo")
                .selected_text(state.new_session_profile.to_string())
                .show_ui(ui, |ui| {
                    for (prof, label) in [
                        (CapabilityProfile::LocalCompact, "local-compact"),
                        (CapabilityProfile::LocalMedium, "local-medium"),
                        (CapabilityProfile::Frontier, "frontier"),
                    ] {
                        ui.selectable_value(&mut state.new_session_profile, prof, label);
                    }
                });
        });
        if ui
            .add_enabled(!state.busy, accent_button("Crear sesión aislada", pal))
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

    ui.add_space(4.0);

    if state.sessions.is_empty() {
        ui.label(
            RichText::new(
                "No hay sesiones activas.\nEscribe directamente en el Chat o crea una sesión aquí.",
            )
            .color(pal.text_muted)
            .small(),
        );
        return;
    }

    let mut clicked_session: Option<SessionId> = None;
    egui::ScrollArea::vertical()
        .id_salt("orca_sessions_scroll")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            for session in &state.sessions {
                let is_selected = state.selected_session == Some(session.session_id);
                let (st_label, st_col) = session_status_badge(session.status, pal);
                let short = short_id(&session.session_id.to_string());

                card_frame(pal, density).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        status_dot(ui, st_col, st_label);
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
                        RichText::new(format!("{short} · {} · {}", session.model, session.profile))
                            .color(pal.text_muted)
                            .small(),
                    );
                    ui.label(
                        RichText::new(truncate_chars(&session.repo_path.display().to_string(), 34))
                            .color(pal.text_secondary)
                            .small(),
                    );
                });
                ui.add_space(4.0);
            }
        });

    if let Some(session_id) = clicked_session {
        state.select_session(session_id);
        if let Some(chat) = state.active_chat_mut()
            && chat.session_id.is_none()
        {
            chat.session_id = Some(session_id);
        }
        commands.push(DesktopCommand::RefreshSession(session_id));
    }
}

fn render_sidebar_files(
    ui: &mut egui::Ui,
    state: &mut DesktopState,
    commands: &mut Vec<DesktopCommand>,
    pal: &ThemePalette,
) {
    ui.horizontal_wrapped(|ui| {
        if ui.button("Carpeta…").clicked() {
            commands.push(DesktopCommand::PickFolderDialog {
                initial_dir: Some(state.workspace_root.clone()),
            });
        }
        if ui.button("+ Archivo").clicked() {
            let _ = state.new_editor_tab();
        }
        if ui.button("+ Workspace").clicked() {
            state.modal = ModalDialog::NewWorkspace(NewWorkspaceForm {
                parent_dir: state.workspace_root.display().to_string(),
                name: "nuevo-workspace".to_string(),
                init_git: true,
                write_policy: true,
            });
        }
        if ui
            .button("↻")
            .on_hover_text("Reescanear árbol de archivos")
            .clicked()
        {
            state.refresh_file_tree();
        }
    });

    ui.label(
        RichText::new(truncate_chars(
            &state.workspace_root.display().to_string(),
            36,
        ))
        .monospace()
        .small()
        .color(pal.accent),
    );
    ui.separator();

    let entries = state.file_tree.clone();
    if entries.is_empty() {
        ui.label(
            RichText::new("Carpeta vacía o sin archivos visibles.")
                .color(pal.text_muted)
                .small(),
        );
        return;
    }

    let mut toggle_dir: Option<PathBuf> = None;
    let mut open_file: Option<PathBuf> = None;

    egui::ScrollArea::vertical()
        .id_salt("orca_files_scroll")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            for entry in &entries {
                ui.horizontal(|ui| {
                    ui.add_space((entry.depth as f32) * 12.0);
                    if entry.is_dir {
                        let expanded = state.expanded_dirs.contains(&entry.path);
                        let icon = if expanded { "▾ 📁" } else { "▸ 📁" };
                        if ui
                            .selectable_label(
                                expanded,
                                RichText::new(format!("{icon} {}", entry.name))
                                    .color(pal.text_primary)
                                    .strong(),
                            )
                            .clicked()
                        {
                            toggle_dir = Some(entry.path.clone());
                        }
                    } else if ui
                        .selectable_label(
                            false,
                            RichText::new(format!("  📄 {}", entry.name)).color(pal.text_secondary),
                        )
                        .clicked()
                    {
                        open_file = Some(entry.path.clone());
                    }
                });
            }
        });

    if let Some(dir) = toggle_dir {
        state.toggle_dir_expanded(dir);
    }
    if let Some(file_path) = open_file
        && let Err(err) = state.open_file_in_editor(file_path)
    {
        state.status_line = format!("Error: {err:#}");
    }
}

fn render_right_inspector(
    ui: &mut egui::Ui,
    state: &mut DesktopState,
    commands: &mut Vec<DesktopCommand>,
) {
    let pal = state.settings.appearance.theme.palette();
    let density = state.settings.appearance.density;

    ui.heading("Inspector");
    ui.separator();

    card_frame(&pal, density).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.label(RichText::new("Sesión activa").strong().color(pal.accent));
        if let Some(session) = state.current_session() {
            let (net_text, net_col) = network_label(&session.network_policy, &pal);
            ui.label(format!("Rama: {}", session.branch_name));
            ui.label(
                RichText::new(format!("ID: {}", short_id(&session.session_id.to_string())))
                    .monospace()
                    .small()
                    .color(pal.text_muted),
            );
            ui.label(
                RichText::new(format!("Red: {net_text}"))
                    .color(net_col)
                    .small(),
            );
            ui.label(
                RichText::new(truncate_chars(
                    &session.worktree_path.display().to_string(),
                    34,
                ))
                .monospace()
                .small()
                .color(pal.text_secondary),
            );
        } else {
            ui.label(RichText::new("Ninguna sesión seleccionada.").color(pal.text_muted));
        }
    });

    ui.add_space(8.0);

    card_frame(&pal, density).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.label(
            RichText::new(format!("Checkpoints sombra ({})", state.checkpoints.len()))
                .strong()
                .color(pal.accent),
        );
        if state.checkpoints.is_empty() {
            ui.label(
                RichText::new("Sin checkpoints en la sesión actual.")
                    .color(pal.text_muted)
                    .small(),
            );
        } else if let Some(session_id) = state.selected_session {
            egui::ScrollArea::vertical()
                .id_salt("inspector_cp_scroll")
                .max_height(200.0)
                .show(ui, |ui| {
                    for cp in &state.checkpoints {
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new(format!("#{} {}", cp.seq, cp.label))
                                    .small()
                                    .strong(),
                            );
                            if ui
                                .add_enabled(!state.busy, egui::Button::new("Rollback").small())
                                .clicked()
                            {
                                commands.push(DesktopCommand::Rollback {
                                    session_id,
                                    checkpoint_id: cp.id.clone(),
                                });
                            }
                        });
                    }
                });
        }
    });

    ui.add_space(8.0);

    card_frame(&pal, density).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.label(
            RichText::new("Voz & Remoto E2EE")
                .strong()
                .color(pal.accent),
        );
        ui.label(
            RichText::new(format!(
                "STT: {} ({})",
                state.settings.voice.whisper_backend.label(),
                state.settings.voice.whisper_language
            ))
            .small()
            .color(pal.text_secondary),
        );
        ui.label(
            RichText::new(format!(
                "Auto-TTS Piper: {}",
                if state.settings.voice.auto_speak_responses {
                    "activo"
                } else {
                    "inactivo"
                }
            ))
            .small()
            .color(pal.text_secondary),
        );
        ui.label(
            RichText::new(format!("Alertas E2EE: {}", state.remote_alerts_count()))
                .small()
                .color(pal.text_secondary),
        );
    });
}

fn render_tab_strip(ui: &mut egui::Ui, state: &mut DesktopState) {
    let pal = state.settings.appearance.theme.palette();
    let pending_inbox = state.pending_inbox_count();
    let quarantined_skills = state.quarantined_skills_count();
    let alerts_count = state.remote_alerts_count();

    let tabs_snapshot = state.tabs.clone();
    let active_id = state.active_tab_id;
    let mut select_id: Option<u64> = None;
    let mut close_id: Option<u64> = None;

    ui.horizontal_wrapped(|ui| {
        for tab in &tabs_snapshot {
            let is_active = tab.id == active_id;
            let dirty = match tab.kind {
                TabKind::Editor(ed_id) => state
                    .editors
                    .iter()
                    .find(|d| d.id == ed_id)
                    .is_some_and(|d| d.is_dirty()),
                _ => false,
            };
            let label = match tab.kind {
                TabKind::Editor(_) if dirty => format!("● {}", tab.title),
                TabKind::Inbox if pending_inbox > 0 => format!("Inbox ({pending_inbox})"),
                TabKind::Skills if quarantined_skills > 0 => {
                    format!("Skills ({quarantined_skills}?)")
                }
                TabKind::Integrations if alerts_count > 0 => {
                    format!("CDP / Conectores / E2EE ({alerts_count})")
                }
                _ => tab.title.clone(),
            };

            let fill = if is_active {
                pal.accent_soft
            } else {
                pal.bg_card
            };
            let stroke_col = if is_active {
                pal.accent
            } else {
                pal.border_subtle
            };

            egui::Frame::default()
                .fill(fill)
                .stroke(egui::Stroke::new(1.0, stroke_col))
                .corner_radius(egui::CornerRadius::same(7))
                .inner_margin(egui::Margin::symmetric(8, 3))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        let text_col = if is_active {
                            pal.text_primary
                        } else {
                            pal.text_secondary
                        };
                        if ui
                            .selectable_label(
                                is_active,
                                RichText::new(label).color(text_col).strong(),
                            )
                            .clicked()
                        {
                            select_id = Some(tab.id);
                        }
                        if tab.closable
                            && ui
                                .small_button(RichText::new("×").color(pal.text_muted))
                                .on_hover_text("Cerrar pestaña")
                                .clicked()
                        {
                            close_id = Some(tab.id);
                        }
                    });
                });
        }

        ui.menu_button(RichText::new("+").strong().color(pal.accent), |ui| {
            if ui.button("💬 Nuevo Chat").clicked() {
                let _ = state.new_chat_tab();
                ui.close();
            }
            if ui.button("📝 Nuevo Editor").clicked() {
                let _ = state.new_editor_tab();
                ui.close();
            }
            if ui.button("⌨ Nueva Terminal").clicked() {
                let _ = state.new_terminal_tab();
                ui.close();
            }
            if ui.button("🌐 Abrir URL").clicked() {
                let _ = state.open_url_preview_tab("https://example.com".to_string());
                ui.close();
            }
            ui.separator();
            for (kind, title) in [
                (TabKind::Diff, "Diff & Revisión"),
                (TabKind::Inbox, "Inbox"),
                (TabKind::Skills, "Skills"),
                (TabKind::Orchestration, "Fan-Out & DAG"),
                (TabKind::Memory, "Context Graph"),
                (TabKind::Integrations, "CDP / Conectores / E2EE"),
                (TabKind::Settings, "Configuración"),
                (TabKind::Help, "Ayuda"),
            ] {
                if ui.button(title).clicked() {
                    let _ = state.open_or_focus_singleton_tab(kind, title);
                    ui.close();
                }
            }
        });
    });

    if let Some(id) = select_id {
        state.select_tab(id);
    }
    if let Some(id) = close_id {
        state.close_tab(id);
    }
}

fn render_active_tab_body(
    ui: &mut egui::Ui,
    state: &mut DesktopState,
    commands: &mut Vec<DesktopCommand>,
) {
    match state.active_tab_kind() {
        Some(TabKind::Chat(chat_id)) => chat::render_chat_tab(ui, state, chat_id, commands),
        Some(TabKind::Editor(editor_id)) => {
            editor::render_editor_tab(ui, state, editor_id, commands);
        }
        Some(TabKind::Terminal(term_id)) => {
            terminal::render_terminal_tab(ui, state, term_id, commands);
        }
        Some(TabKind::Preview(preview_id)) => {
            terminal::render_preview_tab(ui, state, preview_id, commands);
        }
        Some(TabKind::Diff) => panels::render_diff_tab(ui, state, commands),
        Some(TabKind::Inbox) => panels::render_inbox_tab(ui, state, commands),
        Some(TabKind::Skills) => panels::render_skills_tab(ui, state, commands),
        Some(TabKind::Orchestration) => panels::render_orchestration_tab(ui, state, commands),
        Some(TabKind::Memory) => panels::render_memory_tab(ui, state, commands),
        Some(TabKind::Integrations) => panels::render_integrations_tab(ui, state, commands),
        Some(TabKind::Settings) => settings::render_settings_tab(ui, state, commands),
        Some(TabKind::Help) => help::render_help_tab(ui, state),
        None => {
            ui.label("Abre o selecciona una pestaña con el botón '+'.");
        }
    }
}

fn render_modals(ui: &mut egui::Ui, state: &mut DesktopState, commands: &mut Vec<DesktopCommand>) {
    let pal = state.settings.appearance.theme.palette();
    let current_modal = state.modal.clone();

    match current_modal {
        ModalDialog::None => {}
        ModalDialog::NewWorkspace(mut form) => {
            let mut close = false;
            let mut create = false;
            egui::Window::new("Generar nuevo Workspace Corvus")
                .collapsible(false)
                .resizable(false)
                .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                .show(ui.ctx(), |ui| {
                    ui.label("Directorio padre:");
                    ui.add(
                        egui::TextEdit::singleline(&mut form.parent_dir)
                            .hint_text("/ruta/directorio/padre")
                            .desired_width(340.0),
                    );
                    ui.label("Nombre del workspace:");
                    ui.add(
                        egui::TextEdit::singleline(&mut form.name)
                            .hint_text("mi-proyecto-corvus")
                            .desired_width(340.0),
                    );
                    ui.checkbox(
                        &mut form.init_git,
                        "Inicializar repositorio Git (git init + commit inicial)",
                    );
                    ui.checkbox(
                        &mut form.write_policy,
                        "Generar política Zero-Trust (.corvus-policy.toml)",
                    );
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        if ui.add(accent_button("Crear Workspace", &pal)).clicked() {
                            create = true;
                        }
                        if ui.button("Cancelar").clicked() {
                            close = true;
                        }
                    });
                });

            if create {
                let spec = NewWorkspaceSpec {
                    parent_dir: PathBuf::from(form.parent_dir.trim()),
                    name: form.name.trim().to_string(),
                    init_git: form.init_git,
                    write_policy: form.write_policy,
                };
                match create_workspace(&spec) {
                    Ok(created_path) => {
                        state.set_workspace_root(created_path.clone());
                        state.sidebar_section = SidebarSection::Files;
                        let readme = created_path.join("README.md");
                        if readme.is_file() {
                            let _ = state.open_file_in_editor(readme);
                        }
                        if spec.init_git {
                            let model = state.active_model_label().to_string();
                            commands.push(DesktopCommand::CreateSession {
                                repo_path: created_path.clone(),
                                model,
                                profile: state.new_session_profile,
                            });
                        }
                        state.status_line =
                            format!("Workspace generado en {}", created_path.display());
                        state.modal = ModalDialog::None;
                    }
                    Err(err) => {
                        state.status_line = format!("Error: {err:#}");
                        state.modal = ModalDialog::NewWorkspace(form);
                    }
                }
            } else if close {
                state.modal = ModalDialog::None;
            } else {
                state.modal = ModalDialog::NewWorkspace(form);
            }
        }
        ModalDialog::OpenPath { is_dir, mut value } => {
            let mut close = false;
            let mut confirm = false;
            let title = if is_dir {
                "Abrir carpeta o workspace"
            } else {
                "Abrir archivo en el Editor"
            };
            egui::Window::new(title)
                .collapsible(false)
                .resizable(false)
                .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                .show(ui.ctx(), |ui| {
                    ui.label("Ruta en disco:");
                    ui.add(
                        egui::TextEdit::singleline(&mut value)
                            .hint_text("/ruta/completa")
                            .desired_width(360.0),
                    );
                    ui.horizontal(|ui| {
                        if ui.add(accent_button("Abrir", &pal)).clicked() {
                            confirm = true;
                        }
                        if ui.button("Cancelar").clicked() {
                            close = true;
                        }
                    });
                });

            if confirm {
                let path = PathBuf::from(value.trim());
                if is_dir || path.is_dir() {
                    state.set_workspace_root(path);
                    state.sidebar_section = SidebarSection::Files;
                    state.modal = ModalDialog::None;
                } else {
                    match state.open_file_in_editor(path) {
                        Ok(_) => {
                            state.modal = ModalDialog::None;
                        }
                        Err(err) => {
                            state.status_line = format!("Error: {err:#}");
                            state.modal = ModalDialog::OpenPath { is_dir, value };
                        }
                    }
                }
            } else if close {
                state.modal = ModalDialog::None;
            } else {
                state.modal = ModalDialog::OpenPath { is_dir, value };
            }
        }
        ModalDialog::SaveAs {
            editor_id,
            mut value,
        } => {
            let mut close = false;
            let mut confirm = false;
            egui::Window::new("Guardar archivo como…")
                .collapsible(false)
                .resizable(false)
                .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                .show(ui.ctx(), |ui| {
                    ui.label("Ruta destino:");
                    ui.add(
                        egui::TextEdit::singleline(&mut value)
                            .hint_text("/ruta/archivo.rs")
                            .desired_width(360.0),
                    );
                    ui.horizontal(|ui| {
                        if ui.add(accent_button("Guardar", &pal)).clicked() {
                            confirm = true;
                        }
                        if ui.button("Cancelar").clicked() {
                            close = true;
                        }
                    });
                });

            if confirm {
                let path = PathBuf::from(value.trim());
                match state.save_editor_tab(editor_id, Some(path)) {
                    Ok(saved) => {
                        state.status_line = format!("Guardado en {}", saved.display());
                        state.modal = ModalDialog::None;
                    }
                    Err(err) => {
                        state.status_line = format!("Error: {err:#}");
                        state.modal = ModalDialog::SaveAs { editor_id, value };
                    }
                }
            } else if close {
                state.modal = ModalDialog::None;
            } else {
                state.modal = ModalDialog::SaveAs { editor_id, value };
            }
        }
    }
}

fn session_status_badge(status: SessionStatus, pal: &ThemePalette) -> (&'static str, Color32) {
    match status {
        SessionStatus::Active => ("Activa", pal.success),
        SessionStatus::Busy => ("Ocupada", pal.warning),
        SessionStatus::Closed => ("Cerrada", pal.text_muted),
        SessionStatus::Error => ("Error", pal.danger),
    }
}
