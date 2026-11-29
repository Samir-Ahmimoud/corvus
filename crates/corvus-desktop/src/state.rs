//! Estado centralizado de la aplicación de escritorio `corvus-desktop`.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result, anyhow, bail};
use chrono::{DateTime, Utc};
use corvus_core::{
    AgentEvent, AgentEventEnvelope, CapabilityProfile, CdpTargetInfo, CheckpointInfo, DagRunReport,
    DesignNodeSnapshot, DiffAnnotation, DiffSummary, ExternalIssue, ExternalProvider, FanOutReport,
    GraphStats, HealthStatus, InboxProposal, InboxProposalStatus, MemoryNodeSummary,
    PairedDeviceInfo, RemoteAlert, RemotePairingTicket, RemoteStatus, SessionId, SessionSummary,
    SkillRecord, SkillStatus, SystemOneMetrics, default_socket_path,
};

use crate::daemon::DaemonBootStatus;
use crate::ipc::DesktopEvent;
use crate::terminal::TerminalManager;
use crate::voice::VoiceDiagnostics;
use crate::workspace::{
    DesktopSettings, EditorLanguage, FileTreeEntry, default_desktop_config_path,
    scan_directory_tree,
};

/// Modelo LLM por defecto para sesiones nuevas.
pub const DEFAULT_DESKTOP_MODEL: &str = "gemma4:e4b-it-qat";

const MAX_EDITOR_FILE_BYTES: u64 = 2 * 1024 * 1024;
const MAX_PREVIEW_FILE_BYTES: u64 = 2 * 1024 * 1024;
const MAX_FILE_TREE_ENTRIES: usize = 500;

const DEFAULT_DAG_TOML: &str = r#"name = "verify-flow"

[[steps]]
id = "check"
kind = "sandbox_command"
command = "cargo"
args = ["check"]
"#;

/// Tipo de contenido renderizado dentro de una pestaña del espacio de trabajo.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TabKind {
    Chat(u64),
    Editor(u64),
    Terminal(u64),
    Preview(u64),
    Diff,
    Inbox,
    Skills,
    Orchestration,
    Memory,
    Integrations,
    Settings,
    Help,
}

/// Modo de renderizado de una pestaña nativa de vista previa (`Markdown`, `HTML`, `URL`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreviewMode {
    Markdown,
    Html,
    Url,
}

/// Documento abierto en una pestaña de vista previa nativa en `--native`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreviewDocument {
    pub id: u64,
    pub title: String,
    pub mode: PreviewMode,
    pub source: String,
    pub content: String,
}

/// Estado local de una pestaña de terminal interactiva en `--native`.
#[derive(Debug, Clone)]
pub struct NativeTerminalTabState {
    pub id: u64,
    pub pty_id: Option<u64>,
    pub title: String,
    pub shell_name: String,
    pub buffer: String,
    pub cursor: u64,
    pub running: bool,
    pub exit_code: Option<u32>,
    pub input_line: String,
}

/// Pestaña dinámica abierta en el panel central de `corvus-desktop`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceTab {
    pub id: u64,
    pub title: String,
    pub closable: bool,
    pub kind: TabKind,
}

/// Rol emisor de un mensaje en la vista conversacional de chat.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChatRoleKind {
    User,
    Assistant,
    Tool,
    System,
}

/// Mensaje individual reconstruido o enviado dentro de un documento de chat.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatMessage {
    pub role: ChatRoleKind,
    pub content: String,
    pub meta: Option<String>,
    pub timestamp: DateTime<Utc>,
}

/// Documento de conversación multi-chat potencialmente enlazado a una sesión de `corvusd`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatDocument {
    pub id: u64,
    pub title: String,
    pub session_id: Option<SessionId>,
    pub messages: Vec<ChatMessage>,
    pub composer: String,
}

/// Documento abierto en el editor embebido con control de cambios pendientes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditorDocument {
    pub id: u64,
    pub path: Option<PathBuf>,
    pub title: String,
    pub content: String,
    pub saved_content: String,
    pub language: EditorLanguage,
}

impl EditorDocument {
    /// Indica si el contenido actual difiere de la última copia guardada en disco.
    #[must_use]
    pub fn is_dirty(&self) -> bool {
        self.content != self.saved_content
    }
}

/// Sección activa en la barra lateral izquierda.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SidebarSection {
    #[default]
    Sessions,
    Files,
}

/// Formulario para crear e inicializar un nuevo workspace local.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewWorkspaceForm {
    pub parent_dir: String,
    pub name: String,
    pub init_git: bool,
    pub write_policy: bool,
}

impl Default for NewWorkspaceForm {
    fn default() -> Self {
        Self {
            parent_dir: String::new(),
            name: String::new(),
            init_git: true,
            write_policy: true,
        }
    }
}

/// Diálogo modal activo dentro de la interfaz de escritorio.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum ModalDialog {
    #[default]
    None,
    NewWorkspace(NewWorkspaceForm),
    OpenPath {
        is_dir: bool,
        value: String,
    },
    SaveAs {
        editor_id: u64,
        value: String,
    },
}

/// Estado completo de datos, pestañas, editor, voz y formularios de `corvus-desktop`.
#[derive(Debug, Clone)]
pub struct DesktopState {
    pub socket_path: PathBuf,
    pub settings: DesktopSettings,
    pub config_path: PathBuf,
    pub style_dirty: bool,
    pub fonts_dirty: bool,
    pub auto_start_daemon: bool,
    pub last_daemon_pid: Option<u32>,

    pub tabs: Vec<WorkspaceTab>,
    pub active_tab_id: u64,
    next_tab_id: u64,
    next_doc_id: u64,
    pub chats: Vec<ChatDocument>,
    pub editors: Vec<EditorDocument>,
    pub terminal_manager: Arc<TerminalManager>,
    pub terminal_tabs: Vec<NativeTerminalTabState>,
    pub previews: Vec<PreviewDocument>,

    pub workspace_root: PathBuf,
    pub file_tree: Vec<FileTreeEntry>,
    pub expanded_dirs: HashSet<PathBuf>,
    pub sidebar_section: SidebarSection,
    pub modal: ModalDialog,

