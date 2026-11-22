//! Vista de chat: sesión enlazada, burbujas por rol, voz y composer multilínea.

use std::path::PathBuf;

use chrono::Utc;
use corvus_core::{CapabilityProfile, SessionId};
use egui::RichText;

use crate::ipc::DesktopCommand;
use crate::state::{ChatMessage, ChatRoleKind, DesktopState};
use crate::theme::{ThemePalette, accent_button, bubble_frame, card_frame};

use super::panels::short_id;

const QUICK_PROMPTS: [&str; 3] = [
    "Resume el estado del repositorio y propón los siguientes pasos.",
    "Revisa el diff actual y señala riesgos de seguridad.",
    "Escribe tests unitarios para el último módulo modificado.",
];

/// Acciones diferidas que requieren mutar `DesktopState` fuera del préstamo del chat.
#[derive(Default)]
struct ChatActions {
    bind_session: Option<Option<SessionId>>,
    clear_pending_voice: bool,
    status: Option<String>,
}

/// Contexto de solo lectura copiado del estado antes de tomar el chat de forma mutable.
struct ChatContext {
    pal: ThemePalette,
    busy: bool,
    recording: bool,
    voice: crate::voice::VoiceSettings,
    model: String,
    profile: CapabilityProfile,
    repo: PathBuf,
    sessions: Vec<(SessionId, String)>,
    auto_send: bool,
}

fn role_style(
    role: ChatRoleKind,
    pal: &ThemePalette,
) -> (&'static str, egui::Color32, egui::Color32) {
    match role {
        ChatRoleKind::User => ("Tú", pal.user_bubble, pal.accent),
        ChatRoleKind::Assistant => ("Corvus", pal.assistant_bubble, pal.border_subtle),
        ChatRoleKind::Tool => ("Herramienta", pal.bg_elevated, pal.magenta),
        ChatRoleKind::System => ("Sistema", pal.bg_elevated, pal.warning),
    }
}

/// Renderiza la pestaña de chat `chat_id` y emite comandos IPC y de voz.
pub fn render_chat_tab(
    ui: &mut egui::Ui,
    state: &mut DesktopState,
    chat_id: u64,
    commands: &mut Vec<DesktopCommand>,
) {
    let Some(idx) = state.chats.iter().position(|c| c.id == chat_id) else {
        ui.label("Chat no disponible.");
        return;
    };

    let model = state.new_session_model.trim();
    let ctx = ChatContext {
        pal: state.settings.appearance.theme.palette(),
        busy: state.busy,
        recording: state.voice_recording,
        voice: state.settings.voice.clone(),
        model: if model.is_empty() {
            state.settings.default_model.clone()
        } else {
            model.to_string()
        },
        profile: state.new_session_profile,
        repo: state
            .active_repo_path()
            .unwrap_or_else(|| state.workspace_root.clone()),
        sessions: state
            .sessions
            .iter()
            .map(|s| {
                (
                    s.session_id,
                    format!(
                        "{} · {}",
                        s.branch_name,
                        short_id(&s.session_id.to_string())
                    ),
                )
            })
            .collect(),
        auto_send: state.pending_voice_send_chat == Some(chat_id),
    };
    let density = state.settings.appearance.density;
    let mut actions = ChatActions::default();

    let chat = &mut state.chats[idx];
    render_header(ui, chat.session_id, &ctx, &mut actions, commands);
    ui.add_space(4.0);

    let list_height = (ui.available_height() - 150.0).max(120.0);
    egui::ScrollArea::vertical()
        .id_salt(("chat_messages", chat_id))
        .stick_to_bottom(true)
        .max_height(list_height)
        .auto_shrink([false, false])
        .show(ui, |ui| {
            if chat.messages.is_empty() {
                render_welcome(ui, &ctx.pal, density, &mut chat.composer);
            }
            for msg in &chat.messages {
                render_message(ui, msg, &ctx, commands);
                ui.add_space(4.0);
            }
        });

    ui.separator();
    render_composer(ui, chat_id, chat, &ctx, &mut actions, commands);

    if actions.clear_pending_voice {
        state.pending_voice_send_chat = None;
    }
    if let Some(text) = actions.status {
        state.status_line = text;
    }
    if let Some(binding) = actions.bind_session {
        if let Some(chat) = state.chats.get_mut(idx) {
            chat.session_id = binding;
        }
        if let Some(session_id) = binding {
            state.select_session(session_id);
            commands.push(DesktopCommand::RefreshSession(session_id));
        }
    }
}

