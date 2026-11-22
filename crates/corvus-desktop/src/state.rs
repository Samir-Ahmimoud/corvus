//! Estado centralizado de la aplicación de escritorio `corvus-desktop`.

use std::path::PathBuf;

use corvus_core::{
    AgentEventEnvelope, CapabilityProfile, CdpTargetInfo, CheckpointInfo, DagRunReport,
    DesignNodeSnapshot, DiffAnnotation, DiffSummary, ExternalIssue, ExternalProvider, FanOutReport,
    GraphStats, HealthStatus, InboxProposal, InboxProposalStatus, MemoryNodeSummary,
    PairedDeviceInfo, RemoteAlert, RemotePairingTicket, RemoteStatus, SessionId, SessionSummary,
    SkillRecord, SkillStatus, SystemOneMetrics, default_socket_path,
};

use crate::ipc::DesktopEvent;

/// Modelo LLM por defecto para sesiones nuevas.
pub const DEFAULT_DESKTOP_MODEL: &str = "gemma4:e4b-it-qat";

const DEFAULT_DAG_TOML: &str = r#"name = "verify-flow"

[[steps]]
id = "check"
kind = "sandbox_command"
command = "cargo"
args = ["check"]
"#;

/// Pestaña activa dentro del panel central de `corvus-desktop`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DesktopTab {
    #[default]
    Sessions,
    Diff,
    Inbox,
    Skills,
    Orchestration,
    Memory,
    Hito4Tools,
}

impl DesktopTab {
    /// Orden fijo de las 7 pestañas principales de la interfaz.
    pub const ALL: [Self; 7] = [
        Self::Sessions,
        Self::Diff,
        Self::Inbox,
        Self::Skills,
        Self::Orchestration,
        Self::Memory,
        Self::Hito4Tools,
    ];

    /// Etiqueta base legible de la pestaña.
    #[must_use]
    pub const fn title(self) -> &'static str {
        match self {
            Self::Sessions => "Sesiones & Eventos",
            Self::Diff => "Diff & Revisión",
            Self::Inbox => "Inbox",
            Self::Skills => "Skills",
            Self::Orchestration => "Fan-Out & DAG",
            Self::Memory => "Context Graph",
            Self::Hito4Tools => "CDP / Conectores / E2EE",
        }
    }
}

/// Estado completo de datos y formularios de `corvus-desktop`.
#[derive(Debug, Clone)]
pub struct DesktopState {
    pub socket_path: PathBuf,
    pub active_tab: DesktopTab,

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
    /// Crea un estado inicial con ruta de socket y modelo por defecto configurados.
    #[must_use]
    pub fn new(socket_path: PathBuf, default_model: impl Into<String>) -> Self {
        let model = default_model.into();
        let default_repo = std::env::current_dir()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|_| ".".to_string());
        let default_candidates = format!("compact={model}@local-compact");

        Self {
            socket_path,
            active_tab: DesktopTab::Sessions,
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
            DesktopEvent::Health(health) => {
                self.health = Some(health);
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
                }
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
