//! Interfaz gráfica de escritorio 100% Rust puro (`eframe` / `egui`) para `corvus`.

mod daemon;
mod ipc;
mod state;
mod terminal;
mod theme;
mod views;
mod voice;
mod web;
mod web_security;
mod webview_gtk;
mod workspace;

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver};

use anyhow::{Result, anyhow};
use clap::Parser;
use corvus_core::default_socket_path;
use tracing_subscriber::EnvFilter;

use crate::ipc::{DesktopBridge, DesktopCommand, DesktopEvent};
use crate::state::{DEFAULT_DESKTOP_MODEL, DesktopState};
use crate::web::{StudioServerConfig, run_studio_desktop_app};
use crate::workspace::{default_desktop_config_path, load_settings_from};

/// Dirección local por defecto del servidor Studio Web/PWA.
pub const DEFAULT_STUDIO_BIND: &str = "127.0.0.1:7878";

/// Opciones de línea de comandos para la aplicación de escritorio `corvus-desktop`.
#[derive(Debug, Parser)]
#[command(
    name = "corvus-desktop",
    version,
    about = "Interfaz gráfica Senior Web/PWA y escritorio nativo en Rust para corvusd"
)]
struct Cli {
    /// Ruta al Unix Domain Socket de `corvusd`.
    #[arg(long, value_name = "PATH", default_value_os_t = default_socket_path())]
    socket: PathBuf,

    /// Modelo LLM por defecto al crear sesiones nuevas (si se omite, se usa `default_model` de `desktop.toml`).
    #[arg(long, value_name = "MODEL")]
    model: Option<String>,

    /// Desactiva el arranque automático de `corvusd` al abrir la interfaz.
    #[arg(long)]
    no_autostart: bool,

    /// Dirección IP:PUERTO donde escuchar el servidor Studio Web/Remoto (usa 0.0.0.0:7878 en servidor Linux para conectar desde Windows).
    #[arg(long, value_name = "ADDR", default_value = DEFAULT_STUDIO_BIND)]
    bind: SocketAddr,

    /// Token de autenticación opcional requerido para clientes remotos (cabecera X-Corvus-Token o ?token=).
    #[arg(long, value_name = "TOKEN")]
    token: Option<String>,

    /// No abrir automáticamente el navegador local al iniciar el servidor Studio.
    #[arg(long)]
    no_open: bool,

    /// Ruta inicial de carpeta o archivo a abrir en el Workspace (igual que `corvus desktop .`).
    #[arg(value_name = "PATH")]
    workspace: Option<PathBuf>,

    /// Instala el lanzador `.desktop` e icono SVG de Corvus ADE en el escritorio Linux.
    #[arg(long)]
    install_desktop: bool,

    /// Lanza la interfaz en el navegador web/PWA del sistema en lugar de la ventana nativa de escritorio.
    #[arg(long)]
    web: bool,

    /// Lanza la ventana nativa ligera `eframe/egui` en lugar del Studio Web/PWA Senior.
    #[arg(long)]
    native: bool,
}

/// Aplicación principal `eframe` para el entorno agéntico Zero-Trust `corvus`.
pub struct CorvusDesktopApp {
    pub state: DesktopState,
    bridge: Option<DesktopBridge>,
    event_rx: Option<Receiver<DesktopEvent>>,
}

impl CorvusDesktopApp {
    /// Crea una instancia sin conexión ni hilos en segundo plano (para tests headless).
    #[allow(dead_code)]
    #[must_use]
    pub fn new_headless(socket_path: PathBuf, model: impl Into<String>) -> Self {
        Self {
            state: DesktopState::new(socket_path, model),
            bridge: None,
            event_rx: None,
        }
    }

    /// Crea la aplicación conectando el puente IPC en segundo plano con el contexto `egui`.
    #[must_use]
    pub fn from_creation_context(
        cc: &eframe::CreationContext<'_>,
        socket_path: PathBuf,
        model: Option<String>,
        no_autostart: bool,
        initial_workspace: Option<PathBuf>,
    ) -> Self {
        let config_path = default_desktop_config_path();
        let settings = load_settings_from(&config_path);
        let effective_model = model
            .map(|m| m.trim().to_string())
            .filter(|m| !m.is_empty())
            .or_else(|| {
                let from_settings = settings.default_model.trim().to_string();
                (!from_settings.is_empty()).then_some(from_settings)
            })
            .unwrap_or_else(|| DEFAULT_DESKTOP_MODEL.to_string());
        let auto_start = !no_autostart && settings.auto_start_daemon;

        let mut state = DesktopState::new_with_settings(
            socket_path.clone(),
            effective_model,
            settings,
            config_path,
        );
        state.auto_start_daemon = auto_start;

        if let Some(target) = initial_workspace {
            let resolved = std::fs::canonicalize(&target).unwrap_or(target);
            if resolved.is_file() {
                if let Some(parent) = resolved.parent().filter(|p| p.is_dir()) {
                    state.set_workspace_root(parent.to_path_buf());
                }
                let _ = state.open_file_in_editor(resolved);
            } else if resolved.is_dir() {
                state.set_workspace_root(resolved);
            }
        }

        theme::apply_theme_to_ctx(&cc.egui_ctx, &state.settings.appearance);
        if let Some(warn) = theme::apply_fonts_to_ctx(&cc.egui_ctx, &state.settings.appearance) {
            state.status_line = format!("Aviso fuente: {warn}");
        }
        state.style_dirty = false;
        state.fonts_dirty = false;

        let (event_tx, event_rx) = mpsc::channel();

        let bridge = match DesktopBridge::connect_with_options(
            socket_path,
            event_tx,
            Some(cc.egui_ctx.clone()),
            auto_start,
        ) {
            Ok(bridge) => {
                bridge.send(DesktopCommand::EnsureDaemonAndRefresh {
                    selected_session: state.selected_session,
                    repo_path: state.active_repo_path(),
                });
                Some(bridge)
            }
            Err(err) => {
                state.status_line = format!("Error: {err:#}");
                None
            }
        };

        Self {
            state,
            bridge,
            event_rx: Some(event_rx),
        }
    }

