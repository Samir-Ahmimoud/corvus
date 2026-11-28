//! Vistas nativas `egui` (`--native`) para Terminal interactiva PTY y Visor de Markdown / HTML / URLs.

use egui::{Color32, RichText};

use crate::ipc::DesktopCommand;
use crate::state::{DesktopState, PreviewMode};
use crate::theme::card_frame;

/// Renderiza una pestaña de terminal interactiva PTY (`bash` o `PowerShell`) en modo `--native`.
pub fn render_terminal_tab(
    ui: &mut egui::Ui,
    state: &mut DesktopState,
    term_id: u64,
    _commands: &mut Vec<DesktopCommand>,
) {
    let pal = state.settings.appearance.theme.palette();
    let density = state.settings.appearance.density;

    // Hacer polling incremental no bloqueante si hay sesión PTY viva.
    let pty_id_opt = state
        .terminal_tabs
        .iter()
        .find(|t| t.id == term_id)
        .and_then(|t| t.pty_id);

    if let Some(pty_id) = pty_id_opt
        && let Some(idx) = state.terminal_tabs.iter().position(|t| t.id == term_id)
    {
        let cursor = state.terminal_tabs[idx].cursor;
        if let Ok(poll) = state.terminal_manager.poll(pty_id, cursor) {
            let tab = &mut state.terminal_tabs[idx];
            if poll.truncated {
                tab.buffer.push_str("\n… [buffer truncado] …\n");
            }
            if !poll.data.is_empty() {
                tab.buffer.push_str(&poll.data);
                if tab.buffer.len() > 192 * 1024 {
                    let drop_bytes = tab.buffer.len() - 128 * 1024;
                    let cut = tab
                        .buffer
                        .char_indices()
                        .find(|&(i, _)| i >= drop_bytes)
                        .map_or(0, |(i, _)| i);
                    tab.buffer.drain(..cut);
                }
            }
            tab.cursor = poll.cursor;
            tab.running = poll.running;
            tab.exit_code = poll.exit_code;
            tab.shell_name = poll.shell_name;
            if poll.running {
                ui.ctx()
                    .request_repaint_after(std::time::Duration::from_millis(120));
            }
        }
    }

    let Some(idx) = state.terminal_tabs.iter().position(|t| t.id == term_id) else {
        ui.label("Sesión de terminal no encontrada.");
        return;
    };

    let mut do_send_line = false;
    let mut do_ctrl_c = false;
    let mut do_clear = false;
    let mut do_restart = false;

    card_frame(&pal, density).show(ui, |ui| {
        ui.horizontal_wrapped(|ui| {
            let tab = &state.terminal_tabs[idx];
            ui.label(
                RichText::new(format!("⌨ Terminal — {}", tab.shell_name))
                    .strong()
                    .color(pal.accent),
            );
            let status_txt = if tab.running { "Activa" } else { "Finalizada" };
            let status_col = if tab.running {
                pal.success
            } else {
                pal.warning
            };
            ui.label(RichText::new(status_txt).small().color(status_col));
            if let Some(code) = tab.exit_code {
                ui.label(
                    RichText::new(format!("exit {code}"))
                        .small()
                        .monospace()
                        .color(pal.text_muted),
                );
            }
            if ui.small_button("Ctrl+C").clicked() {
                do_ctrl_c = true;
            }
            if ui.small_button("Limpiar").clicked() {
                do_clear = true;
            }
            if ui.small_button("Reiniciar").clicked() {
                do_restart = true;
            }
        });
    });

    ui.add_space(6.0);

    let buffer_snapshot = state.terminal_tabs[idx].buffer.clone();
    egui::Frame::default()
        .fill(Color32::from_rgb(16, 12, 10))
        .stroke(egui::Stroke::new(1.0, pal.border))
        .corner_radius(egui::CornerRadius::same(8))
        .inner_margin(egui::Margin::same(10))
        .show(ui, |ui| {
            let avail_h = (ui.available_height() - 48.0).max(160.0);
            egui::ScrollArea::vertical()
                .id_salt(format!("native_term_scroll_{term_id}"))
                .max_height(avail_h)
                .stick_to_bottom(true)
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    ui.add(
                        egui::Label::new(
                            RichText::new(&buffer_snapshot)
                                .monospace()
                                .color(Color32::from_rgb(245, 237, 224)),
                        )
                        .selectable(true),
                    );
                });
        });

    ui.add_space(6.0);
    ui.horizontal(|ui| {
        let resp = ui.add(
            egui::TextEdit::singleline(&mut state.terminal_tabs[idx].input_line)
                .font(egui::TextStyle::Monospace)
                .hint_text("Escribe comando para bash / PowerShell y pulsa Enter…")
                .desired_width(ui.available_width() - 92.0),
        );
        if resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
            do_send_line = true;
            resp.request_focus();
        }
        if ui.button("Ejecutar ↵").clicked() {
            do_send_line = true;
        }
    });

    if do_ctrl_c && let Some(pid) = state.terminal_tabs[idx].pty_id {
        let _ = state.terminal_manager.write_input(pid, "\x03");
    }
    if do_clear {
        state.terminal_tabs[idx].buffer.clear();
    }
    if do_restart {
        if let Some(pid) = state.terminal_tabs[idx].pty_id.take() {
            let _ = state.terminal_manager.close(pid);
        }
        state.terminal_tabs[idx].buffer.clear();
        state.terminal_tabs[idx].cursor = 0;
        if let Ok(summary) = state
            .terminal_manager
            .spawn(state.workspace_root.clone(), 100, 28)
        {
            state.terminal_tabs[idx].pty_id = Some(summary.id);
            state.terminal_tabs[idx].running = summary.running;
            state.terminal_tabs[idx].exit_code = summary.exit_code;
            state.terminal_tabs[idx].shell_name = summary.shell_name;
        }
    }
    if do_send_line {
        let line = std::mem::take(&mut state.terminal_tabs[idx].input_line);
        if let Some(pid) = state.terminal_tabs[idx].pty_id {
            let _ = state
                .terminal_manager
                .write_input(pid, &format!("{line}\n"));
        }
    }
}