    pub voice_recording: bool,
    pub voice_speaking: bool,
    pub voice_diagnostics: Option<VoiceDiagnostics>,
    pub last_assistant_reply: Option<String>,
    pub pending_voice_send_chat: Option<u64>,

    pub health: Option<HealthStatus>,
    pub sessions: Vec<SessionSummary>,
    pub selected_session: Option<SessionId>,
    pub events: Vec<AgentEventEnvelope>,
    pub diff: Option<DiffSummary>,
    pub diff_annotations: Vec<DiffAnnotation>,
    pub checkpoints: Vec<CheckpointInfo>,
    pub inbox_proposals: Vec<InboxProposal>,
    pub selected_proposal: usize,
    pub system1_metrics: Option<SystemOneMetrics>,
    pub skills: Vec<SkillRecord>,
    pub memory_nodes: Vec<MemoryNodeSummary>,
    pub memory_stats: Option<GraphStats>,
    pub fanout_report: Option<FanOutReport>,
    pub dag_report: Option<DagRunReport>,
    pub cdp_targets: Vec<CdpTargetInfo>,
    pub design_snapshot: Option<DesignNodeSnapshot>,
    pub design_prompt_response: Option<String>,
    pub external_issues: Vec<ExternalIssue>,
    pub remote_status: Option<RemoteStatus>,
    pub remote_devices: Vec<PairedDeviceInfo>,
    pub remote_alerts: Vec<RemoteAlert>,
    pub pairing_ticket: Option<RemotePairingTicket>,

    pub new_session_repo: String,
    pub new_session_model: String,
    pub new_session_profile: CapabilityProfile,
    pub prompt_input: String,
    pub diff_ann_file: String,
    pub diff_ann_line: String,
    pub diff_ann_comment: String,
    pub dag_toml_input: String,
    pub fanout_prompt: String,
    pub fanout_candidates_csv: String,
    pub memory_query_input: String,
    pub cdp_http_url: String,
    pub cdp_ws_url: String,
    pub cdp_selector: String,
    pub cdp_instruction: String,
    pub connector_provider: ExternalProvider,
    pub connector_target: String,
    pub connector_secret: String,
    pub connector_api_base: String,
    pub status_line: String,
    pub busy: bool,
}

impl Default for DesktopState {
    fn default() -> Self {
        Self::new(default_socket_path(), DEFAULT_DESKTOP_MODEL)
    }
}

impl DesktopState {
    /// Crea un estado inicial con ruta de socket, modelo por defecto y ajustes predeterminados.
    #[must_use]
    pub fn new(socket_path: PathBuf, default_model: impl Into<String>) -> Self {
        let model = default_model.into();
        let mut settings = DesktopSettings::default();
        if !model.trim().is_empty() {
            settings.default_model = model.clone();
        }
        Self::new_with_settings(socket_path, model, settings, default_desktop_config_path())
    }

    /// Crea un estado inicial cargando preferencias persistidas, pestañas iniciales y árbol de workspace.
    #[must_use]
    pub fn new_with_settings(
        socket_path: PathBuf,
        default_model: impl Into<String>,
        settings: DesktopSettings,
        config_path: PathBuf,
    ) -> Self {
        let model_arg = default_model.into();
        let model = if model_arg.trim().is_empty() {
            if settings.default_model.trim().is_empty() {
                DEFAULT_DESKTOP_MODEL.to_string()
            } else {
                settings.default_model.clone()
            }
        } else {
            model_arg
        };

        let workspace_root = settings
            .last_workspace
            .as_ref()
            .filter(|path| path.is_dir())
            .cloned()
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
        let default_repo = workspace_root.display().to_string();
        let default_candidates = format!("compact={model}@local-compact");
        let auto_start_daemon = settings.auto_start_daemon;

        let initial_tabs = vec![
            WorkspaceTab {
                id: 1,
                title: "Chat 1".to_string(),
                closable: false,
                kind: TabKind::Chat(1),
            },
            WorkspaceTab {
                id: 2,
                title: "Diff".to_string(),
                closable: true,
                kind: TabKind::Diff,
            },
            WorkspaceTab {
                id: 3,
                title: "Inbox".to_string(),
                closable: true,
                kind: TabKind::Inbox,
            },
        ];

        let initial_chats = vec![ChatDocument {
            id: 1,
            title: "Chat 1".to_string(),
            session_id: None,
            messages: Vec::new(),
            composer: String::new(),
        }];

        let mut state = Self {
            socket_path,
            settings,
            config_path,
            style_dirty: true,
            fonts_dirty: true,
            auto_start_daemon,
            last_daemon_pid: None,
            tabs: initial_tabs,
            active_tab_id: 1,
            next_tab_id: 4,
            next_doc_id: 2,
            chats: initial_chats,
            editors: Vec::new(),
            terminal_manager: Arc::new(TerminalManager::new()),
            terminal_tabs: Vec::new(),
            previews: Vec::new(),
            workspace_root,
            file_tree: Vec::new(),
            expanded_dirs: HashSet::new(),
            sidebar_section: SidebarSection::default(),
            modal: ModalDialog::None,
            voice_recording: false,
            voice_speaking: false,
            voice_diagnostics: None,
            last_assistant_reply: None,
            pending_voice_send_chat: None,
            health: None,
            sessions: Vec::new(),
            selected_session: None,
            events: Vec::new(),
            diff: None,
            diff_annotations: Vec::new(),
            checkpoints: Vec::new(),
            inbox_proposals: Vec::new(),
            selected_proposal: 0,
            system1_metrics: None,
            skills: Vec::new(),
            memory_nodes: Vec::new(),
            memory_stats: None,
            fanout_report: None,
            dag_report: None,
            cdp_targets: Vec::new(),
            design_snapshot: None,
            design_prompt_response: None,
            external_issues: Vec::new(),
            remote_status: None,
            remote_devices: Vec::new(),
            remote_alerts: Vec::new(),
            pairing_ticket: None,
            new_session_repo: default_repo,
            new_session_model: model,
            new_session_profile: CapabilityProfile::LocalCompact,
            prompt_input: String::new(),
            diff_ann_file: String::new(),
            diff_ann_line: "1".to_string(),
            diff_ann_comment: String::new(),
            dag_toml_input: DEFAULT_DAG_TOML.to_string(),
            fanout_prompt: String::new(),
            fanout_candidates_csv: default_candidates,
            memory_query_input: String::new(),
            cdp_http_url: "http://127.0.0.1:9222".to_string(),
            cdp_ws_url: String::new(),
            cdp_selector: "body".to_string(),
            cdp_instruction: String::new(),
            connector_provider: ExternalProvider::GitHub,
            connector_target: String::new(),
            connector_secret: "GITHUB_TOKEN".to_string(),
            connector_api_base: String::new(),
            status_line: "Listo".to_string(),
            busy: false,
        };

        if state.workspace_root.is_dir() {
            state.refresh_file_tree();
        }
        state
    }

