//! Pestaña de configuración: apariencia, voz Whisper/Piper y daemon `corvusd`.

use egui::RichText;

use crate::ipc::DesktopCommand;
use crate::state::DesktopState;
use crate::theme::{
    LayoutDensity, MonoFontPreset, ThemePalette, ThemePreset, UiFontPreset, card_frame,
};
use crate::voice::WhisperBackend;
use crate::workspace::save_settings_to;

/// Fila etiqueta + campo de texto de una sola línea dentro de un `Grid`.
fn text_row(ui: &mut egui::Ui, label: &str, value: &mut String, hint: &str) -> egui::Response {
    ui.label(label);
    let response = ui.add(
        egui::TextEdit::singleline(value)
            .hint_text(hint)
            .desired_width(f32::INFINITY),
    );
    ui.end_row();
    response
}

/// Renderiza la pestaña de configuración completa.
pub fn render_settings_tab(
    ui: &mut egui::Ui,
    state: &mut DesktopState,
    commands: &mut Vec<DesktopCommand>,
) {
    let pal = state.settings.appearance.theme.palette();
    egui::ScrollArea::vertical()
        .id_salt("settings_scroll")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            ui.heading("Configuración");
            let density = state.settings.appearance.density;
            card_frame(&pal, density).show(ui, |ui| {
                ui.set_width(ui.available_width());
                render_appearance(ui, state, &pal);
            });
            ui.add_space(8.0);
            card_frame(&pal, density).show(ui, |ui| {
                ui.set_width(ui.available_width());
                render_voice(ui, state, commands, &pal);
            });
            ui.add_space(8.0);
            card_frame(&pal, density).show(ui, |ui| {
                ui.set_width(ui.available_width());
                render_daemon(ui, state, commands);
            });
        });
}

fn render_appearance(ui: &mut egui::Ui, state: &mut DesktopState, pal: &ThemePalette) {
    ui.label(RichText::new("Apariencia").strong().color(pal.accent));
    let before = state.settings.appearance.clone();
    let mut paths_committed = false;
    let a = &mut state.settings.appearance;

    ui.label("Tema");
    ui.horizontal_wrapped(|ui| {
        for preset in ThemePreset::ALL {
            let swatch = preset.palette();
            ui.horizontal(|ui| {
                for color in [swatch.bg_canvas, swatch.accent, swatch.success] {
                    let (rect, _) =
                        ui.allocate_exact_size(egui::vec2(12.0, 12.0), egui::Sense::hover());
                    ui.painter().rect_filled(rect, 3.0, color);
                }
                ui.selectable_value(&mut a.theme, preset, preset.label());
            });
        }
    });

    egui::Grid::new("appearance_grid")
        .num_columns(2)
        .spacing([12.0, 6.0])
        .show(ui, |ui| {
            ui.label("Fuente UI");
            egui::ComboBox::from_id_salt("ui_font_combo")
                .selected_text(a.ui_font.label())
                .show_ui(ui, |ui| {
                    for preset in UiFontPreset::ALL {
                        ui.selectable_value(&mut a.ui_font, preset, preset.label());
                    }
                });
            ui.end_row();

            paths_committed |= text_row(
                ui,
                "Ruta fuente UI (.ttf)",
                &mut a.custom_ui_font_path,
                "/ruta/a/fuente.ttf",
            )
            .lost_focus();

            ui.label("Fuente de código");
            egui::ComboBox::from_id_salt("mono_font_combo")
                .selected_text(a.mono_font.label())
                .show_ui(ui, |ui| {
                    for preset in MonoFontPreset::ALL {
                        ui.selectable_value(&mut a.mono_font, preset, preset.label());
                    }
                });
            ui.end_row();

            paths_committed |= text_row(
                ui,
                "Ruta fuente código (.ttf)",
                &mut a.custom_mono_font_path,
                "/ruta/a/mono.ttf",
            )
            .lost_focus();

            ui.label("Tamaño UI");
            ui.add(egui::Slider::new(&mut a.ui_font_size, 11.0..=22.0).suffix(" px"));
            ui.end_row();

            ui.label("Tamaño código");
            ui.add(egui::Slider::new(&mut a.code_font_size, 10.0..=22.0).suffix(" px"));
            ui.end_row();

            ui.label("Densidad");
            ui.horizontal(|ui| {
                for density in LayoutDensity::ALL {
                    ui.selectable_value(&mut a.density, density, density.label());
                }
            });
            ui.end_row();
        });

    let after = &state.settings.appearance;
    if *after != before {
        state.style_dirty = true;
    }
    let fonts_changed = after.ui_font != before.ui_font || after.mono_font != before.mono_font;
    if fonts_changed || paths_committed {
        state.fonts_dirty = true;
    }
}