    /// Drena todos los eventos IPC pendientes y los aplica al estado de la UI.
    pub fn poll_events(&mut self) {
        let Some(rx) = &self.event_rx else {
            return;
        };
        while let Ok(ev) = rx.try_recv() {
            self.state.apply_event(ev);
        }
    }

    /// Renderiza un frame completo devolviendo los comandos emitidos por la interacción.
    pub fn render_ui_collecting(&mut self, ui: &mut egui::Ui) -> Vec<DesktopCommand> {
        let commands = views::render_workspace(ui, &mut self.state);
        if let Some(bridge) = &self.bridge {
            for cmd in &commands {
                bridge.send(cmd.clone());
            }
        }
        commands
    }

    /// Renderiza toda la interfaz dentro de `ui` (punto de entrada reutilizable en tests headless).
    pub fn render_ui(&mut self, ui: &mut egui::Ui) {
        let _ = self.render_ui_collecting(ui);
    }
}

impl eframe::App for CorvusDesktopApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        if self.state.style_dirty {
            theme::apply_theme_to_ctx(ui.ctx(), &self.state.settings.appearance);
            self.state.style_dirty = false;
        }
        if self.state.fonts_dirty {
            if let Some(warn) = theme::apply_fonts_to_ctx(ui.ctx(), &self.state.settings.appearance)
            {
                self.state.status_line = format!("Aviso fuente: {warn}");
            }
            self.state.fonts_dirty = false;
        }
        self.poll_events();
        self.render_ui(ui);
    }
}