    /// Devuelve la pestaña actualmente activa.
    #[must_use]
    pub fn active_tab(&self) -> Option<&WorkspaceTab> {
        self.tabs.iter().find(|t| t.id == self.active_tab_id)
    }

    /// Devuelve el [`TabKind`] de la pestaña activa.
    #[must_use]
    pub fn active_tab_kind(&self) -> Option<TabKind> {
        self.active_tab().map(|t| t.kind)
    }

    /// Activa la pestaña con identificador `tab_id` si existe.
    pub fn select_tab(&mut self, tab_id: u64) {
        if self.tabs.iter().any(|t| t.id == tab_id) {
            self.active_tab_id = tab_id;
        }
    }

    /// Enfoca una pestaña única existente por `kind` o la crea si aún no está abierta.
    pub fn open_or_focus_singleton_tab(&mut self, kind: TabKind, title: &str) -> u64 {
        if let Some(existing) = self.tabs.iter().find(|t| t.kind == kind) {
            let id = existing.id;
            self.active_tab_id = id;
            return id;
        }

        let id = self.next_tab_id;
        self.next_tab_id += 1;
        self.tabs.push(WorkspaceTab {
            id,
            title: title.to_string(),
            closable: true,
            kind,
        });
        self.active_tab_id = id;
        id
    }

    /// Abre una nueva pestaña de conversación de chat independiente y la enfoca.
    pub fn new_chat_tab(&mut self) -> u64 {
        let doc_id = self.next_doc_id;
        self.next_doc_id += 1;
        let title = format!("Chat {doc_id}");
        self.chats.push(ChatDocument {
            id: doc_id,
            title: title.clone(),
            session_id: None,
            messages: Vec::new(),
            composer: String::new(),
        });

        let tab_id = self.next_tab_id;
        self.next_tab_id += 1;
        self.tabs.push(WorkspaceTab {
            id: tab_id,
            title,
            closable: true,
            kind: TabKind::Chat(doc_id),
        });
        self.active_tab_id = tab_id;
        tab_id
    }

    /// Abre una nueva pestaña de editor de texto vacía y la enfoca.
    pub fn new_editor_tab(&mut self) -> u64 {
        let doc_id = self.next_doc_id;
        self.next_doc_id += 1;
        let title = format!("Sin título {doc_id}");
        self.editors.push(EditorDocument {
            id: doc_id,
            path: None,
            title: title.clone(),
            content: String::new(),
            saved_content: String::new(),
            language: EditorLanguage::Plain,
        });

        let tab_id = self.next_tab_id;
        self.next_tab_id += 1;
        self.tabs.push(WorkspaceTab {
            id: tab_id,
            title,
            closable: true,
            kind: TabKind::Editor(doc_id),
        });
        self.active_tab_id = tab_id;
        tab_id
    }

    /// Abre una nueva pestaña interactiva de terminal (`bash` o `PowerShell`) y la enfoca.
    pub fn new_terminal_tab(&mut self) -> u64 {
        let doc_id = self.next_doc_id;
        self.next_doc_id += 1;
        let spawned = self
            .terminal_manager
            .spawn(self.workspace_root.clone(), 100, 28);
        let (pty_id, shell_name, running, exit_code, buffer, title) = match spawned {
            Ok(summary) => (
                Some(summary.id),
                summary.shell_name.clone(),
                summary.running,
                summary.exit_code,
                String::new(),
                summary.title,
            ),
            Err(err) => (
                None,
                "shell".to_string(),
                false,
                None,
                format!("No se pudo iniciar la terminal PTY: {err:#}"),
                format!("Terminal {doc_id}"),
            ),
        };
        self.terminal_tabs.push(NativeTerminalTabState {
            id: doc_id,
            pty_id,
            title: title.clone(),
            shell_name,
            buffer,
            cursor: 0,
            running,
            exit_code,
            input_line: String::new(),
        });
        let tab_id = self.next_tab_id;
        self.next_tab_id += 1;
        self.tabs.push(WorkspaceTab {
            id: tab_id,
            title,
            closable: true,
            kind: TabKind::Terminal(doc_id),
        });
        self.active_tab_id = tab_id;
        tab_id
    }

    /// Abre un archivo Markdown o HTML en una pestaña de vista previa nativa (`--native`).
    pub fn open_preview_file(&mut self, path: PathBuf, mode: PreviewMode) -> Result<u64> {
        let metadata = std::fs::metadata(&path)
            .with_context(|| format!("No se pudo leer '{}' para vista previa", path.display()))?;
        if metadata.len() > MAX_PREVIEW_FILE_BYTES {
            bail!(
                "El archivo '{}' supera el límite de {} bytes para vista previa",
                path.display(),
                MAX_PREVIEW_FILE_BYTES
            );
        }
        let content = std::fs::read_to_string(&path)
            .with_context(|| format!("No se pudo leer '{}' para vista previa", path.display()))?;
        let doc_id = self.next_doc_id;
        self.next_doc_id += 1;
        let title = format!("Vista: {}", file_title_from_path(&path));
        self.previews.push(PreviewDocument {
            id: doc_id,
            title: title.clone(),
            mode,
            source: path.display().to_string(),
            content,
        });
        let tab_id = self.next_tab_id;
        self.next_tab_id += 1;
        self.tabs.push(WorkspaceTab {
            id: tab_id,
            title,
            closable: true,
            kind: TabKind::Preview(doc_id),
        });
        self.active_tab_id = tab_id;
        Ok(tab_id)
    }

