//! Pestaña de Ayuda: guía interactiva de Corvus ADE, arquitectura Zero-Trust,
//! flujo de trabajo estilo ORCA, configuración de voz (Whisper + Piper) y atajos.

use egui::RichText;

use crate::state::DesktopState;
use crate::theme::{ThemePalette, card_frame, elevated_frame, pill_badge};

/// Renderiza la pestaña de documentación y ayuda integrada del producto.
pub fn render_help_tab(ui: &mut egui::Ui, state: &DesktopState) {
    let pal = state.settings.appearance.theme.palette();
    let density = state.settings.appearance.density;

    egui::ScrollArea::vertical()
        .id_salt("help_tab_scroll")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            elevated_frame(&pal).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.heading(
                    RichText::new("Corvus ADE — Entorno de Desarrollo Agéntico Zero-Trust")
                        .color(pal.accent)
                        .strong(),
                );
                ui.add_space(4.0);
                ui.label(
                    RichText::new(
                        "Interfaz nativa 100% Rust puro (eframe / egui + glow) inspirada en ORCA, \
                         conectada automáticamente al daemon local corvusd mediante Unix Domain Socket (SO_PEERCRED).",
                    )
                    .color(pal.text_secondary),
                );
                ui.add_space(6.0);
                ui.horizontal_wrapped(|ui| {
                    pill_badge(ui, "100% Rust Edition 2024", pal.accent_soft, pal.accent);
                    pill_badge(ui, "Sandbox bwrap + Secretless", pal.bg_card, pal.success);
                    pill_badge(ui, "Context Graph + Obsidian", pal.bg_card, pal.magenta);
                    pill_badge(ui, "System-One Offline", pal.bg_card, pal.warning);
                    pill_badge(ui, "Voz Local Whisper & Piper", pal.bg_card, pal.text_primary);
                });
            });

            ui.add_space(10.0);

            card_frame(&pal, density).show(ui, |ui| {
                ui.set_width(ui.available_width());
                section_heading(ui, "1. ¿Qué es Corvus y cómo funciona?", &pal);
                ui.label(
                    "Corvus separa la interfaz gráfica ligera (corvus-desktop) del motor persistente \
                     de orquestación y seguridad (corvusd). Al abrir el escritorio, Corvus comprueba \
                     automáticamente si corvusd está activo y lo inicia en segundo plano sin que tengas \
                     que abrir una terminal previa.",
                );
                ui.add_space(4.0);
                bullet(
                    ui,
                    "Aislamiento por Git Worktree y Checkpoints Sombra:",
                    "Cada sesión de agente trabaja en su propio worktree aislado (.corvus-worktrees/) \
                     y crea snapshots Git sombra automáticos antes de modificar archivos o ejecutar comandos, \
                     permitiendo rollback instantáneo sin ensuciar el historial git log.",
                    &pal,
                );
                bullet(
                    ui,
                    "Sandbox Linux Zero-Trust (bwrap) y Bóveda Secretless:",
                    "Las herramientas del agente corren confinadas sin montar jamás el directorio .git padre. \
                     Los tokens (GitHub, Linear, APIs) se guardan en SecretVault en RAM con zeroize y solo se \
                     inyectan en tránsito por EgressProxy hacia hosts explícitamente autorizados.",
                    &pal,
                );
            });

            ui.add_space(10.0);

            card_frame(&pal, density).show(ui, |ui| {
                ui.set_width(ui.available_width());
                section_heading(ui, "2. Sistema de Pestañas, Multi-Chat, Editor y Workspaces", &pal);
                bullet(
                    ui,
                    "Barra de Menú Superior:",
                    "Desde Archivo puedes abrir archivos individuales, abrir carpetas de proyecto, \
                     guardar cambios (Ctrl+S), generar un Workspace nuevo completo (con git init y \
                     .corvus-policy.toml) o controlar el daemon corvusd.",
                    &pal,
                );
                bullet(
                    ui,
                    "Pestañas Dinámicas (+ / ×):",
                    "Abre múltiples conversaciones de Chat independientes, varios archivos en el Editor \
                     de código o cualquiera de las vistas técnicas del ADE (Diff, Inbox, Skills, \
                     Fan-Out & DAG, Context Graph, CDP/Conectores/E2EE, Configuración y Ayuda).",
                    &pal,
                );
                bullet(
                    ui,
                    "Sistema de Chats inteligente:",
                    "Si escribes un mensaje en un Chat sin sesión asignada, Corvus crea automáticamente \
                     la sesión aislada en el workspace activo y envía tu prompt en un solo paso.",
                    &pal,
                );
                bullet(
                    ui,
                    "Editor de Texto y Código integrado:",
                    "Incluye numeración de líneas, detección automática de lenguaje (Rust, TOML, JSON, \
                     Markdown), resaltado sintáctico en Rust puro, indicador de cambios pendientes (●) \
                     y botón 'Enviar al Chat' para compartir contexto con el modelo.",
                    &pal,
                );
            });

            ui.add_space(10.0);

            card_frame(&pal, density).show(ui, |ui| {
                ui.set_width(ui.available_width());
                section_heading(ui, "3. Memoria en Grafo, System-One, Skills WASM y Flota", &pal);
                bullet(
                    ui,
                    "Context Graph Temporal + Bóveda Obsidian:",
                    "La memoria se organiza en 4 vistas (Semantic, Temporal, Causal, Entity) sobre SQLite FTS5 \
                     y Personalized PageRank (petgraph), sincronizada bidireccionalmente con notas Markdown.",
                    &pal,
                );
                bullet(
                    ui,
                    "Inbox de 1 Tecla y Plano System-One Offline:",
                    "En la pestaña Inbox puedes aprobar con [A] o rechazar con [X] propuestas de memoria y \
                     skills en cuarentena. Cada decisión entrena localmente el clasificador System-One (100% offline).",
                    &pal,
                );
                bullet(
                    ui,
                    "Skills Zero-Trust, Fan-Out y Pipelines DAG:",
                    "Las skills externas se auditan contra prompt-injection y corren en wasmtime con límites de \
                     fuel y memoria. Fan-Out compite N candidatos en paralelo y DAG ejecuta pipelines declarativos TOML.",
                    &pal,
                );
            });

            ui.add_space(10.0);

            card_frame(&pal, density).show(ui, |ui| {
                ui.set_width(ui.available_width());
                section_heading(
                    ui,
                    "4. Hablar con el modelo: Configuración de Whisper (STT) y Piper (TTS)",
                    &pal,
                );
                ui.label(
                    "Corvus permite conversar por voz con cualquier modelo local o remoto de forma 100% privada:",
                );
                ui.add_space(4.0);
                bullet(
                    ui,
                    "Reconocimiento de voz (Whisper STT):",
                    "Pulsa '🎙 Hablar' en el Chat o en la barra superior para grabar audio a 16 kHz mono \
                     mediante PipeWire (pw-record) o ALSA (arecord). Al pulsar '⏹ Transcribir', Corvus \
                     invoca whisper.cpp (whisper-cli), OpenAI Whisper CLI o tu comando personalizado.",
                    &pal,
                );
                bullet(
                    ui,
                    "Síntesis de voz neuronal (Piper TTS):",
                    "Pulsa '🔊 Escuchar' en cualquier respuesta del asistente o activa 'Auto-leer respuestas' \
                     en el menú Voz para que Piper convierta la respuesta limpia (sin bloques de código crudos) \
                     en audio natural reproducido con pw-play / aplay.",
                    &pal,
                );
                ui.add_space(6.0);
                ui.label(
                    RichText::new("Comandos rápidos de instalación en Linux:")
                        .strong()
                        .color(pal.text_primary),
                );
                let install_guide = concat!(
                    "# 1. Compilar o instalar whisper.cpp y descargar un modelo multilingüe:\n",
                    "git clone https://github.com/ggml-org/whisper.cpp ~/.local/share/whisper.cpp\n",
                    "cmake -B ~/.local/share/whisper.cpp/build -S ~/.local/share/whisper.cpp && ",
                    "cmake --build ~/.local/share/whisper.cpp/build --config Release\n",
                    "ln -sf ~/.local/share/whisper.cpp/build/bin/whisper-cli ~/.local/bin/whisper-cli\n",
                    "sh ~/.local/share/whisper.cpp/models/download-ggml-model.sh base\n\n",
                    "# 2. Instalar Piper TTS y descargar una voz en español (.onnx + .onnx.json):\n",
                    "mkdir -p ~/.local/share/piper\n",
                    "# Coloca el binario `piper` en ~/.local/bin/piper y el modelo .onnx en ~/.local/share/piper/\n",
                    "# Después abre la pestaña Configuración -> Voz y pulsa 'Diagnosticar entorno'."
                );
                egui::Frame::default()
                    .fill(pal.bg_input)
                    .corner_radius(egui::CornerRadius::same(6))
                    .inner_margin(egui::Margin::same(10))
                    .show(ui, |ui| {
                        ui.label(
                            RichText::new(install_guide)
                                .monospace()
                                .small()
                                .color(pal.text_secondary),
                        );
                    });
            });

            ui.add_space(10.0);

            card_frame(&pal, density).show(ui, |ui| {
                ui.set_width(ui.available_width());
                section_heading(ui, "5. Atajos de Teclado", &pal);
                egui::Grid::new("help_shortcuts_grid")
                    .num_columns(2)
                    .spacing([24.0, 6.0])
                    .striped(true)
                    .show(ui, |ui| {
                        shortcut_row(ui, "Ctrl + T", "Abrir nueva pestaña de Chat", &pal);
                        shortcut_row(ui, "Ctrl + N", "Abrir nueva pestaña de Editor", &pal);
                        shortcut_row(ui, "Ctrl + S", "Guardar archivo activo en el Editor", &pal);
                        shortcut_row(ui, "Ctrl + W", "Cerrar pestaña activa", &pal);
                        shortcut_row(ui, "Ctrl + B", "Mostrar / ocultar barra lateral izquierda", &pal);
                        shortcut_row(ui, "Ctrl + Enter", "Enviar mensaje en la pestaña de Chat", &pal);
                        shortcut_row(ui, "Tecla A (en Inbox)", "Aprobar propuesta seleccionada y entrenar System-One", &pal);
                        shortcut_row(ui, "Tecla X (en Inbox)", "Rechazar propuesta seleccionada y entrenar System-One", &pal);
                    });
            });
        });
}

fn section_heading(ui: &mut egui::Ui, title: &str, pal: &ThemePalette) {
    ui.label(RichText::new(title).strong().color(pal.accent));
    ui.add_space(4.0);
}

fn bullet(ui: &mut egui::Ui, title: &str, body: &str, pal: &ThemePalette) {
    ui.horizontal_wrapped(|ui| {
        ui.label(RichText::new("•").color(pal.accent).strong());
        ui.label(RichText::new(title).color(pal.text_primary).strong());
        ui.label(RichText::new(body).color(pal.text_secondary));
    });
    ui.add_space(3.0);
}

fn shortcut_row(ui: &mut egui::Ui, keys: &str, desc: &str, pal: &ThemePalette) {
    ui.label(RichText::new(keys).monospace().strong().color(pal.accent));
    ui.label(RichText::new(desc).color(pal.text_primary));
    ui.end_row();
}
