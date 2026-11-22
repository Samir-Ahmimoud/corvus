//! Vista de editor: barra de estado, números de línea, resaltado y pie con métricas.

use egui::RichText;

use crate::ipc::DesktopCommand;
use crate::state::{DesktopState, TabKind};
use crate::theme::accent_button;
use crate::workspace::highlight_code;

/// Acción solicitada por el usuario sobre el documento durante el frame.
#[derive(Default)]
struct EditorActions {
    save: bool,
    save_as: bool,
    send_to_chat: bool,
}

/// Renderiza la pestaña de editor `editor_id`.
pub fn render_editor_tab(
    ui: &mut egui::Ui,
    state: &mut DesktopState,
    editor_id: u64,
    commands: &mut Vec<DesktopCommand>,
) {
    let pal = state.settings.appearance.theme.palette();
    let mut actions = EditorActions::default();
    let default_name;

    {
        // Préstamo mutable del documento acotado a este bloque.
        let Some(doc) = state.editors.iter_mut().find(|d| d.id == editor_id) else {
            ui.label("Documento no disponible.");
            return;
        };
        default_name = Some(doc.title.clone());
        let dirty = doc.is_dirty();

        ui.horizontal_wrapped(|ui| {
            let location = doc
                .path
                .as_ref()
                .map_or_else(|| "Sin guardar".to_string(), |p| p.display().to_string());
            ui.label(
                RichText::new(location)
                    .monospace()
                    .color(pal.text_secondary),
            );
            let (status, color) = if dirty {
                ("● modificado", pal.warning)
            } else {
                ("✓ guardado", pal.success)
            };
            ui.label(RichText::new(status).color(color).small());
            ui.label(
                RichText::new(doc.language.label())
                    .color(pal.accent)
                    .small()
                    .strong(),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                actions.send_to_chat = ui.button("Enviar al Chat").clicked();
                actions.save_as = ui.button("Guardar como…").clicked();
                actions.save = ui
                    .add_enabled(dirty || doc.path.is_none(), accent_button("Guardar", &pal))
                    .clicked();
            });
        });
        ui.separator();

        let lang = doc.language;
        let line_count = doc.content.split('\n').count().max(1);
        let numbers = (1..=line_count)
            .map(|n| n.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        let mut layouter = |ui: &egui::Ui, buf: &dyn egui::TextBuffer, wrap_width: f32| {
            let font_id = ui.style().text_styles[&egui::TextStyle::Monospace].clone();
            let mut job = highlight_code(buf.as_str(), lang, font_id, &pal);
            job.wrap.max_width = wrap_width;
            ui.fonts_mut(|f| f.layout_job(job))
        };

        egui::ScrollArea::vertical()
            .id_salt(("editor_scroll", editor_id))
            .max_height((ui.available_height() - 30.0).max(100.0))
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.horizontal_top(|ui| {
                    ui.label(RichText::new(numbers).monospace().color(pal.text_muted));
                    ui.add(
                        egui::TextEdit::multiline(&mut doc.content)
                            .code_editor()
                            .layouter(&mut layouter)
                            .desired_width(f32::INFINITY),
                    );
                });
            });

        ui.separator();
        ui.label(
            RichText::new(format!(
                "{line_count} líneas · {} caracteres",
                doc.content.chars().count()
            ))
            .color(pal.text_muted)
            .small(),
        );
    }

    let without_path = state
        .editors
        .iter()
        .any(|d| d.id == editor_id && d.path.is_none());
    if actions.save
        && !without_path
        && let Err(err) = state.save_editor_tab(editor_id, None)
    {
        state.status_line = format!("Error: {err}");
    }
    if actions.save_as || (actions.save && without_path) {
        commands.push(DesktopCommand::SaveFileDialog {
            editor_id,
            initial_dir: Some(state.workspace_root.clone()),
            default_name,
        });
    }
    if actions.send_to_chat {
        send_editor_to_chat(state, editor_id);
    }
}

/// Copia el contenido del editor al composer del primer chat y enfoca su pestaña.
fn send_editor_to_chat(state: &mut DesktopState, editor_id: u64) {
    let Some(doc) = state.editors.iter().find(|d| d.id == editor_id) else {
        return;
    };
    let block = format!("Revisa `{}`:\n\n```\n{}\n```", doc.title, doc.content);
    let Some(chat_id) = state.chats.first().map(|c| c.id) else {
        state.status_line = "Error: no hay ningún chat abierto".to_string();
        return;
    };
    if let Some(chat) = state.chats.iter_mut().find(|c| c.id == chat_id) {
        if !chat.composer.is_empty() && !chat.composer.ends_with('\n') {
            chat.composer.push('\n');
        }
        chat.composer.push_str(&block);
    }
    if let Some(tab_id) = state
        .tabs
        .iter()
        .find(|t| t.kind == TabKind::Chat(chat_id))
        .map(|t| t.id)
    {
        state.select_tab(tab_id);
    }
    state.status_line = "Contenido del editor enviado al composer del chat".to_string();
}