    /// Abre una pestaña de vista previa para una URL `http://` / `https://`.
    pub fn open_url_preview_tab(&mut self, url: String) -> u64 {
        let doc_id = self.next_doc_id;
        self.next_doc_id += 1;
        let title = if url.trim().is_empty() {
            "Navegador Web".to_string()
        } else {
            url.clone()
        };
        self.previews.push(PreviewDocument {
            id: doc_id,
            title: title.clone(),
            mode: PreviewMode::Url,
            source: url,
            content: String::new(),
        });
        let tab_id = self.next_tab_id;
        self.next_tab_id += 1;
        self.tabs.push(WorkspaceTab {
            id: tab_id,
            title,
            closable: true,
            kind: TabKind::Preview(doc_id),
        });
        self.active_tab_id = tab_id;
        tab_id
    }

    /// Abre un archivo de texto (hasta 2 MiB) en el editor o enfoca su pestaña si ya está abierto.
    pub fn open_file_in_editor(&mut self, path: PathBuf) -> Result<u64> {
        let canonical_target = std::fs::canonicalize(&path).ok();
        if let Some(existing) = self.editors.iter().find(|doc| {
            doc.path.as_ref().is_some_and(|existing_path| {
                *existing_path == path
                    || (canonical_target.is_some()
                        && std::fs::canonicalize(existing_path).ok() == canonical_target)
            })
        }) {
            let editor_id = existing.id;
            let title = existing.title.clone();
            if let Some(tab) = self
                .tabs
                .iter()
                .find(|t| t.kind == TabKind::Editor(editor_id))
            {
                let tab_id = tab.id;
                self.active_tab_id = tab_id;
                return Ok(tab_id);
            }
            let tab_id = self.next_tab_id;
            self.next_tab_id += 1;
            self.tabs.push(WorkspaceTab {
                id: tab_id,
                title,
                closable: true,
                kind: TabKind::Editor(editor_id),
            });
            self.active_tab_id = tab_id;
            return Ok(tab_id);
        }

        let metadata = std::fs::metadata(&path)
            .with_context(|| format!("No se pudo inspeccionar el archivo {}", path.display()))?;
        if !metadata.is_file() {
            bail!(
                "La ruta seleccionada no es un archivo regular: {}",
                path.display()
            );
        }
        if metadata.len() > MAX_EDITOR_FILE_BYTES {
            bail!(
                "El archivo {} ({} bytes) supera el límite de 2 MiB permitido por el editor.",
                path.display(),
                metadata.len()
            );
        }

        let content = std::fs::read_to_string(&path).with_context(|| {
            format!(
                "No se pudo leer '{}' como texto UTF-8 válido",
                path.display()
            )
        })?;
        let language = EditorLanguage::from_path(&path);
        let title = file_title_from_path(&path);

        let doc_id = self.next_doc_id;
        self.next_doc_id += 1;
        self.editors.push(EditorDocument {
            id: doc_id,
            path: Some(path.clone()),
            title: title.clone(),
            content: content.clone(),
            saved_content: content,
            language,
        });

        let tab_id = self.next_tab_id;
        self.next_tab_id += 1;
        self.tabs.push(WorkspaceTab {
            id: tab_id,
            title,
            closable: true,
            kind: TabKind::Editor(doc_id),
        });
        self.active_tab_id = tab_id;
        self.status_line = format!("Abierto {}", path.display());
        Ok(tab_id)
    }