fn init_tracing() {
    let env_filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(env_filter)
        .with_target(false)
        .try_init();
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    if !cli.native
        && !cli.web
        && !cli.install_desktop
        && !cli.no_open
        && cli.bind.ip().is_loopback()
    {
        webview_gtk::configure_linux_webview_env_before_threads();
    }
    init_tracing();

    if cli.install_desktop {
        let path = web::install_desktop_launcher()?;
        println!("Acceso directo instalado en: {}", path.display());
        return Ok(());
    }

    let socket_path = cli.socket;
    let model = cli.model;
    let no_autostart = cli.no_autostart;
    let initial_workspace = cli.workspace;

    if !cli.native {
        let settings = load_settings_from(&default_desktop_config_path());
        return run_studio_desktop_app(StudioServerConfig {
            bind_addr: cli.bind,
            socket_path,
            default_model: model.unwrap_or_default(),
            auto_start_daemon: !no_autostart && settings.auto_start_daemon,
            auth_token: cli.token,
            open_browser: !cli.no_open,
            web_only: cli.web,
            initial_workspace,
        });
    }

    let mut viewport = egui::ViewportBuilder::default()
        .with_inner_size([1440.0, 900.0])
        .with_min_inner_size([960.0, 620.0]);
    if let Ok(icon) = eframe::icon_data::from_png_bytes(web::STUDIO_ICON_PNG_128) {
        viewport = viewport.with_icon(icon);
    }

    let native_options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };
    eframe::run_native(
        "Corvus Desktop — ADE Zero-Trust",
        native_options,
        Box::new(move |cc| {
            Ok(Box::new(CorvusDesktopApp::from_creation_context(
                cc,
                socket_path,
                model,
                no_autostart,
                initial_workspace,
            )))
        }),
    )
    .map_err(|err| anyhow!("Error ejecutando interfaz gráfica eframe: {err}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    use chrono::Utc;
    use corvus_core::{
        AgentEvent, AgentEventEnvelope, CapabilityProfile, CdpTargetInfo, CheckpointId,
        CheckpointInfo, DagRunReport, DagStepKind, DagStepResult, DagStepStatus,
        DesignNodeSnapshot, DiffAnnotation, DiffSummary, DomBoxModel, ExternalIssue,
        ExternalProvider, FanOutCandidateResult, FanOutReport, FileChangeStatus, FileDiffStat,
        GraphStats, GraphView, HealthStatus, InboxProposal, InboxProposalKind, InboxProposalStatus,
        IpcPayload, IpcRequest, IpcResponse, MemoryNodeSummary, MemoryScope, NetworkPolicy,
        PairedDeviceInfo, ProjectId, RemoteAlert, RemoteAlertSeverity, RemotePairingTicket,
        RemoteStatus, SessionId, SessionStatus, SessionSummary, SkillExecutionMode, SkillManifest,
        SkillPermissions, SkillRecord, SkillScanFinding, SkillScanReport, SkillScanSeverity,
        SkillScanVerdict, SkillStatus, SystemOneMetrics,
    };
    use tempfile::TempDir;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::UnixListener;

    use crate::daemon::{DaemonBootStatus, ensure_corvusd_running};
    use crate::state::{ModalDialog, NewWorkspaceForm, SidebarSection, TabKind};
    use crate::theme::{ThemePreset, UiFontPreset};
    use crate::workspace::DesktopSettings;

    fn sample_populated_state(socket_path: PathBuf) -> DesktopState {
        let now = Utc::now();
        let session_id = SessionId::new();
        let repo_path = PathBuf::from("/tmp/corvus-demo-repo");
        let project_id = ProjectId::from_repo_path(&repo_path);

        let mut state = DesktopState::new(socket_path.clone(), DEFAULT_DESKTOP_MODEL);
        state.health = Some(HealthStatus {
            version: "0.1.0".to_string(),
            pid: 4242,
            socket_path,
            git_available: true,
            bwrap_available: true,
            ollama_reachable: true,
            active_sessions: 1,
        });
        state.sessions = vec![SessionSummary {
            session_id,
            repo_path: repo_path.clone(),
            worktree_path: PathBuf::from("/tmp/corvus-wt-1"),
            branch_name: "corvus/feat-ui".to_string(),
            model: "gemma4:e4b-it-qat".to_string(),
            profile: CapabilityProfile::LocalCompact,
            network_policy: NetworkPolicy::DenyAll,
            status: SessionStatus::Active,
            created_at: now,
        }];
        state.selected_session = Some(session_id);
        state.events = vec![
            AgentEventEnvelope::new(
                session_id,
                AgentEvent::PromptSubmitted {
                    prompt: "Implementa dashboard desktop".to_string(),
                },
            ),
            AgentEventEnvelope::new(
                session_id,
                AgentEvent::DesignContextCaptured {
                    selector: "#hero".to_string(),
                    page_url: "http://127.0.0.1:3000".to_string(),
                },
            ),
            AgentEventEnvelope::new(
                session_id,
                AgentEvent::RemoteInboxDecided {
                    device_id: "phone-1".to_string(),
                    proposal_id: "prop-1".to_string(),
                    approved: true,
                },
            ),
        ];
        state.checkpoints = vec![CheckpointInfo {
            id: CheckpointId::new("0001-init"),
            session_id,
            seq: 1,
            label: "init".to_string(),
            tree_hash: "abcdef0123456789".to_string(),
            commit_hash: "1234567890abcdef".to_string(),
            ref_name: "refs/corvus/checkpoints/1".to_string(),
            created_at: now,
        }];
        state.diff = Some(DiffSummary {
            files: vec![FileDiffStat {
                path: "src/lib.rs".to_string(),
                status: FileChangeStatus::Modified,
                additions: 2,
                deletions: 1,
            }],
            total_additions: 2,
            total_deletions: 1,
            unified_patch: "@@ -1,2 +1,3 @@\n-fn old() {}\n+fn new_fn() {}\n+pub fn ok() {}\n"
                .to_string(),
        });
        state.diff_annotations = vec![DiffAnnotation {
            id: "ann-1".to_string(),
            session_id,
            file_path: "src/lib.rs".to_string(),
            line: 2,
            comment: "Añadir docstring".to_string(),
            resolved: false,
            created_at: now,
        }];
        state.inbox_proposals = vec![InboxProposal {
            id: "prop-1".to_string(),
            kind: InboxProposalKind::PromoteToGlobal,
            project_id: Some(project_id),
            source_node_id: Some("node-1".to_string()),
            title: "Usar Result tipado en el núcleo".to_string(),
            sanitized_summary: "Evitar unwrap() en módulos core".to_string(),
            sanitized_body: "Detalle completo".to_string(),
            rationale: "Detectado en 3 revisiones".to_string(),
            recommended_action: "approve".to_string(),
            confidence: 0.91,
            status: InboxProposalStatus::Pending,
            created_at: now,
            decided_at: None,
        }];
        state.system1_metrics = Some(SystemOneMetrics {
            total_decisions: 12,
            labeled_examples: 9,
            accuracy: 0.89,
            brier_score: 0.09,
            model_version: 3,
            last_trained_at: Some(now),
        });
        state.skills = vec![SkillRecord {
            manifest: SkillManifest {
                name: "rust-audit".to_string(),
                version: "0.2.0".to_string(),
                description: "Audita código Rust en sandbox".to_string(),
                author: Some("corvus".to_string()),
                execution_mode: SkillExecutionMode::Wasm,
                entrypoint: Some("audit.wasm".to_string()),
                sha256: Some("deadbeef".to_string()),
                source_url: None,
                permissions: SkillPermissions::default(),
                tags: vec!["rust".to_string()],
            },
            instructions_md: "# Instrucciones".to_string(),
            sha256: "deadbeef".to_string(),
            status: SkillStatus::Quarantined,
            scan_report: SkillScanReport {
                verdict: SkillScanVerdict::Review,
                risk_score: 28,
                findings: vec![SkillScanFinding {
                    code: "PERM_01".to_string(),
                    severity: SkillScanSeverity::Warning,
                    message: "Requiere lectura de archivos".to_string(),
                }],
            },
            install_dir: PathBuf::from("/tmp/skills/rust-audit"),
            installed_at: now,
            updated_at: now,
        }];
        state.fanout_report = Some(FanOutReport {
            run_id: "fo-1".to_string(),
            prompt: "Optimizar parser".to_string(),
            winner_label: Some("compact".to_string()),
            candidates: vec![FanOutCandidateResult {
                label: "compact".to_string(),
                session_id,
                branch_name: "corvus/fo-compact".to_string(),
                worktree_path: PathBuf::from("/tmp/wt-fo"),
                backend: "gemma4:e4b-it-qat".to_string(),
                success: true,
                final_response: "Listo".to_string(),
                total_tokens: 420,
                duration_ms: 950,
                verify_exit_code: Some(0),
                verify_output: Some("ok".to_string()),
                diff: DiffSummary::default(),
                score: 98,
                error: None,
            }],
            total_duration_ms: 980,
        });
        state.dag_report = Some(DagRunReport {
            run_id: "dag-1".to_string(),
            pipeline_name: "verify-flow".to_string(),
            session_id,
            succeeded: true,
            execution_order: vec!["check".to_string()],
            steps: vec![DagStepResult {
                step_id: "check".to_string(),
                kind: DagStepKind::SandboxCommand,
                status: DagStepStatus::Succeeded,
                checkpoint_id: Some(CheckpointId::new("0002-dag")),
                output: "cargo check ok".to_string(),
                exit_code: Some(0),
                duration_ms: 120,
                error: None,
            }],
            total_duration_ms: 130,
        });
        state.memory_stats = Some(GraphStats {
            total_nodes: 20,
            active_nodes: 18,
            superseded_nodes: 2,
            total_edges: 15,
            project_nodes: 14,
            global_nodes: 6,
            pending_inbox: 1,
            vault_path: PathBuf::from("/tmp/corvus-vault"),
        });
        state.memory_nodes = vec![MemoryNodeSummary {
            id: "node-1".to_string(),
            scope: MemoryScope::Project(project_id),
            view: GraphView::Causal,
            title: "No mutar env en tests".to_string(),
            short_summary: "Edition 2024 exige evitar std::env::set_var".to_string(),
            body: Some("Usar TempDir y flags explícitos".to_string()),
            score: 0.96,
            valid_from: now,
            valid_to: None,
        }];
        state.cdp_targets = vec![CdpTargetInfo {
            id: "page-1".to_string(),
            title: "Corvus Preview".to_string(),
            url: "http://127.0.0.1:3000".to_string(),
            target_type: "page".to_string(),
            websocket_debugger_url: Some("ws://127.0.0.1:9222/devtools/page/1".to_string()),
        }];
        state.design_snapshot = Some(DesignNodeSnapshot {
            page_url: "http://127.0.0.1:3000".to_string(),
            page_title: "Corvus Preview".to_string(),
            selector: "#hero".to_string(),
            tag_name: "section".to_string(),
            outer_html: "<section id=\"hero\">Hola</section>".to_string(),
            computed_styles: vec![("display".to_string(), "flex".to_string())],
            bounding_box: Some(DomBoxModel {
                x: 0,
                y: 0,
                width: 1200,
                height: 400,
            }),
            captured_at: now,
        });
        state.design_prompt_response = Some("Contraste validado".to_string());
        state.external_issues = vec![ExternalIssue {
            provider: ExternalProvider::GitHub,
            id: "101".to_string(),
            number_or_key: "#101".to_string(),
            title: "Añadir soporte E2EE".to_string(),
            body: "Detalles".to_string(),
            state: "open".to_string(),
            url: "https://github.com/org/repo/issues/101".to_string(),
            labels: vec!["security".to_string()],
            author: Some("alice".to_string()),
        }];
        state.remote_status = Some(RemoteStatus {
            server_pubkey_b64: "PUBKEY".to_string(),
            fingerprint_sha256: "SHA256:ABCD1234".to_string(),
            gateway_bind: Some("127.0.0.1:9443".to_string()),
            paired_devices: 1,
            active_devices: 1,
            pending_alerts: 1,
        });
        state.remote_devices = vec![PairedDeviceInfo {
            device_id: "dev-1".to_string(),
            name: "Pixel".to_string(),
            public_key_b64: "DEV_PUB".to_string(),
            paired_at: now,
            last_seq: 7,
            revoked: false,
        }];
        state.remote_alerts = vec![RemoteAlert {
            id: "alert-1".to_string(),
            severity: RemoteAlertSeverity::Critical,
            title: "Skill en cuarentena".to_string(),
            summary: "Revisar rust-audit".to_string(),
            proposal_id: Some("prop-1".to_string()),
            created_at: now,
        }];
        state.pairing_ticket = Some(RemotePairingTicket {
            pairing_code: "998877".to_string(),
            server_pubkey_b64: "PUBKEY".to_string(),
            fingerprint_sha256: "SHA256:ABCD1234".to_string(),
            pairing_uri: "corvus://pair?code=998877".to_string(),
            expires_at: now,
        });
        state
    }

    #[test]
    fn cli_parses_defaults_and_custom_flags() {
        let default_cli = Cli::try_parse_from(["corvus-desktop"]).expect("parseo CLI por defecto");
        assert_eq!(default_cli.socket, default_socket_path());
        assert!(default_cli.model.is_none());
        assert!(!default_cli.no_autostart);
        assert_eq!(
            default_cli.bind,
            DEFAULT_STUDIO_BIND.parse::<SocketAddr>().unwrap()
        );
        assert!(default_cli.token.is_none());
        assert!(!default_cli.no_open);
        assert!(!default_cli.web);
        assert!(!default_cli.native);
        assert!(default_cli.workspace.is_none());
        assert!(!default_cli.install_desktop);

        let custom_cli = Cli::try_parse_from([
            "corvus-desktop",
            "--socket",
            "/tmp/corvus-test.sock",
            "--model",
            "qwen2.5-coder:14b",
            "--no-autostart",
            "--bind",
            "0.0.0.0:8899",
            "--token",
            "win-secret",
            "--no-open",
            "--install-desktop",
            "--web",
            "--native",
            "/tmp/mi-proyecto",
        ])
        .expect("parseo CLI con flags");
        assert_eq!(custom_cli.socket, PathBuf::from("/tmp/corvus-test.sock"));
        assert_eq!(custom_cli.model.as_deref(), Some("qwen2.5-coder:14b"));
        assert!(custom_cli.no_autostart);
        assert_eq!(
            custom_cli.bind,
            "0.0.0.0:8899".parse::<SocketAddr>().unwrap()
        );
        assert_eq!(custom_cli.token.as_deref(), Some("win-secret"));
        assert!(custom_cli.no_open);
        assert!(custom_cli.install_desktop);
        assert!(custom_cli.web);
        assert!(custom_cli.native);
        assert_eq!(
            custom_cli.workspace,
            Some(PathBuf::from("/tmp/mi-proyecto"))
        );
    }

    #[test]
    fn headless_renders_all_tab_kinds_themes_and_layouts_without_panicking() {
        let ctx = egui::Context::default();
        let mut app = CorvusDesktopApp::new_headless(
            PathBuf::from("/tmp/corvusd.sock"),
            DEFAULT_DESKTOP_MODEL,
        );
        let editor_id = app.state.new_editor_tab();
        let term_id = app.state.new_terminal_tab();
        let preview_id = app
            .state
            .open_url_preview_tab("https://example.com".to_string());
        let chat_id = app.state.active_chat_id().unwrap_or(1);

        assert_eq!(ThemePreset::ALL.len(), 6);
        assert_eq!(ThemePreset::default(), ThemePreset::BohemianEspresso);

        let all_kinds = [
            (TabKind::Chat(chat_id), "Chat 1"),
            (TabKind::Editor(editor_id), "Editor"),
            (TabKind::Terminal(term_id), "Terminal"),
            (TabKind::Preview(preview_id), "Preview"),
            (TabKind::Diff, "Diff"),
            (TabKind::Inbox, "Inbox"),
            (TabKind::Skills, "Skills"),
            (TabKind::Orchestration, "Fan-Out & DAG"),
            (TabKind::Memory, "Context Graph"),
            (TabKind::Integrations, "CDP / Conectores / E2EE"),
            (TabKind::Settings, "Configuración"),
            (TabKind::Help, "Ayuda"),
        ];

        for preset in ThemePreset::ALL {
            app.state.settings.appearance.theme = preset;
            theme::apply_theme_to_ctx(&ctx, &app.state.settings.appearance);
            for (kind, title) in all_kinds {
                match kind {
                    TabKind::Chat(_)
                    | TabKind::Editor(_)
                    | TabKind::Terminal(_)
                    | TabKind::Preview(_) => {
                        if let Some(tab) = app.state.tabs.iter().find(|t| t.kind == kind) {
                            app.state.select_tab(tab.id);
                        }
                    }
                    _ => {
                        let _ = app.state.open_or_focus_singleton_tab(kind, title);
                    }
                }
                let output = ctx.run_ui(egui::RawInput::default(), |ui| {
                    app.render_ui(ui);
                });
                assert!(
                    !output.shapes.is_empty(),
                    "la pestaña {kind:?} en tema {preset:?} debe producir geometría egui"
                );
                output.drop_without_applying_deltas();
            }
        }
    }

    #[test]
    fn bohemian_themes_legacy_aliases_and_serif_fonts_render_cleanly() {
        let ctx = egui::Context::default();
        let mut app = CorvusDesktopApp::new_headless(
            PathBuf::from("/tmp/corvusd-bohemian.sock"),
            DEFAULT_DESKTOP_MODEL,
        );
        let _ = app
            .state
            .open_or_focus_singleton_tab(TabKind::Settings, "Configuración");

        for (legacy_toml, expected_theme, expected_font) in [
            (
                "[appearance]\ntheme = \"OrcaDark\"\nui_font = \"LiberationSerif\"\n",
                ThemePreset::BohemianEspresso,
                UiFontPreset::LiberationSerif,
            ),
            (
                "[appearance]\ntheme = \"OrcaMidnight\"\nui_font = \"DejaVuSerif\"\n",
                ThemePreset::BohemianTerracottaDusk,
                UiFontPreset::DejaVuSerif,
            ),
            (
                "[appearance]\ntheme = \"CarbonMono\"\nui_font = \"LiberationSerif\"\n",
                ThemePreset::BohemianVelvetIndigo,
                UiFontPreset::LiberationSerif,
            ),
            (
                "[appearance]\ntheme = \"NordicFrost\"\nui_font = \"DejaVuSerif\"\n",
                ThemePreset::BohemianVelvetIndigo,
                UiFontPreset::DejaVuSerif,
            ),
            (
                "[appearance]\ntheme = \"PaperLight\"\nui_font = \"LiberationSerif\"\n",
                ThemePreset::BohemianParchment,
                UiFontPreset::LiberationSerif,
            ),
            (
                "[appearance]\ntheme = \"WarmSand\"\nui_font = \"DejaVuSerif\"\n",
                ThemePreset::BohemianOchreSun,
                UiFontPreset::DejaVuSerif,
            ),
        ] {
            let parsed: DesktopSettings =
                toml::from_str(legacy_toml).expect("deserializar DesktopSettings legado");
            assert_eq!(parsed.appearance.theme, expected_theme);
            assert_eq!(parsed.appearance.ui_font, expected_font);

            app.state.settings = parsed;
            theme::apply_theme_to_ctx(&ctx, &app.state.settings.appearance);
            assert_eq!(
                theme::apply_fonts_to_ctx(&ctx, &app.state.settings.appearance),
                None
            );
            let output = ctx.run_ui(egui::RawInput::default(), |ui| {
                app.render_ui(ui);
            });
            assert!(!output.shapes.is_empty());
            output.drop_without_applying_deltas();
        }
    }

    #[test]
    fn headless_renders_populated_state_sidebar_files_inspector_and_modals() {
        let ctx = egui::Context::default();
        let socket_path = PathBuf::from("/tmp/corvusd-populated.sock");
        let mut app = CorvusDesktopApp::new_headless(socket_path.clone(), DEFAULT_DESKTOP_MODEL);
        app.state = sample_populated_state(socket_path);
        if let Some(sid) = app.state.selected_session {
            app.state.sync_chat_from_session_events(sid);
        }
        let ed_id = app.state.new_editor_tab();
        if let Some(doc) = app.state.editors.iter_mut().find(|d| d.id == ed_id) {
            doc.content = "pub fn demo() -> i32 { 42 }\n".to_string();
        }
        app.state.settings.show_inspector = true;
        app.state.sidebar_section = SidebarSection::Files;

        let all_kinds = [
            TabKind::Chat(1),
            TabKind::Editor(ed_id),
            TabKind::Diff,
            TabKind::Inbox,
            TabKind::Skills,
            TabKind::Orchestration,
            TabKind::Memory,
            TabKind::Integrations,
            TabKind::Settings,
            TabKind::Help,
        ];

        for kind in all_kinds {
            if let Some(tab) = app.state.tabs.iter().find(|t| t.kind == kind) {
                app.state.select_tab(tab.id);
            } else {
                let _ = app.state.open_or_focus_singleton_tab(kind, "Tab");
            }
            let output = ctx.run_ui(egui::RawInput::default(), |ui| {
                app.render_ui(ui);
            });
            assert!(!output.shapes.is_empty());
            output.drop_without_applying_deltas();
        }

        // Renderizar también con diálogos modales activos.
        for modal in [
            ModalDialog::NewWorkspace(NewWorkspaceForm {
                parent_dir: "/tmp".to_string(),
                name: "orca-ws".to_string(),
                init_git: true,
                write_policy: true,
            }),
            ModalDialog::OpenPath {
                is_dir: false,
                value: "/tmp/file.rs".to_string(),
            },
            ModalDialog::SaveAs {
                editor_id: ed_id,
                value: "/tmp/out.rs".to_string(),
            },
        ] {
            app.state.modal = modal;
            let output = ctx.run_ui(egui::RawInput::default(), |ui| {
                app.render_ui(ui);
            });
            assert!(!output.shapes.is_empty());
            output.drop_without_applying_deltas();
        }
    }

    #[test]
    fn inbox_keyboard_shortcut_a_and_x_emit_decide_commands() {
        let ctx = egui::Context::default();
        let socket_path = PathBuf::from("/tmp/corvusd-keys.sock");
        let mut app = CorvusDesktopApp::new_headless(socket_path.clone(), DEFAULT_DESKTOP_MODEL);
        app.state = sample_populated_state(socket_path);
        let _ = app
            .state
            .open_or_focus_singleton_tab(TabKind::Inbox, "Inbox");

        let approve_input = egui::RawInput {
            events: vec![egui::Event::Key {
                key: egui::Key::A,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
            ..Default::default()
        };
        let mut emitted_approve = Vec::new();
        let output_approve = ctx.run_ui(approve_input, |ui| {
            emitted_approve = app.render_ui_collecting(ui);
        });
        output_approve.drop_without_applying_deltas();
        assert_eq!(
            emitted_approve,
            vec![DesktopCommand::DecideInbox {
                proposal_id: "prop-1".to_string(),
                approve: true,
            }]
        );

        let reject_input = egui::RawInput {
            events: vec![egui::Event::Key {
                key: egui::Key::X,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
            ..Default::default()
        };
        let mut emitted_reject = Vec::new();
        let output_reject = ctx.run_ui(reject_input, |ui| {
            emitted_reject = app.render_ui_collecting(ui);
        });
        output_reject.drop_without_applying_deltas();
        assert_eq!(
            emitted_reject,
            vec![DesktopCommand::DecideInbox {
                proposal_id: "prop-1".to_string(),
                approve: false,
            }]
        );
    }

    #[tokio::test]
    async fn ensure_corvusd_running_detects_active_socket_without_spawning() {
        let tmp = TempDir::new().expect("tempdir");
        let sock = tmp.path().join("already.sock");
        let server = spawn_mock_ipc_server(sock.clone(), |req| match req {
            IpcRequest::Ping => IpcResponse::ok(IpcPayload::Pong),
            _ => IpcResponse::err("UNHANDLED", "no manejado"),
        })
        .await;

        let status = ensure_corvusd_running(&sock)
            .await
            .expect("debe detectar daemon activo");
        assert_eq!(status, DaemonBootStatus::AlreadyRunning);

        server.abort();
    }

    #[test]
    fn state_apply_event_updates_fields_and_clamps_selection() {
        let socket_path = PathBuf::from("/tmp/corvus-state.sock");
        let populated = sample_populated_state(socket_path.clone());
        let mut state = DesktopState::new(socket_path, DEFAULT_DESKTOP_MODEL);

        state.apply_event(DesktopEvent::Busy(true));
        assert!(state.busy);

        state.apply_event(DesktopEvent::StatusMessage("Sincronizado".to_string()));
        assert_eq!(state.status_line, "Sincronizado");

        state.apply_event(DesktopEvent::Health(populated.health.clone().unwrap()));
        assert!(state.health.is_some());

        state.apply_event(DesktopEvent::Sessions(populated.sessions.clone()));
        assert_eq!(state.sessions.len(), 1);
        assert_eq!(state.selected_session, populated.selected_session);

        state.apply_event(DesktopEvent::SessionDetails {
            session_id: populated.selected_session.unwrap(),
            events: populated.events.clone(),
            diff: populated.diff.clone().unwrap(),
            annotations: populated.diff_annotations.clone(),
            checkpoints: populated.checkpoints.clone(),
        });
        assert_eq!(state.events.len(), 3);
        assert!(state.diff.is_some());
        assert_eq!(state.checkpoints.len(), 1);

        state.selected_proposal = 99;
        state.apply_event(DesktopEvent::InboxAndSystem1 {
            proposals: populated.inbox_proposals.clone(),
            metrics: populated.system1_metrics.clone(),
        });
        assert_eq!(state.selected_proposal, 0);
        assert!(state.system1_metrics.is_some());

        state.apply_event(DesktopEvent::DesignTargets(populated.cdp_targets.clone()));
        assert_eq!(state.cdp_ws_url, "ws://127.0.0.1:9222/devtools/page/1");

        state.apply_event(DesktopEvent::Error("fallo simulado".to_string()));
        assert!(!state.busy);
        assert_eq!(state.status_line, "Error: fallo simulado");

        state.apply_event(DesktopEvent::Sessions(Vec::new()));
        assert_eq!(state.selected_session, None);
        assert!(state.events.is_empty());
        assert!(state.diff.is_none());
    }

    async fn spawn_mock_ipc_server(
        socket_path: PathBuf,
        handler: impl Fn(IpcRequest) -> IpcResponse + Send + Sync + 'static,
    ) -> tokio::task::JoinHandle<()> {
        let listener = UnixListener::bind(&socket_path).expect("bind mock UnixListener");
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let (reader, mut writer) = stream.into_split();
                let mut lines = BufReader::new(reader);
                let mut raw = String::new();
                if lines.read_line(&mut raw).await.unwrap_or(0) == 0 {
                    continue;
                }
                let req: IpcRequest = serde_json::from_str(raw.trim()).expect("IpcRequest válido");
                let resp = handler(req);
                let mut out = serde_json::to_string(&resp).expect("IpcResponse válido");
                out.push('\n');
                let _ = writer.write_all(out.as_bytes()).await;
                let _ = writer.flush().await;
            }
        })
    }

    #[tokio::test]
    async fn ipc_send_request_roundtrips_with_mock_unix_listener() {
        let tmp = TempDir::new().expect("tempdir");
        let sock = tmp.path().join("mock.sock");
        let sock_for_health = sock.clone();

        let server = spawn_mock_ipc_server(sock.clone(), move |req| match req {
            IpcRequest::Ping => IpcResponse::ok(IpcPayload::Pong),
            IpcRequest::Health => IpcResponse::ok(IpcPayload::Health(HealthStatus {
                version: "0.1.0-test".to_string(),
                pid: 777,
                socket_path: sock_for_health.clone(),
                git_available: true,
                bwrap_available: true,
                ollama_reachable: false,
                active_sessions: 2,
            })),
            _ => IpcResponse::err("NOT_IMPLEMENTED", "no soportado en mock"),
        })
        .await;

        let ping = ipc::send_ipc_request(&sock, &IpcRequest::Ping)
            .await
            .expect("ping ok");
        assert_eq!(ping, IpcPayload::Pong);

        let health = ipc::send_ipc_request(&sock, &IpcRequest::Health)
            .await
            .expect("health ok");
        match health {
            IpcPayload::Health(h) => {
                assert_eq!(h.pid, 777);
                assert_eq!(h.active_sessions, 2);
            }
            other => panic!("payload inesperado: {other:?}"),
        }

        let err = ipc::send_ipc_request(&sock, &IpcRequest::Shutdown)
            .await
            .expect_err("error esperado");
        assert!(err.to_string().contains("[NOT_IMPLEMENTED]"));

        server.abort();
    }

    #[tokio::test]
    async fn desktop_bridge_connects_and_delivers_events_from_mock_daemon() {
        let disconnected = DesktopBridge::new_disconnected(PathBuf::from("/tmp/none.sock"));
        assert!(!disconnected.is_connected());
        assert!(!disconnected.send(DesktopCommand::SyncVault));

        let tmp = TempDir::new().expect("tempdir");
        let sock = tmp.path().join("bridge.sock");
        let sock_for_server = sock.clone();

        let server = spawn_mock_ipc_server(sock.clone(), move |req| match req {
            IpcRequest::Health => IpcResponse::ok(IpcPayload::Health(HealthStatus {
                version: "0.1.0".to_string(),
                pid: 999,
                socket_path: sock_for_server.clone(),
                git_available: true,
                bwrap_available: true,
                ollama_reachable: true,
                active_sessions: 0,
            })),
            IpcRequest::ListSessions => IpcResponse::ok(IpcPayload::Sessions(Vec::new())),
            IpcRequest::InboxList { .. } => IpcResponse::ok(IpcPayload::InboxProposals(Vec::new())),
            IpcRequest::SystemOneStatus => {
                IpcResponse::ok(IpcPayload::SystemOneMetrics(SystemOneMetrics {
                    total_decisions: 4,
                    labeled_examples: 3,
                    accuracy: 1.0,
                    brier_score: 0.05,
                    model_version: 1,
                    last_trained_at: None,
                }))
            }
            IpcRequest::SkillList { .. } => IpcResponse::ok(IpcPayload::Skills(Vec::new())),
            IpcRequest::MemoryStats { .. } => {
                IpcResponse::ok(IpcPayload::MemoryStats(GraphStats {
                    total_nodes: 1,
                    active_nodes: 1,
                    superseded_nodes: 0,
                    total_edges: 0,
                    project_nodes: 0,
                    global_nodes: 1,
                    pending_inbox: 0,
                    vault_path: PathBuf::from("/tmp/vault"),
                }))
            }
            IpcRequest::RemoteStatus => {
                IpcResponse::ok(IpcPayload::RemoteStatus(Box::new(RemoteStatus {
                    server_pubkey_b64: "PK".to_string(),
                    fingerprint_sha256: "FP".to_string(),
                    gateway_bind: None,
                    paired_devices: 0,
                    active_devices: 0,
                    pending_alerts: 0,
                })))
            }
            IpcRequest::RemoteListDevices => IpcResponse::ok(IpcPayload::RemoteDevices(Vec::new())),
            IpcRequest::RemoteListAlerts => IpcResponse::ok(IpcPayload::RemoteAlerts(Vec::new())),
            _ => IpcResponse::err("UNHANDLED", "no manejado"),
        })
        .await;

        let (tx, rx) = mpsc::channel();
        let bridge = DesktopBridge::connect(sock.clone(), tx, None).expect("conectar bridge");
        assert!(bridge.is_connected());
        assert_eq!(bridge.socket_path(), sock.as_path());
        assert!(bridge.send(DesktopCommand::RefreshAll {
            selected_session: None,
            repo_path: None,
        }));

        let mut app = CorvusDesktopApp {
            state: DesktopState::new(sock, DEFAULT_DESKTOP_MODEL),
            bridge: Some(bridge),
            event_rx: Some(rx),
        };

        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while tokio::time::Instant::now() < deadline {
            app.poll_events();
            if app.state.health.is_some()
                && app.state.system1_metrics.is_some()
                && app.state.remote_status.is_some()
                && !app.state.busy
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        assert_eq!(app.state.health.as_ref().map(|h| h.pid), Some(999));
        assert_eq!(
            app.state
                .system1_metrics
                .as_ref()
                .map(|m| m.labeled_examples),
            Some(3)
        );
        assert!(app.state.memory_stats.is_some());
        assert!(app.state.remote_status.is_some());
        assert!(!app.state.busy);

        server.abort();
    }

    #[test]
    fn parse_fanout_candidates_handles_labels_models_and_profiles() {
        let parsed = views::parse_fanout_candidates(
            "fast=gemma4:e4b-it-qat@local-compact, deep=qwen2.5-coder:32b@frontier, fallback",
            DEFAULT_DESKTOP_MODEL,
        );
        assert_eq!(parsed.len(), 3);
        assert_eq!(parsed[0].label, "fast");
        assert_eq!(parsed[0].model, "gemma4:e4b-it-qat");
        assert_eq!(parsed[0].profile, CapabilityProfile::LocalCompact);
        assert_eq!(parsed[1].label, "deep");
        assert_eq!(parsed[1].profile, CapabilityProfile::Frontier);
        assert_eq!(parsed[2].label, "cand-3");
        assert_eq!(parsed[2].model, "fallback");
    }
}