/// Renderiza una pestaña de vista previa nativa (`Markdown`, `HTML`, `URL`) en `--native`.
pub fn render_preview_tab(
    ui: &mut egui::Ui,
    state: &mut DesktopState,
    preview_id: u64,
    _commands: &mut Vec<DesktopCommand>,
) {
    let pal = state.settings.appearance.theme.palette();
    let density = state.settings.appearance.density;

    let Some(idx) = state.previews.iter().position(|p| p.id == preview_id) else {
        ui.label("Documento de vista previa no encontrado.");
        return;
    };

    let mode = state.previews[idx].mode;
    let title = state.previews[idx].title.clone();
    let source = state.previews[idx].source.clone();

    card_frame(&pal, density).show(ui, |ui| {
        ui.horizontal_wrapped(|ui| {
            let kind_badge = match mode {
                PreviewMode::Markdown => "Markdown",
                PreviewMode::Html => "HTML Sandbox",
                PreviewMode::Url => "URL",
            };
            ui.label(RichText::new(&title).strong().color(pal.text_primary));
            ui.label(RichText::new(kind_badge).small().color(pal.accent));
            ui.label(
                RichText::new(&source)
                    .small()
                    .monospace()
                    .color(pal.text_muted),
            );
        });
    });

    ui.add_space(6.0);

    match mode {
        PreviewMode::Markdown | PreviewMode::Html => {
            let content = state.previews[idx].content.clone();
            if mode == PreviewMode::Html {
                ui.label(
                    RichText::new("Vista HTML en Studio Web usa <iframe sandbox> aislado; aquí se muestra la inspección segura del documento.")
                        .small()
                        .color(pal.text_secondary),
                );
                ui.add_space(4.0);
            }
            egui::ScrollArea::vertical()
                .id_salt(format!("native_preview_scroll_{preview_id}"))
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    ui.add(
                        egui::Label::new(RichText::new(content).color(pal.text_primary))
                            .wrap()
                            .selectable(true),
                    );
                });
        }
        PreviewMode::Url => {
            ui.horizontal(|ui| {
                ui.label("URL (http/https):");
                ui.add(
                    egui::TextEdit::singleline(&mut state.previews[idx].source)
                        .desired_width(ui.available_width() - 160.0),
                );
                if ui.button("Abrir en navegador ↗").clicked() {
                    let url = state.previews[idx].source.trim().to_string();
                    if url.starts_with("http://") || url.starts_with("https://") {
                        crate::web::open_external_http_url(&url);
                    } else {
                        state.status_line =
                            "Esquema no permitido: solo URLs http:// o https://".to_string();
                    }
                }
            });
            ui.add_space(6.0);
            ui.label(
                RichText::new("Para navegar sitios web interactivos dentro de una pestaña embebida, ejecuta Corvus Desktop en modo Studio Web/GTK (por defecto).")
                    .small()
                    .color(pal.text_secondary),
            );
        }
    }
}