    /// Guarda el contenido de un documento de editor en disco y actualiza su ruta y título.
    pub fn save_editor_tab(&mut self, editor_id: u64, save_as: Option<PathBuf>) -> Result<PathBuf> {
        let doc_idx = self
            .editors
            .iter()
            .position(|doc| doc.id == editor_id)
            .ok_or_else(|| anyhow!("No existe el documento de editor #{editor_id}"))?;

        let target_path = save_as
            .or_else(|| self.editors[doc_idx].path.clone())
            .ok_or_else(|| {
                anyhow!(
                    "El documento '{}' no tiene ruta asignada; usa 'Guardar como'.",
                    self.editors[doc_idx].title
                )
            })?;

        if let Some(parent) = target_path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent).with_context(|| {
                format!("No se pudo crear el directorio padre {}", parent.display())
            })?;
        }

        std::fs::write(&target_path, &self.editors[doc_idx].content)
            .with_context(|| format!("No se pudo guardar {}", target_path.display()))?;

        let new_title = file_title_from_path(&target_path);
        let language = EditorLanguage::from_path(&target_path);

        {
            let doc = &mut self.editors[doc_idx];
            doc.saved_content = doc.content.clone();
            doc.path = Some(target_path.clone());
            doc.language = language;
            doc.title = new_title.clone();
        }

        if let Some(tab) = self
            .tabs
            .iter_mut()
            .find(|t| t.kind == TabKind::Editor(editor_id))
        {
            tab.title = new_title;
        }

        if target_path.starts_with(&self.workspace_root) {
            self.refresh_file_tree();
        }

        self.status_line = format!("Guardado {}", target_path.display());
        Ok(target_path)
    }

    /// Cierra la pestaña `tab_id` si es cerrable, limpia su documento asociado y reajusta el foco.
    pub fn close_tab(&mut self, tab_id: u64) {
        let Some(idx) = self.tabs.iter().position(|t| t.id == tab_id) else {
            return;
        };
        if !self.tabs[idx].closable {
            return;
        }

        let removed = self.tabs.remove(idx);
        match removed.kind {
            TabKind::Chat(chat_id) => {
                self.chats.retain(|c| c.id != chat_id);
                if self.pending_voice_send_chat == Some(chat_id) {
                    self.pending_voice_send_chat = None;
                }
            }
            TabKind::Editor(editor_id) => {
                self.editors.retain(|e| e.id != editor_id);
            }
            TabKind::Terminal(term_id) => {
                if let Some(pos) = self.terminal_tabs.iter().position(|t| t.id == term_id) {
                    let removed_term = self.terminal_tabs.remove(pos);
                    if let Some(pty_id) = removed_term.pty_id
                        && let Err(err) = self.terminal_manager.close(pty_id)
                    {
                        tracing::warn!(
                            pty_id,
                            "No se pudo cerrar el PTY al cerrar la pestaña: {err:#}"
                        );
                    }
                }
            }
            TabKind::Preview(preview_id) => {
                self.previews.retain(|p| p.id != preview_id);
            }
            TabKind::Diff
            | TabKind::Inbox
            | TabKind::Skills
            | TabKind::Orchestration
            | TabKind::Memory
            | TabKind::Integrations
            | TabKind::Settings
            | TabKind::Help => {}
        }

        if self.active_tab_id == tab_id
            && let Some(next_tab) = self
                .tabs
                .get(idx)
                .or_else(|| idx.checked_sub(1).and_then(|prev| self.tabs.get(prev)))
                .or_else(|| self.tabs.first())
        {
            self.active_tab_id = next_tab.id;
        }
    }

    /// Cambia la raíz del workspace activo, actualiza preferencias y recarga el árbol de archivos.
    pub fn set_workspace_root(&mut self, root: PathBuf) {
        self.workspace_root = root.clone();
        self.new_session_repo = root.display().to_string();
        self.settings.last_workspace = Some(root);
        self.expanded_dirs.clear();
        self.refresh_file_tree();
    }

    /// Alterna el estado expandido de un directorio en el explorador lateral y refresca el árbol.
    pub fn toggle_dir_expanded(&mut self, dir: PathBuf) {
        if !self.expanded_dirs.remove(&dir) {
            self.expanded_dirs.insert(dir);
        }
        self.refresh_file_tree();
    }

    /// Reescanea `workspace_root` respetando `expanded_dirs` para poblar `file_tree`.
    pub fn refresh_file_tree(&mut self) {
        match scan_directory_tree(
            &self.workspace_root,
            &self.expanded_dirs,
            MAX_FILE_TREE_ENTRIES,
        ) {
            Ok(entries) => {
                self.file_tree = entries;
            }
            Err(err) => {
                self.file_tree.clear();
                self.status_line = format!("Error: {err}");
            }
        }
    }

    /// Devuelve el ID del [`ChatDocument`] si la pestaña activa es un chat.
    #[must_use]
    pub fn active_chat_id(&self) -> Option<u64> {
        match self.active_tab_kind() {
            Some(TabKind::Chat(chat_id)) => Some(chat_id),
            _ => None,
        }
    }

    /// Devuelve una referencia mutable al [`ChatDocument`] de la pestaña activa si aplica.
    pub fn active_chat_mut(&mut self) -> Option<&mut ChatDocument> {
        let chat_id = self.active_chat_id()?;
        self.chats.iter_mut().find(|c| c.id == chat_id)
    }

    /// Reconstruye los mensajes de los chats enlazados a `session_id` a partir de `self.events`.
    pub fn sync_chat_from_session_events(&mut self, session_id: SessionId) {
        let session_events: Vec<&AgentEventEnvelope> = self
            .events
            .iter()
            .filter(|env| env.session_id == session_id)
            .collect();

        if session_events.is_empty() && self.selected_session != Some(session_id) {
            return;
        }

        let mut rebuilt = Vec::new();
        for env in session_events {
            match &env.event {
                AgentEvent::PromptSubmitted { prompt } => {
                    rebuilt.push(ChatMessage {
                        role: ChatRoleKind::User,
                        content: prompt.clone(),
                        meta: None,
                        timestamp: env.timestamp,
                    });
                }
                AgentEvent::AgentThinking { iteration, content } => {
                    rebuilt.push(ChatMessage {
                        role: ChatRoleKind::System,
                        content: format!("Pensamiento #{iteration}: {content}"),
                        meta: Some("pensamiento".to_string()),
                        timestamp: env.timestamp,
                    });
                }
                AgentEvent::AssistantMessage {
                    content,
                    tokens_used,
                } => {
                    rebuilt.push(ChatMessage {
                        role: ChatRoleKind::Assistant,
                        content: content.clone(),
                        meta: Some(format!("{tokens_used} tok")),
                        timestamp: env.timestamp,
                    });
                }
                AgentEvent::ToolCallRequested {
                    tool_name,
                    arguments_preview,
                } => {
                    rebuilt.push(ChatMessage {
                        role: ChatRoleKind::Tool,
                        content: format!("{tool_name}({arguments_preview})"),
                        meta: Some("solicitada".to_string()),
                        timestamp: env.timestamp,
                    });
                }
                AgentEvent::ToolCallCompleted {
                    tool_name,
                    success,
                    output_preview,
                } => {
                    let status = if *success { "ok" } else { "error" };
                    rebuilt.push(ChatMessage {
                        role: ChatRoleKind::Tool,
                        content: format!("{tool_name}: {output_preview}"),
                        meta: Some(status.to_string()),
                        timestamp: env.timestamp,
                    });
                }
                AgentEvent::ToolCallBlocked { tool_name, reason } => {
                    rebuilt.push(ChatMessage {
                        role: ChatRoleKind::Tool,
                        content: format!("{tool_name}: {reason}"),
                        meta: Some("bloqueada".to_string()),
                        timestamp: env.timestamp,
                    });
                }
                AgentEvent::ErrorOccurred { message } => {
                    rebuilt.push(ChatMessage {
                        role: ChatRoleKind::System,
                        content: message.clone(),
                        meta: Some("error".to_string()),
                        timestamp: env.timestamp,
                    });
                }
                AgentEvent::CircuitBreakerTriggered { reason } => {
                    rebuilt.push(ChatMessage {
                        role: ChatRoleKind::System,
                        content: format!("Circuit breaker activado: {reason}"),
                        meta: Some("breaker".to_string()),
                        timestamp: env.timestamp,
                    });
                }
                _ => {}
            }
        }

        let new_assistant_count = rebuilt
            .iter()
            .filter(|m| m.role == ChatRoleKind::Assistant)
            .count();
        let latest_reply = rebuilt
            .iter()
            .rev()
            .find(|m| m.role == ChatRoleKind::Assistant)
            .map(|m| m.content.clone());

        let mut has_new_assistant_reply = false;
        for chat in self
            .chats
            .iter_mut()
            .filter(|c| c.session_id == Some(session_id))
        {
            let prev_assistant_count = chat
                .messages
                .iter()
                .filter(|m| m.role == ChatRoleKind::Assistant)
                .count();
            let prev_last_reply = chat
                .messages
                .iter()
                .rev()
                .find(|m| m.role == ChatRoleKind::Assistant)
                .map(|m| m.content.as_str());

            if let Some(ref reply) = latest_reply
                && (new_assistant_count > prev_assistant_count
                    || prev_last_reply != Some(reply.as_str()))
            {
                has_new_assistant_reply = true;
            }
            chat.messages = rebuilt.clone();
        }

        if has_new_assistant_reply && let Some(reply) = latest_reply {
            self.last_assistant_reply = Some(reply);
        }
    }

    /// Aplica un [`DesktopEvent`] recibido desde el puente IPC sobre el estado de la UI.
    pub fn apply_event(&mut self, ev: DesktopEvent) {
        match ev {
            DesktopEvent::StatusMessage(msg) => {
                self.status_line = msg;
            }
            DesktopEvent::Busy(busy) => {
                self.busy = busy;
            }
            DesktopEvent::DaemonBooted(status) => match status {
                DaemonBootStatus::AlreadyRunning => {
                    self.status_line = "corvusd ya estaba activo".to_string();
                }
                DaemonBootStatus::AutoStarted { pid } => {
                    self.last_daemon_pid = Some(pid);
                    self.status_line = format!("corvusd iniciado automáticamente (PID {pid})");
                }
            },
            DesktopEvent::Health(health) => {
                self.last_daemon_pid = Some(health.pid);
                self.health = Some(health);
            }
            DesktopEvent::HealthCleared => {
                self.health = None;
                self.last_daemon_pid = None;
            }
            DesktopEvent::Sessions(sessions) => {
                self.sessions = sessions;
                if let Some(current) = self.selected_session
                    && !self.sessions.iter().any(|s| s.session_id == current)
                {
                    self.selected_session = None;
                }
                if self.selected_session.is_none() {
                    self.selected_session = self.sessions.first().map(|s| s.session_id);
                }
                if self.selected_session.is_none() {
                    self.events.clear();
                    self.diff = None;
                    self.diff_annotations.clear();
                    self.checkpoints.clear();
                }
            }
            DesktopEvent::SessionCreated(summary) => {
                let id = summary.session_id;
                if let Some(existing) = self.sessions.iter_mut().find(|s| s.session_id == id) {
                    *existing = summary;
                } else {
                    self.sessions.insert(0, summary);
                }
                self.select_session(id);
            }
            DesktopEvent::ChatBoundToSession {
                chat_id,
                session_id,
            } => {
                if let Some(chat) = self.chats.iter_mut().find(|c| c.id == chat_id) {
                    chat.session_id = Some(session_id);
                }
                self.select_session(session_id);
                self.sync_chat_from_session_events(session_id);
            }
            DesktopEvent::ChatPromptFinished { chat_id, response } => {
                if !response.trim().is_empty() {
                    self.last_assistant_reply = Some(response.clone());
                    if let Some(chat) = self.chats.iter_mut().find(|c| c.id == chat_id) {
                        let already_present = chat.messages.last().is_some_and(|m| {
                            m.role == ChatRoleKind::Assistant && m.content == response
                        });
                        if !already_present {
                            chat.messages.push(ChatMessage {
                                role: ChatRoleKind::Assistant,
                                content: response,
                                meta: None,
                                timestamp: Utc::now(),
                            });
                        }
                    }
                }
            }
            DesktopEvent::SessionDetails {
                session_id,
                events,
                diff,
                annotations,
                checkpoints,
            } => {
                if self.selected_session.is_none() || self.selected_session == Some(session_id) {
                    self.selected_session = Some(session_id);
                    self.events = events;
                    self.diff = Some(diff);
                    self.diff_annotations = annotations;
                    self.checkpoints = checkpoints;
                    self.sync_chat_from_session_events(session_id);
                }
            }
            DesktopEvent::FilePicked(path) => {
                if let Err(err) = self.open_file_in_editor(path) {
                    self.status_line = format!("Error: {err}");
                }
            }
            DesktopEvent::FolderPicked(path) => {
                if let ModalDialog::NewWorkspace(ref mut form) = self.modal {
                    form.parent_dir = path.display().to_string();
                } else {
                    self.modal = ModalDialog::None;
                    self.set_workspace_root(path.clone());
                    self.status_line = format!("Workspace abierto: {}", path.display());
                }
            }
            DesktopEvent::SaveFilePicked { editor_id, path } => {
                if let Err(err) = self.save_editor_tab(editor_id, Some(path)) {
                    self.status_line = format!("Error: {err}");
                }
            }
            DesktopEvent::OpenPathModalRequested { is_dir, reason } => {
                let value = if is_dir {
                    self.workspace_root.display().to_string()
                } else {
                    String::new()
                };
                self.modal = ModalDialog::OpenPath { is_dir, value };
                self.status_line = reason;
            }
            DesktopEvent::VoiceDiagnosticsReady(diag) => {
                self.voice_diagnostics = Some(diag);
            }
            DesktopEvent::VoiceRecordingChanged(recording) => {
                self.voice_recording = recording;
            }
            DesktopEvent::VoiceTranscribed { text, auto_send } => {
                self.apply_voice_transcription(&text, auto_send);
            }
            DesktopEvent::VoiceSpeakingChanged(speaking) => {
                self.voice_speaking = speaking;
            }
            DesktopEvent::InboxAndSystem1 { proposals, metrics } => {
                self.inbox_proposals = proposals;
                self.clamp_selected_proposal();
                if let Some(m) = metrics {
                    self.system1_metrics = Some(m);
                }
            }
            DesktopEvent::Skills(skills) => {
                self.skills = skills;
            }
            DesktopEvent::MemoryQueryResult { nodes, stats } => {
                self.memory_nodes = nodes;
                if let Some(s) = stats {
                    self.memory_stats = Some(s);
                }
            }
            DesktopEvent::MemoryStats(stats) => {
                self.memory_stats = Some(stats);
            }
            DesktopEvent::FanOutCompleted(report) => {
                self.fanout_report = Some(report);
            }
            DesktopEvent::DagCompleted(report) => {
                self.dag_report = Some(report);
            }
            DesktopEvent::DesignTargets(targets) => {
                if self.cdp_ws_url.trim().is_empty()
                    && let Some(ws) = targets
                        .iter()
                        .find_map(|t| t.websocket_debugger_url.as_ref())
                {
                    self.cdp_ws_url = ws.clone();
                }
                self.cdp_targets = targets;
            }
            DesktopEvent::DesignSnapshot {
                snapshot,
                prompt_response,
            } => {
                self.design_snapshot = Some(snapshot);
                self.design_prompt_response = prompt_response;
            }
            DesktopEvent::ExternalIssues(issues) => {
                self.external_issues = issues;
            }
            DesktopEvent::RemoteSnapshot {
                status,
                devices,
                alerts,
            } => {
                self.remote_status = Some(status);
                self.remote_devices = devices;
                self.remote_alerts = alerts;
            }
            DesktopEvent::PairingTicket(ticket) => {
                self.pairing_ticket = Some(ticket);
            }
            DesktopEvent::Error(err) => {
                self.status_line = format!("Error: {err}");
                self.busy = false;
            }
        }
    }

    fn apply_voice_transcription(&mut self, text: &str, auto_send: bool) {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            self.pending_voice_send_chat = None;
            self.status_line = "Transcripción de voz vacía".to_string();
            return;
        }

        let active_chat = self.active_chat_id();
        let target_chat_id = active_chat.or_else(|| self.chats.first().map(|c| c.id));
        let Some(chat_id) = target_chat_id else {
            self.pending_voice_send_chat = None;
            self.status_line = format!("Voz transcrita: {trimmed}");
            return;
        };

        if let Some(chat) = self.chats.iter_mut().find(|c| c.id == chat_id) {
            if chat.composer.trim().is_empty() {
                chat.composer = trimmed.to_string();
            } else {
                if !chat.composer.ends_with(char::is_whitespace) {
                    chat.composer.push(' ');
                }
                chat.composer.push_str(trimmed);
            }

            if active_chat == Some(chat_id) {
                self.status_line =
                    format!("Voz transcrita ({} caracteres)", trimmed.chars().count());
            } else {
                self.status_line = format!("Voz transcrita en '{}': {trimmed}", chat.title);
            }
        }

        self.pending_voice_send_chat = if auto_send { Some(chat_id) } else { None };
    }

    /// Selecciona una sesión activa y limpia detalles previos si cambia de ID.
    pub fn select_session(&mut self, session_id: SessionId) {
        if self.selected_session != Some(session_id) {
            self.selected_session = Some(session_id);
            self.events.clear();
            self.diff = None;
            self.diff_annotations.clear();
            self.checkpoints.clear();
        }
    }

    /// Devuelve el resumen de la sesión seleccionada actualmente.
    #[must_use]
    pub fn current_session(&self) -> Option<&SessionSummary> {
        let id = self.selected_session?;
        self.sessions.iter().find(|s| s.session_id == id)
    }

    /// Devuelve la ruta del repositorio activo (sesión seleccionada o campo de formulario).
    #[must_use]
    pub fn active_repo_path(&self) -> Option<PathBuf> {
        if let Some(session) = self.current_session() {
            return Some(session.repo_path.clone());
        }
        let trimmed = self.new_session_repo.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(PathBuf::from(trimmed))
        }
    }

    /// Modelo mostrado en la barra superior (el de la sesión activa o el modelo por defecto).
    #[must_use]
    pub fn active_model_label(&self) -> &str {
        self.current_session()
            .map_or(self.new_session_model.as_str(), |s| s.model.as_str())
    }

    /// Número de propuestas pendientes en el Inbox.
    #[must_use]
    pub fn pending_inbox_count(&self) -> usize {
        self.inbox_proposals
            .iter()
            .filter(|p| p.status == InboxProposalStatus::Pending)
            .count()
    }

    /// Número de skills en cuarentena pendientes de auditoría o decisión.
    #[must_use]
    pub fn quarantined_skills_count(&self) -> usize {
        self.skills
            .iter()
            .filter(|s| s.status == SkillStatus::Quarantined)
            .count()
    }

    /// Contador efectivo de alertas remotas E2EE.
    #[must_use]
    pub fn remote_alerts_count(&self) -> usize {
        self.remote_status
            .as_ref()
            .map_or(self.remote_alerts.len(), |s| {
                s.pending_alerts.max(self.remote_alerts.len())
            })
    }

    /// Propuesta del Inbox seleccionada actualmente o primera pendiente disponible.
    #[must_use]
    pub fn target_pending_proposal(&self) -> Option<&InboxProposal> {
        if let Some(prop) = self.inbox_proposals.get(self.selected_proposal)
            && prop.status == InboxProposalStatus::Pending
        {
            return Some(prop);
        }
        self.inbox_proposals
            .iter()
            .find(|p| p.status == InboxProposalStatus::Pending)
    }

    fn clamp_selected_proposal(&mut self) {
        if self.inbox_proposals.is_empty() {
            self.selected_proposal = 0;
        } else if self.selected_proposal >= self.inbox_proposals.len() {
            self.selected_proposal = self.inbox_proposals.len() - 1;
        }
    }
}