fn render_voice(
    ui: &mut egui::Ui,
    state: &mut DesktopState,
    commands: &mut Vec<DesktopCommand>,
    pal: &ThemePalette,
) {
    ui.label(
        RichText::new("Voz local (Whisper / Piper)")
            .strong()
            .color(pal.accent),
    );
    let v = &mut state.settings.voice;

    egui::Grid::new("voice_grid")
        .num_columns(2)
        .spacing([12.0, 6.0])
        .show(ui, |ui| {
            ui.label("Backend STT");
            egui::ComboBox::from_id_salt("whisper_backend_combo")
                .selected_text(v.whisper_backend.label())
                .show_ui(ui, |ui| {
                    for backend in WhisperBackend::ALL {
                        ui.selectable_value(&mut v.whisper_backend, backend, backend.label());
                    }
                });
            ui.end_row();

            text_row(ui, "Binario Whisper", &mut v.whisper_bin, "autodetección");
            text_row(
                ui,
                "Modelo Whisper",
                &mut v.whisper_model,
                "/ruta/ggml-base.bin",
            );
            text_row(ui, "Idioma", &mut v.whisper_language, "es");
            text_row(
                ui,
                "Comando personalizado",
                &mut v.whisper_custom_cmd,
                "mi-stt {wav}",
            );
            text_row(ui, "Binario Piper", &mut v.piper_bin, "autodetección");
            text_row(ui, "Modelo Piper", &mut v.piper_model, "/ruta/voz.onnx");

            ui.label("Hablante Piper");
            ui.horizontal(|ui| {
                let mut multi = v.piper_speaker.is_some();
                if ui.checkbox(&mut multi, "multi-speaker").changed() {
                    v.piper_speaker = multi.then_some(0);
                }
                if let Some(speaker) = v.piper_speaker.as_mut() {
                    ui.add(egui::DragValue::new(speaker).range(0..=999));
                }
            });
            ui.end_row();

            ui.label("Velocidad Piper");
            ui.add(egui::Slider::new(&mut v.piper_length_scale, 0.5..=2.0));
            ui.end_row();

            text_row(ui, "Grabador", &mut v.recorder_bin, "pw-record / arecord");
            text_row(ui, "Reproductor", &mut v.player_bin, "pw-play / aplay");
        });

    ui.checkbox(
        &mut v.auto_send_after_stt,
        "Enviar automáticamente tras transcribir",
    );
    ui.checkbox(
        &mut v.auto_speak_responses,
        "Leer en voz alta las respuestas nuevas",
    );

    let probe = Box::new(v.clone());

    ui.horizontal(|ui| {
        if ui.button("Diagnosticar").clicked() {
            commands.push(DesktopCommand::VoiceProbe(probe));
        }
        if ui.button("Guardar configuración").clicked() {
            state.status_line = match save_settings_to(&state.config_path, &state.settings) {
                Ok(()) => format!("Configuración guardada en {}", state.config_path.display()),
                Err(err) => format!("Error: {err:#}"),
            };
        }
    });

    if let Some(diag) = &state.voice_diagnostics {
        let ok = |flag: bool| if flag { "✓" } else { "✗" };
        let found =
            |value: &Option<String>| value.as_deref().unwrap_or("no encontrado").to_string();
        ui.label(format!(
            "Grabador: {} · Reproductor: {} · Whisper: {} · Piper: {}",
            found(&diag.recorder),
            found(&diag.player),
            found(&diag.whisper_bin),
            found(&diag.piper_bin),
        ));
        ui.label(format!(
            "Modelo Whisper {} · Modelo Piper {}",
            ok(diag.whisper_model_ok),
            ok(diag.piper_model_ok)
        ));
        for note in &diag.notes {
            ui.label(
                RichText::new(format!("• {note}"))
                    .color(pal.warning)
                    .small(),
            );
        }
    }
}

fn render_daemon(ui: &mut egui::Ui, state: &mut DesktopState, commands: &mut Vec<DesktopCommand>) {
    let pal = state.settings.appearance.theme.palette();
    ui.label(RichText::new("Daemon corvusd").strong().color(pal.accent));
    ui.label(
        RichText::new(format!("Socket: {}", state.socket_path.display()))
            .monospace()
            .color(pal.text_secondary),
    );

    if ui
        .checkbox(
            &mut state.settings.auto_start_daemon,
            "Iniciar corvusd automáticamente",
        )
        .changed()
    {
        state.auto_start_daemon = state.settings.auto_start_daemon;
    }
    ui.horizontal(|ui| {
        ui.label("Modelo por defecto:");
        if ui
            .add(
                egui::TextEdit::singleline(&mut state.settings.default_model)
                    .hint_text("gemma4:e4b-it-qat")
                    .desired_width(260.0),
            )
            .changed()
        {
            // El chat elige el modelo con `new_session_model`; sin resincronizarlo el
            // cambio en Ajustes no tenía ningún efecto en las sesiones nuevas.
            state.new_session_model = state.settings.default_model.clone();
        }
    });

    ui.horizontal(|ui| {
        if ui.button("Iniciar / Reconectar").clicked() {
            commands.push(DesktopCommand::EnsureDaemon);
        }
        if ui.button("Refrescar").clicked() {
            commands.push(super::panels::refresh_command(state));
        }
        if ui.button("Detener").clicked() {
            commands.push(DesktopCommand::StopDaemon);
        }
    });
}