fn render_header(
    ui: &mut egui::Ui,
    current: Option<SessionId>,
    ctx: &ChatContext,
    actions: &mut ChatActions,
    commands: &mut Vec<DesktopCommand>,
) {
    ui.horizontal(|ui| {
        ui.label(RichText::new("Sesión").color(ctx.pal.text_muted).small());
        let selected_text = current
            .and_then(|id| ctx.sessions.iter().find(|(sid, _)| *sid == id))
            .map_or("Sin sesión (se creará al enviar)", |(_, label)| {
                label.as_str()
            });
        egui::ComboBox::from_id_salt("chat_session_combo")
            .selected_text(selected_text)
            .width(280.0)
            .show_ui(ui, |ui| {
                if ui
                    .selectable_label(current.is_none(), "Sin sesión")
                    .clicked()
                {
                    actions.bind_session = Some(None);
                }
                for (id, label) in &ctx.sessions {
                    if ui
                        .selectable_label(current == Some(*id), label.as_str())
                        .clicked()
                    {
                        actions.bind_session = Some(Some(*id));
                    }
                }
            });
        if ui
            .add_enabled(!ctx.busy, egui::Button::new("＋ Crear sesión"))
            .on_hover_text("Crea una sesión en worktree aislado para este workspace")
            .clicked()
        {
            commands.push(DesktopCommand::CreateSession {
                repo_path: ctx.repo.clone(),
                model: ctx.model.clone(),
                profile: ctx.profile,
            });
        }
        if ctx.busy {
            ui.label(
                RichText::new("⏳ ejecutando…")
                    .color(ctx.pal.warning)
                    .small(),
            );
        }
    });
}

fn render_welcome(
    ui: &mut egui::Ui,
    pal: &ThemePalette,
    density: crate::theme::LayoutDensity,
    composer: &mut String,
) {
    card_frame(pal, density).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.heading("Bienvenido a Corvus ADE");
        ui.label(
            RichText::new(
                "Agente local Zero-Trust: cada sesión trabaja en un worktree aislado con checkpoints.",
            )
            .color(pal.text_secondary),
        );
        ui.add_space(6.0);
        for prompt in QUICK_PROMPTS {
            if ui.button(prompt).clicked() {
                *composer = prompt.to_string();
            }
        }
    });
}

fn render_message(
    ui: &mut egui::Ui,
    msg: &ChatMessage,
    ctx: &ChatContext,
    commands: &mut Vec<DesktopCommand>,
) {
    let (label, fill, border) = role_style(msg.role, &ctx.pal);
    bubble_frame(fill, border).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.horizontal(|ui| {
            ui.label(RichText::new(label).color(border).strong().small());
            ui.label(
                RichText::new(msg.timestamp.format("%H:%M:%S").to_string())
                    .color(ctx.pal.text_muted)
                    .small(),
            );
            if let Some(meta) = &msg.meta {
                ui.label(RichText::new(meta).color(ctx.pal.text_muted).small());
            }
            if msg.role == ChatRoleKind::Assistant && ui.small_button("🔊 Escuchar").clicked() {
                commands.push(DesktopCommand::VoiceSpeak {
                    text: msg.content.clone(),
                    settings: Box::new(ctx.voice.clone()),
                });
            }
        });
        let text = RichText::new(&msg.content).color(ctx.pal.text_primary);
        if msg.role == ChatRoleKind::Tool {
            ui.label(text.monospace());
        } else {
            ui.label(text);
        }
    });
}

fn render_composer(
    ui: &mut egui::Ui,
    chat_id: u64,
    chat: &mut crate::state::ChatDocument,
    ctx: &ChatContext,
    actions: &mut ChatActions,
    commands: &mut Vec<DesktopCommand>,
) {
    let composer_id = ui.make_persistent_id(("chat_composer", chat_id));
    let has_focus = ui.memory(|m| m.has_focus(composer_id));
    let ctrl_enter =
        has_focus && ui.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, egui::Key::Enter));

    ui.add(
        egui::TextEdit::multiline(&mut chat.composer)
            .id(composer_id)
            .hint_text("Escribe una instrucción… (Ctrl+Enter para enviar)")
            .desired_rows(3)
            .desired_width(f32::INFINITY),
    );

    let mut send_clicked = false;
    ui.horizontal(|ui| {
        send_clicked = ui
            .add_enabled(!ctx.busy, accent_button("Enviar", &ctx.pal))
            .clicked();

        if ctx.recording {
            if ui.button("⏹ Transcribir").clicked() {
                commands.push(DesktopCommand::VoiceStopAndTranscribe(Box::new(
                    ctx.voice.clone(),
                )));
            }
            ui.label(RichText::new("● grabando").color(ctx.pal.danger).small());
        } else if ui.button("🎙 Hablar").clicked() {
            commands.push(DesktopCommand::VoiceStartRecording(Box::new(
                ctx.voice.clone(),
            )));
        }
    });

    if !(send_clicked || ctrl_enter || ctx.auto_send) || ctx.busy {
        return;
    }
    let prompt = chat.composer.trim().to_string();
    if prompt.is_empty() {
        actions.clear_pending_voice = ctx.auto_send;
        if send_clicked || ctrl_enter {
            actions.status = Some("Error: el mensaje está vacío".to_string());
        }
        return;
    }

    chat.messages.push(ChatMessage {
        role: ChatRoleKind::User,
        content: prompt.clone(),
        meta: None,
        timestamp: Utc::now(),
    });
    chat.composer.clear();
    actions.clear_pending_voice = true;
    commands.push(DesktopCommand::SendChatPrompt {
        chat_id,
        session_id: chat.session_id,
        repo_path: ctx.repo.clone(),
        model: ctx.model.clone(),
        profile: ctx.profile,
        prompt,
        auto_speak: ctx.voice.auto_speak_responses,
        voice_settings: Box::new(ctx.voice.clone()),
    });
}