fn file_title_from_path(path: &std::path::Path) -> String {
    path.file_name()
        .and_then(|name| name.to_str())
        .map(str::to_string)
        .unwrap_or_else(|| path.display().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use corvus_core::DiffSummary;

    #[test]
    fn new_with_settings_initializes_tabs_chats_and_workspace_tree() {
        let tmp = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir_all(tmp.path().join("src")).expect("mkdir src");
        std::fs::write(tmp.path().join("src/lib.rs"), "pub fn ok() {}\n").expect("write lib.rs");

        let settings = DesktopSettings {
            last_workspace: Some(tmp.path().to_path_buf()),
            auto_start_daemon: false,
            ..DesktopSettings::default()
        };
        let state = DesktopState::new_with_settings(
            PathBuf::from("/tmp/test.sock"),
            DEFAULT_DESKTOP_MODEL,
            settings,
            tmp.path().join("desktop.toml"),
        );

        assert_eq!(state.active_tab_id, 1);
        assert_eq!(state.active_tab_kind(), Some(TabKind::Chat(1)));
        assert_eq!(state.tabs.len(), 3);
        assert!(!state.tabs[0].closable);
        assert_eq!(state.tabs[1].kind, TabKind::Diff);
        assert_eq!(state.tabs[2].kind, TabKind::Inbox);
        assert_eq!(state.chats.len(), 1);
        assert!(!state.auto_start_daemon);
        assert_eq!(state.workspace_root, tmp.path());
        assert!(state.file_tree.iter().any(|e| e.name == "src" && e.is_dir));
    }

    #[test]
    fn tabs_editor_open_save_and_close_behave_consistently() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let file_path = tmp.path().join("ejemplo.rs");
        std::fs::write(&file_path, "fn main() {}\n").expect("write ejemplo.rs");

        let oversized_path = tmp.path().join("huge.txt");
        let oversized = vec![b'a'; (MAX_EDITOR_FILE_BYTES as usize) + 1];
        std::fs::write(&oversized_path, oversized).expect("write oversized");

        let mut state = DesktopState::new(PathBuf::from("/tmp/test.sock"), DEFAULT_DESKTOP_MODEL);
        state.set_workspace_root(tmp.path().to_path_buf());

        let tab_id = state
            .open_file_in_editor(file_path.clone())
            .expect("abrir archivo válido");
        assert_eq!(state.active_tab_id, tab_id);
        let TabKind::Editor(editor_id) = state.active_tab_kind().expect("tab activa") else {
            panic!("esperaba pestaña de editor");
        };
        assert_eq!(state.editors[0].language, EditorLanguage::Rust);
        assert!(!state.editors[0].is_dirty());

        // Reabrir el mismo archivo enfoca la misma pestaña sin duplicar documentos.
        state.select_tab(1);
        let focused_id = state
            .open_file_in_editor(file_path.clone())
            .expect("enfocar archivo ya abierto");
        assert_eq!(focused_id, tab_id);
        assert_eq!(state.editors.len(), 1);

        state.editors[0].content.push_str("// editado\n");
        assert!(state.editors[0].is_dirty());
        let saved = state
            .save_editor_tab(editor_id, None)
            .expect("guardar archivo");
        assert_eq!(saved, file_path);
        assert!(!state.editors[0].is_dirty());

        let err = state
            .open_file_in_editor(oversized_path)
            .expect_err("debe rechazar > 2 MiB");
        assert!(err.to_string().contains("2 MiB"));

        // Tab 1 no se puede cerrar; Tab editor sí.
        state.close_tab(1);
        assert!(state.tabs.iter().any(|t| t.id == 1));
        state.close_tab(tab_id);
        assert!(state.editors.is_empty());
        assert!(!state.tabs.iter().any(|t| t.id == tab_id));

        let settings_tab = state.open_or_focus_singleton_tab(TabKind::Settings, "Ajustes");
        assert_eq!(
            state.open_or_focus_singleton_tab(TabKind::Settings, "Ajustes"),
            settings_tab
        );
    }

    #[test]
    fn sync_chat_and_voice_events_update_state_cleanly() {
        let mut state = DesktopState::new(PathBuf::from("/tmp/test.sock"), DEFAULT_DESKTOP_MODEL);
        let session_id = SessionId::new();

        state.apply_event(DesktopEvent::ChatBoundToSession {
            chat_id: 1,
            session_id,
        });
        assert_eq!(state.chats[0].session_id, Some(session_id));

        let events = vec![
            AgentEventEnvelope::new(
                session_id,
                AgentEvent::PromptSubmitted {
                    prompt: "Hola".to_string(),
                },
            ),
            AgentEventEnvelope::new(
                session_id,
                AgentEvent::ToolCallRequested {
                    tool_name: "read_file".to_string(),
                    arguments_preview: "src/lib.rs".to_string(),
                },
            ),
            AgentEventEnvelope::new(
                session_id,
                AgentEvent::ToolCallCompleted {
                    tool_name: "read_file".to_string(),
                    success: true,
                    output_preview: "ok".to_string(),
                },
            ),
            AgentEventEnvelope::new(
                session_id,
                AgentEvent::AssistantMessage {
                    content: "Todo revisado".to_string(),
                    tokens_used: 42,
                },
            ),
            AgentEventEnvelope::new(
                session_id,
                AgentEvent::CircuitBreakerTriggered {
                    reason: "max_iterations".to_string(),
                },
            ),
        ];

        state.apply_event(DesktopEvent::SessionDetails {
            session_id,
            events,
            diff: DiffSummary::default(),
            annotations: Vec::new(),
            checkpoints: Vec::new(),
        });

        assert_eq!(state.chats[0].messages.len(), 5);
        assert_eq!(state.chats[0].messages[0].role, ChatRoleKind::User);
        assert_eq!(state.chats[0].messages[1].role, ChatRoleKind::Tool);
        assert_eq!(state.chats[0].messages[2].role, ChatRoleKind::Tool);
        assert_eq!(state.chats[0].messages[3].role, ChatRoleKind::Assistant);
        assert_eq!(state.chats[0].messages[4].role, ChatRoleKind::System);
        assert_eq!(state.last_assistant_reply.as_deref(), Some("Todo revisado"));

        // Voz transcrita estando en otra pestaña rellena el primer chat y marca pending_voice_send_chat.
        state.select_tab(2);
        state.apply_event(DesktopEvent::VoiceTranscribed {
            text: "ejecuta cargo test".to_string(),
            auto_send: true,
        });
        assert_eq!(state.chats[0].composer, "ejecuta cargo test");
        assert_eq!(state.pending_voice_send_chat, Some(1));
        assert!(state.status_line.contains("Chat 1"));
    }
}
