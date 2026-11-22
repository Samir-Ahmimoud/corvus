//! Interfaz TUI interactiva (`ratatui` + `crossterm`) desacoplada para testing sin TTY.

use std::io::{self, Stdout};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::Result;
use corvus_core::{
    AgentEvent, AgentEventEnvelope, CapabilityProfile, CheckpointInfo, DiffSummary,
    FileChangeStatus, HealthStatus, InboxProposal, InboxProposalStatus, NetworkPolicy, SessionId,
    SessionStatus, SessionSummary, SystemOneMetrics,
};
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, List, ListItem, ListState, Paragraph, Wrap};
use ratatui::{Frame, Terminal};
use tokio::sync::mpsc;
use tracing::{debug, warn};
use uuid::Uuid;

use crate::client::{IpcClient, PromptOutcome};

const POLL_INTERVAL: Duration = Duration::from_millis(100);
const BUSY_REFRESH_INTERVAL: Duration = Duration::from_millis(450);
const SHORTCUTS_BAR: &str = " [i] Prompt  [n] Nueva sesión  [d] Diff/CP/Inbox  [a/x] Aprobar/Rechazar  [r] Rollback  [Tab] Panel  [R] Refrescar  [q] Salir ";

/// Pestaña activa del panel derecho de la TUI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RightTab {
    #[default]
    Diff,
    Checkpoints,
    Inbox,
}

impl RightTab {
    fn next(self) -> Self {
        match self {
            Self::Diff => Self::Checkpoints,
            Self::Checkpoints => Self::Inbox,
            Self::Inbox => Self::Diff,
        }
    }

    fn focused_pane(self) -> FocusedPane {
        match self {
            Self::Diff => FocusedPane::Diff,
            Self::Checkpoints => FocusedPane::Checkpoints,
            Self::Inbox => FocusedPane::Inbox,
        }
    }
}

/// Panel actualmente enfocado en la TUI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FocusedPane {
    Sessions,
    Events,
    Diff,
    Checkpoints,
    Inbox,
}

/// Modo de entrada de teclado actual en la barra inferior.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputMode {
    Normal,
    Prompt,
    NewSessionRepo,
}

/// Estado completo y testable de la interfaz TUI.
#[derive(Debug, Clone)]
pub struct TuiState {
    pub health: Option<HealthStatus>,
    pub sessions: Vec<SessionSummary>,
    pub selected_session: usize,
    pub events: Vec<AgentEventEnvelope>,
    pub event_scroll: usize,
    pub diff: Option<DiffSummary>,
    pub diff_scroll: usize,
    pub checkpoints: Vec<CheckpointInfo>,
    pub selected_checkpoint: usize,
    pub inbox_proposals: Vec<InboxProposal>,
    pub selected_proposal: usize,
    pub system1_metrics: Option<SystemOneMetrics>,
    pub focused: FocusedPane,
    pub right_tab: RightTab,
    pub input_mode: InputMode,
    pub input_buffer: String,
    pub status_line: String,
    pub busy: bool,
}

impl Default for TuiState {
    fn default() -> Self {
        Self {
            health: None,
            sessions: Vec::new(),
            selected_session: 0,
            events: Vec::new(),
            event_scroll: 0,
            diff: None,
            diff_scroll: 0,
            checkpoints: Vec::new(),
            selected_checkpoint: 0,
            inbox_proposals: Vec::new(),
            selected_proposal: 0,
            system1_metrics: None,
            focused: FocusedPane::Sessions,
            right_tab: RightTab::Diff,
            input_mode: InputMode::Normal,
            input_buffer: String::new(),
            status_line: "Listo".to_string(),
            busy: false,
        }
    }
}

impl TuiState {
    /// Devuelve la sesión seleccionada actualmente, si existe.
    #[must_use]
    pub fn current_session(&self) -> Option<&SessionSummary> {
        self.sessions.get(self.selected_session)
    }

    /// Devuelve el checkpoint seleccionado actualmente, si existe.
    #[must_use]
    pub fn current_checkpoint(&self) -> Option<&CheckpointInfo> {
        self.checkpoints.get(self.selected_checkpoint)
    }

    /// Devuelve la propuesta del Inbox seleccionada actualmente, si existe.
    #[must_use]
    pub fn current_proposal(&self) -> Option<&InboxProposal> {
        self.inbox_proposals.get(self.selected_proposal)
    }

    fn clamp_indices(&mut self) {
        if self.sessions.is_empty() {
            self.selected_session = 0;
        } else if self.selected_session >= self.sessions.len() {
            self.selected_session = self.sessions.len() - 1;
        }

        if self.checkpoints.is_empty() {
            self.selected_checkpoint = 0;
        } else if self.selected_checkpoint >= self.checkpoints.len() {
            self.selected_checkpoint = self.checkpoints.len() - 1;
        }

        if self.inbox_proposals.is_empty() {
            self.selected_proposal = 0;
        } else if self.selected_proposal >= self.inbox_proposals.len() {
            self.selected_proposal = self.inbox_proposals.len() - 1;
        }
    }
}

/// Guard RAII que garantiza restaurar la terminal aunque ocurra un error o panic.
struct TerminalGuard {
    terminal: Terminal<CrosstermBackend<Stdout>>,
}

impl TerminalGuard {
    fn enter() -> Result<Self> {
        enable_raw_mode()?;
        let mut stdout = io::stdout();
        if let Err(err) = execute!(stdout, EnterAlternateScreen) {
            let _ = disable_raw_mode();
            return Err(err.into());
        }
        let backend = CrosstermBackend::new(stdout);
        match Terminal::new(backend) {
            Ok(terminal) => Ok(Self { terminal }),
            Err(err) => {
                let _ = execute!(io::stdout(), LeaveAlternateScreen);
                let _ = disable_raw_mode();
                Err(err.into())
            }
        }
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let _ = execute!(self.terminal.backend_mut(), LeaveAlternateScreen);
        let _ = self.terminal.show_cursor();
    }
}

struct PromptTaskResult {
    session_id: SessionId,
    outcome: Result<PromptOutcome>,
}

/// Renderiza por completo la interfaz TUI sobre el `Frame` proporcionado.
pub fn draw_tui(frame: &mut Frame<'_>, state: &TuiState) {
    let root = Layout::vertical([
        Constraint::Length(4),
        Constraint::Min(8),
        Constraint::Length(3),
    ])
    .split(frame.area());

    draw_top_bar(frame, root[0], state);

    let columns = Layout::horizontal([
        Constraint::Percentage(26),
        Constraint::Percentage(42),
        Constraint::Percentage(32),
    ])
    .split(root[1]);

    draw_sessions_pane(frame, columns[0], state);
    draw_events_pane(frame, columns[1], state);
    draw_right_pane(frame, columns[2], state);
    draw_bottom_bar(frame, root[2], state);
}

fn draw_top_bar(frame: &mut Frame<'_>, area: Rect, state: &TuiState) {
    let daemon_span = match &state.health {
        Some(health) => Span::styled(
            format!("corvusd: OK (v{}, PID {})", health.version, health.pid),
            Style::default()
                .fg(Color::Green)
                .add_modifier(Modifier::BOLD),
        ),
        None => Span::styled(
            "corvusd: DESCONECTADO",
            Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
        ),
    };

    let (model, profile, net_label, net_color) = match state.current_session() {
        Some(session) => {
            let (net_text, color) = match &session.network_policy {
                NetworkPolicy::DenyAll => ("DENY_ALL".to_string(), Color::Green),
                NetworkPolicy::Allowlist(hosts) if hosts.is_empty() => {
                    ("ALLOWLIST(0)".to_string(), Color::Yellow)
                }
                NetworkPolicy::Allowlist(hosts) => {
                    (format!("ALLOWLIST({})", hosts.join(",")), Color::Yellow)
                }
            };
            (
                session.model.as_str(),
                session.profile.to_string(),
                net_text,
                color,
            )
        }
        None => (
            "-",
            "-".to_string(),
            "DENY_ALL".to_string(),
            Color::DarkGray,
        ),
    };

    let line1_spans = vec![
        Span::styled(
            "CORVUS v0.1 | ADE Zero-Trust",
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw("  |  "),
        daemon_span,
        Span::raw("  |  modelo: "),
        Span::styled(model, Style::default().fg(Color::Yellow)),
        Span::raw("  |  perfil: "),
        Span::styled(profile, Style::default().fg(Color::Magenta)),
        Span::raw("  |  red: "),
        Span::styled(net_label, Style::default().fg(net_color)),
    ];

    let pending_inbox = state
        .inbox_proposals
        .iter()
        .filter(|p| p.status == InboxProposalStatus::Pending)
        .count();
    let inbox_color = if pending_inbox > 0 {
        Color::Yellow
    } else {
        Color::Green
    };
    let s1_summary = match &state.system1_metrics {
        Some(metrics) if metrics.labeled_examples > 0 => {
            let acc_pct = (metrics.accuracy * 100.0).round();
            format!("S1: {} ej. ({acc_pct:.0}%)", metrics.labeled_examples)
        }
        Some(metrics) => format!("S1: {} ej.", metrics.labeled_examples),
        None => "S1: 0 ej.".to_string(),
    };

    let mut line2_spans = vec![
        Span::styled("Cerebro: ", Style::default().fg(Color::DarkGray)),
        Span::styled(
            format!("Inbox: {pending_inbox}"),
            Style::default()
                .fg(inbox_color)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw(" | "),
        Span::styled(s1_summary, Style::default().fg(Color::Cyan)),
    ];

    if state.busy {
        line2_spans.push(Span::raw("  "));
        line2_spans.push(Span::styled(
            "[EJECUTANDO...]",
            Style::default()
                .fg(Color::LightYellow)
                .add_modifier(Modifier::BOLD),
        ));
    }

    let block = Block::bordered()
        .border_style(Style::default().fg(Color::Cyan))
        .title(" Estado ADE ");
    let bar = Paragraph::new(vec![Line::from(line1_spans), Line::from(line2_spans)]).block(block);
    frame.render_widget(bar, area);
}

fn draw_sessions_pane(frame: &mut Frame<'_>, area: Rect, state: &TuiState) {
    let focused = state.focused == FocusedPane::Sessions;
    let block = Block::bordered()
        .title(" Sesiones / Worktrees ")
        .border_style(pane_border_style(focused));

    if state.sessions.is_empty() {
        let empty = Paragraph::new("Sin sesiones activas.\nPulsa [n] para crear una.")
            .style(Style::default().fg(Color::DarkGray))
            .wrap(Wrap { trim: false })
            .block(block);
        frame.render_widget(empty, area);
        return;
    }

    let items: Vec<ListItem<'_>> = state
        .sessions
        .iter()
        .map(|session| {
            let short_id = short_uuid(session.session_id.0);
            let (status_tag, status_color) = format_session_status(session.status);
            let header = Line::from(vec![
                Span::styled(
                    format!("[{status_tag}] "),
                    Style::default()
                        .fg(status_color)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    session.branch_name.clone(),
                    Style::default().add_modifier(Modifier::BOLD),
                ),
            ]);
            let meta = Line::from(vec![Span::styled(
                format!("  {short_id} · {}", session.model),
                Style::default().fg(Color::DarkGray),
            )]);
            ListItem::new(vec![header, meta])
        })
        .collect();

    let mut list_state = ListState::default();
    list_state.select(Some(
        state
            .selected_session
            .min(state.sessions.len().saturating_sub(1)),
    ));

    let list = List::new(items)
        .block(block)
        .highlight_symbol("▶ ")
        .highlight_style(
            Style::default()
                .bg(Color::DarkGray)
                .add_modifier(Modifier::BOLD),
        );
    frame.render_stateful_widget(list, area, &mut list_state);
}

fn draw_events_pane(frame: &mut Frame<'_>, area: Rect, state: &TuiState) {
    let focused = state.focused == FocusedPane::Events;
    let block = Block::bordered()
        .title(format!(" Stream de Eventos ({}) ", state.events.len()))
        .border_style(pane_border_style(focused));

    if state.events.is_empty() {
        let empty = Paragraph::new("Sin eventos para la sesión seleccionada.")
            .style(Style::default().fg(Color::DarkGray))
            .wrap(Wrap { trim: false })
            .block(block);
        frame.render_widget(empty, area);
        return;
    }

    let lines: Vec<Line<'_>> = state.events.iter().map(format_event_line).collect();
    let scroll_y = state.event_scroll.min(u16::MAX as usize) as u16;
    let paragraph = Paragraph::new(lines)
        .wrap(Wrap { trim: false })
        .scroll((scroll_y, 0))
        .block(block);
    frame.render_widget(paragraph, area);
}

fn draw_right_pane(frame: &mut Frame<'_>, area: Rect, state: &TuiState) {
    match state.right_tab {
        RightTab::Diff => draw_diff_pane(frame, area, state),
        RightTab::Checkpoints => draw_checkpoints_pane(frame, area, state),
        RightTab::Inbox => draw_inbox_pane(frame, area, state),
    }
}

fn draw_diff_pane(frame: &mut Frame<'_>, area: Rect, state: &TuiState) {
    let focused = state.focused == FocusedPane::Diff;
    let title = match &state.diff {
        Some(diff) => format!(
            " Diff (+{} -{}) [1:Diff 2:CP 3:Inbox] ",
            diff.total_additions, diff.total_deletions
        ),
        None => " Diff [1:Diff 2:CP 3:Inbox] ".to_string(),
    };
    let block = Block::bordered()
        .title(title)
        .border_style(pane_border_style(focused));

    let Some(diff) = &state.diff else {
        let empty = Paragraph::new("Sin diff disponible.")
            .style(Style::default().fg(Color::DarkGray))
            .block(block);
        frame.render_widget(empty, area);
        return;
    };

    if diff.files.is_empty() && diff.unified_patch.trim().is_empty() {
        let clean = Paragraph::new("Worktree limpio (sin cambios pendientes).")
            .style(Style::default().fg(Color::DarkGray))
            .block(block);
        frame.render_widget(clean, area);
        return;
    }

    let mut lines: Vec<Line<'_>> = Vec::new();
    for file in &diff.files {
        let status_char = match file.status {
            FileChangeStatus::Modified => "M",
            FileChangeStatus::Added => "A",
            FileChangeStatus::Deleted => "D",
            FileChangeStatus::Renamed => "R",
            FileChangeStatus::Untracked => "?",
        };
        lines.push(Line::from(vec![
            Span::styled(
                format!("[{status_char}] "),
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw(file.path.clone()),
            Span::styled(
                format!(" (+{} -{})", file.additions, file.deletions),
                Style::default().fg(Color::DarkGray),
            ),
        ]));
    }

    if !diff.unified_patch.trim().is_empty() {
        if !lines.is_empty() {
            lines.push(Line::from(""));
        }
        for raw_line in diff.unified_patch.lines() {
            let style = if raw_line.starts_with("@@") {
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD)
            } else if raw_line.starts_with("+++")
                || raw_line.starts_with("---")
                || raw_line.starts_with("diff ")
                || raw_line.starts_with("index ")
            {
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD)
            } else if raw_line.starts_with('+') {
                Style::default().fg(Color::Green)
            } else if raw_line.starts_with('-') {
                Style::default().fg(Color::Red)
            } else {
                Style::default().fg(Color::Gray)
            };
            lines.push(Line::from(Span::styled(raw_line.to_string(), style)));
        }
    }

    let scroll_y = state.diff_scroll.min(u16::MAX as usize) as u16;
    let paragraph = Paragraph::new(lines).scroll((scroll_y, 0)).block(block);
    frame.render_widget(paragraph, area);
}

fn draw_checkpoints_pane(frame: &mut Frame<'_>, area: Rect, state: &TuiState) {
    let focused = state.focused == FocusedPane::Checkpoints;
    let block = Block::bordered()
        .title(format!(
            " Checkpoints Sombra ({}) [d/1-3] ",
            state.checkpoints.len()
        ))
        .border_style(pane_border_style(focused));

    if state.checkpoints.is_empty() {
        let empty = Paragraph::new("Sin checkpoints sombra registrados.")
            .style(Style::default().fg(Color::DarkGray))
            .wrap(Wrap { trim: false })
            .block(block);
        frame.render_widget(empty, area);
        return;
    }

    let items: Vec<ListItem<'_>> = state
        .checkpoints
        .iter()
        .map(|cp| {
            let short_tree: String = cp.tree_hash.chars().take(8).collect();
            let line1 = Line::from(vec![
                Span::styled(
                    format!("#{:03} {} ", cp.seq, cp.id),
                    Style::default()
                        .fg(Color::Magenta)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::raw(cp.label.clone()),
            ]);
            let line2 = Line::from(vec![Span::styled(
                format!("  {} · tree {short_tree}", cp.created_at.format("%H:%M:%S")),
                Style::default().fg(Color::DarkGray),
            )]);
            ListItem::new(vec![line1, line2])
        })
        .collect();

    let mut list_state = ListState::default();
    list_state.select(Some(
        state
            .selected_checkpoint
            .min(state.checkpoints.len().saturating_sub(1)),
    ));

    let list = List::new(items)
        .block(block)
        .highlight_symbol("▶ ")
        .highlight_style(
            Style::default()
                .bg(Color::DarkGray)
                .add_modifier(Modifier::BOLD),
        );
    frame.render_stateful_widget(list, area, &mut list_state);
}

fn draw_inbox_pane(frame: &mut Frame<'_>, area: Rect, state: &TuiState) {
    let focused = state.focused == FocusedPane::Inbox;
    let pending_count = state
        .inbox_proposals
        .iter()
        .filter(|p| p.status == InboxProposalStatus::Pending)
        .count();
    let block = Block::bordered()
        .title(format!(
            " Inbox ({pending_count}/{}) [d/1-3] ",
            state.inbox_proposals.len()
        ))
        .title_bottom(Line::from(Span::styled(
            " [a] Aprobar  [x] Rechazar ",
            Style::default().fg(Color::Cyan),
        )))
        .border_style(pane_border_style(focused));

    if state.inbox_proposals.is_empty() {
        let empty = Paragraph::new(
            "Sin propuestas en el Inbox.\nLas promociones y reglas candidatas aparecerán aquí.",
        )
        .style(Style::default().fg(Color::DarkGray))
        .wrap(Wrap { trim: false })
        .block(block);
        frame.render_widget(empty, area);
        return;
    }

    let inner_width = area.width.saturating_sub(6).max(16) as usize;
    let items: Vec<ListItem<'_>> = state
        .inbox_proposals
        .iter()
        .map(|prop| {
            let (status_tag, status_color) = format_proposal_status(prop.status);
            let mut lines = vec![
                Line::from(vec![
                    Span::styled(
                        format!("[{status_tag}] "),
                        Style::default()
                            .fg(status_color)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(prop.kind.to_string(), Style::default().fg(Color::Cyan)),
                ]),
                Line::from(Span::styled(
                    format!("  {}", prop.title),
                    Style::default().add_modifier(Modifier::BOLD),
                )),
            ];

            for chunk in wrap_text(&prop.sanitized_summary, inner_width) {
                lines.push(Line::from(Span::styled(
                    format!("  {chunk}"),
                    Style::default().fg(Color::Gray),
                )));
            }

            let pct = (prop.confidence.clamp(0.0, 1.0) * 100.0).round() as u8;
            let s1_color = match prop.recommended_action.as_str() {
                "approve" => Color::Green,
                "reject" => Color::Red,
                _ => Color::Yellow,
            };
            lines.push(Line::from(Span::styled(
                format!("  [S1: {} {pct}%]", prop.recommended_action),
                Style::default().fg(s1_color).add_modifier(Modifier::BOLD),
            )));

            ListItem::new(lines)
        })
        .collect();

    let mut list_state = ListState::default();
    list_state.select(Some(
        state
            .selected_proposal
            .min(state.inbox_proposals.len().saturating_sub(1)),
    ));

    let list = List::new(items)
        .block(block)
        .highlight_symbol("▶ ")
        .highlight_style(
            Style::default()
                .bg(Color::DarkGray)
                .add_modifier(Modifier::BOLD),
        );
    frame.render_stateful_widget(list, area, &mut list_state);
}

fn format_proposal_status(status: InboxProposalStatus) -> (&'static str, Color) {
    match status {
        InboxProposalStatus::Pending => ("PENDING", Color::Yellow),
        InboxProposalStatus::Approved => ("APPROVED", Color::Green),
        InboxProposalStatus::Rejected => ("REJECTED", Color::Red),
    }
}

fn wrap_text(text: &str, max_chars: usize) -> Vec<String> {
    if max_chars == 0 || text.is_empty() {
        return vec![text.to_string()];
    }

    let mut lines = Vec::new();
    let mut current = String::new();
    let mut current_len = 0usize;

    for word in text.split_whitespace() {
        let word_len = word.chars().count();
        if current.is_empty() {
            if word_len <= max_chars {
                current.push_str(word);
                current_len = word_len;
            } else {
                for ch in word.chars() {
                    if current_len >= max_chars {
                        lines.push(std::mem::take(&mut current));
                        current_len = 0;
                    }
                    current.push(ch);
                    current_len += 1;
                }
            }
        } else if current_len + 1 + word_len <= max_chars {
            current.push(' ');
            current.push_str(word);
            current_len += 1 + word_len;
        } else {
            lines.push(std::mem::take(&mut current));
            if word_len <= max_chars {
                current.push_str(word);
                current_len = word_len;
            } else {
                current_len = 0;
                for ch in word.chars() {
                    if current_len >= max_chars {
                        lines.push(std::mem::take(&mut current));
                        current_len = 0;
                    }
                    current.push(ch);
                    current_len += 1;
                }
            }
        }
    }

    if !current.is_empty() {
        lines.push(current);
    }
    if lines.is_empty() {
        lines.push(String::new());
    }
    lines
}

fn draw_bottom_bar(frame: &mut Frame<'_>, area: Rect, state: &TuiState) {
    let (title, content, border_color) = match state.input_mode {
        InputMode::Normal => (
            " Entrada [Normal] ",
            Line::from(vec![
                Span::styled("Estado: ", Style::default().fg(Color::DarkGray)),
                Span::raw(state.status_line.clone()),
            ]),
            Color::Gray,
        ),
        InputMode::Prompt => (
            " Prompt (Enter: enviar | Esc: cancelar) ",
            Line::from(vec![
                Span::styled(
                    "prompt> ",
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::raw(state.input_buffer.clone()),
                Span::styled("_", Style::default().fg(Color::Cyan)),
            ]),
            Color::Cyan,
        ),
        InputMode::NewSessionRepo => (
            " Nueva sesión: Ruta del repositorio Git (Enter: crear | Esc: cancelar) ",
            Line::from(vec![
                Span::styled(
                    "repo> ",
                    Style::default()
                        .fg(Color::Yellow)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::raw(state.input_buffer.clone()),
                Span::styled("_", Style::default().fg(Color::Yellow)),
            ]),
            Color::Yellow,
        ),
    };

    let block = Block::bordered()
        .title(title)
        .title_bottom(Line::from(Span::styled(
            SHORTCUTS_BAR,
            Style::default().fg(Color::DarkGray),
        )))
        .border_style(Style::default().fg(border_color));

    let widget = Paragraph::new(content).block(block);
    frame.render_widget(widget, area);
}

fn pane_border_style(focused: bool) -> Style {
    if focused {
        Style::default()
            .fg(Color::Yellow)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(Color::DarkGray)
    }
}

fn short_uuid(id: Uuid) -> String {
    id.to_string().chars().take(8).collect()
}

fn format_session_status(status: SessionStatus) -> (&'static str, Color) {
    match status {
        SessionStatus::Active => ("ACTIVA", Color::Green),
        SessionStatus::Busy => ("OCUPADA", Color::Yellow),
        SessionStatus::Closed => ("CERRADA", Color::DarkGray),
        SessionStatus::Error => ("ERROR", Color::Red),
    }
}

fn format_event_line(env: &AgentEventEnvelope) -> Line<'static> {
    let ts = env.timestamp.format("%H:%M:%S").to_string();
    let (tag, color, detail) = match &env.event {
        AgentEvent::SessionCreated {
            repo_path,
            model,
            profile,
        } => (
            "SESIÓN",
            Color::Cyan,
            format!("{} ({model}, {profile})", repo_path.display()),
        ),
        AgentEvent::WorktreePrepared {
            worktree_path,
            branch_name,
        } => (
            "WORKTREE",
            Color::Cyan,
            format!("{branch_name} -> {}", worktree_path.display()),
        ),
        AgentEvent::PromptSubmitted { prompt } => ("PROMPT", Color::Blue, prompt.clone()),
        AgentEvent::LlmTurnStarted {
            iteration,
            model,
            estimated_tokens,
        } => (
            "LLM",
            Color::Gray,
            format!("turno #{iteration} ({model}, ~{estimated_tokens} tok)"),
        ),
        AgentEvent::ToolCallRequested {
            tool_name,
            arguments_preview,
        } => (
            "TOOL->",
            Color::Yellow,
            format!("{tool_name}({arguments_preview})"),
        ),
        AgentEvent::ToolCallCompleted {
            tool_name,
            success,
            output_preview,
        } => (
            if *success { "TOOL OK" } else { "TOOL ERR" },
            if *success { Color::Green } else { Color::Red },
            format!("{tool_name}: {output_preview}"),
        ),
        AgentEvent::ToolCallBlocked { tool_name, reason } => {
            ("BLOQUEADO", Color::Red, format!("{tool_name}: {reason}"))
        }
        AgentEvent::AssistantMessage {
            content,
            tokens_used,
        } => (
            "ASISTENTE",
            Color::Green,
            format!("({tokens_used} tok) {content}"),
        ),
        AgentEvent::CheckpointCreated {
            checkpoint_id,
            label,
            ..
        } => (
            "CHECKPOINT",
            Color::Magenta,
            format!("{checkpoint_id} ({label})"),
        ),
        AgentEvent::DiffUpdated {
            files_changed,
            total_additions,
            total_deletions,
        } => (
            "DIFF",
            Color::Cyan,
            format!("{files_changed} archivos (+{total_additions} -{total_deletions})"),
        ),
        AgentEvent::CheckpointRolledBack { checkpoint_id } => (
            "ROLLBACK",
            Color::Magenta,
            format!("revertido a {checkpoint_id}"),
        ),
        AgentEvent::CircuitBreakerTriggered { reason } => (
            "BREAKER",
            Color::Red,
            format!("circuit breaker activado: {reason}"),
        ),
        AgentEvent::SessionFinished { status } => {
            ("FIN", Color::DarkGray, format!("estado final: {status:?}"))
        }
        AgentEvent::ErrorOccurred { message } => ("ERROR", Color::Red, message.clone()),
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
                Color::LightCyan,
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
                Color::LightGreen,
                format!("{node_id} ({layer}, {scope})"),
            )
        }
        AgentEvent::InboxProposalCreated {
            proposal_id,
            kind,
            title,
        } => (
            "INBOX+",
            Color::LightYellow,
            format!("{proposal_id} [{kind}] {title}"),
        ),
        AgentEvent::InboxProposalDecided {
            proposal_id,
            approved,
        } => (
            if *approved { "INBOX OK" } else { "INBOX NO" },
            if *approved { Color::Green } else { Color::Red },
            format!("propuesta {proposal_id}"),
        ),
        AgentEvent::SystemOneTrained {
            labeled_examples,
            accuracy_pct,
        } => (
            "SYSTEM-1",
            Color::LightMagenta,
            format!("entrenado: {labeled_examples} ej. ({accuracy_pct}% acc)"),
        ),
    };

    Line::from(vec![
        Span::styled(format!("{ts} "), Style::default().fg(Color::DarkGray)),
        Span::styled(
            format!("[{tag}] "),
            Style::default().fg(color).add_modifier(Modifier::BOLD),
        ),
        Span::raw(detail),
    ])
}

/// Ejecuta el bucle interactivo completo de la TUI conectado a `corvusd`.
pub async fn run_tui(client: IpcClient, default_model: String) -> Result<()> {
    let mut guard = TerminalGuard::enter()?;
    let mut state = TuiState::default();
    refresh_all(&client, &mut state).await;

    let (prompt_tx, mut prompt_rx) = mpsc::unbounded_channel::<PromptTaskResult>();
    let mut last_busy_refresh = Instant::now();

    loop {
        guard.terminal.draw(|frame| draw_tui(frame, &state))?;

        while let Ok(done) = prompt_rx.try_recv() {
            state.busy = false;
            match done.outcome {
                Ok(outcome) => {
                    state.status_line = if let Some(breaker) = outcome.tripped_breaker {
                        format!(
                            "Circuit breaker ({breaker}) tras {} iteraciones",
                            outcome.iterations
                        )
                    } else {
                        format!(
                            "Turno completado ({} iter, {} tok, +{} -{})",
                            outcome.iterations,
                            outcome.total_tokens,
                            outcome.diff.total_additions,
                            outcome.diff.total_deletions
                        )
                    };
                    if state
                        .current_session()
                        .is_some_and(|s| s.session_id == done.session_id)
                    {
                        state.diff = Some(outcome.diff);
                    }
                }
                Err(err) => {
                    state.status_line = format!("Error ejecutando prompt: {err}");
                }
            }
            refresh_selected_session(&client, &mut state).await;
            refresh_inbox_and_system1(&client, &mut state).await;
        }

        if state.busy && last_busy_refresh.elapsed() >= BUSY_REFRESH_INTERVAL {
            refresh_selected_session(&client, &mut state).await;
            last_busy_refresh = Instant::now();
        }

        if event::poll(POLL_INTERVAL)?
            && let Event::Key(key) = event::read()?
        {
            if key.kind != KeyEventKind::Press {
                continue;
            }
            if handle_key_event(key, &client, &default_model, &prompt_tx, &mut state).await {
                break;
            }
        }
    }

    Ok(())
}

async fn handle_key_event(
    key: KeyEvent,
    client: &IpcClient,
    default_model: &str,
    prompt_tx: &mpsc::UnboundedSender<PromptTaskResult>,
    state: &mut TuiState,
) -> bool {
    if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
        return true;
    }

    match state.input_mode {
        InputMode::Normal => handle_normal_key(key.code, client, state).await,
        InputMode::Prompt | InputMode::NewSessionRepo => {
            handle_input_key(key.code, client, default_model, prompt_tx, state).await;
            false
        }
    }
}

async fn handle_normal_key(code: KeyCode, client: &IpcClient, state: &mut TuiState) -> bool {
    match code {
        KeyCode::Char('q') => return true,
        KeyCode::Char('i') => {
            if state.busy {
                state.status_line = "Sesión ocupada ejecutando prompt actual...".to_string();
            } else if state.current_session().is_some() {
                state.input_mode = InputMode::Prompt;
                state.input_buffer.clear();
                state.status_line = "Escribiendo prompt...".to_string();
            } else {
                state.status_line =
                    "No hay sesiones activas. Pulsa [n] para crear una.".to_string();
            }
        }
        KeyCode::Char('n') => {
            state.input_mode = InputMode::NewSessionRepo;
            state.input_buffer.clear();
            state.status_line = "Introduce la ruta al repositorio Git...".to_string();
        }
        KeyCode::Char('d') => {
            let next_tab = state.right_tab.next();
            state.right_tab = next_tab;
            if matches!(
                state.focused,
                FocusedPane::Diff | FocusedPane::Checkpoints | FocusedPane::Inbox
            ) {
                state.focused = next_tab.focused_pane();
            }
        }
        KeyCode::Char('1') => {
            state.right_tab = RightTab::Diff;
            state.focused = FocusedPane::Diff;
        }
        KeyCode::Char('2') => {
            state.right_tab = RightTab::Checkpoints;
            state.focused = FocusedPane::Checkpoints;
        }
        KeyCode::Char('3') => {
            state.right_tab = RightTab::Inbox;
            state.focused = FocusedPane::Inbox;
        }
        KeyCode::Char('a') => {
            if state.right_tab == RightTab::Inbox {
                decide_selected_proposal(client, state, true).await;
            } else {
                state.status_line =
                    "Abre la pestaña Inbox ([d] o [3]) para aprobar propuestas".to_string();
            }
        }
        KeyCode::Char('x') => {
            if state.right_tab == RightTab::Inbox {
                decide_selected_proposal(client, state, false).await;
            } else {
                state.status_line =
                    "Abre la pestaña Inbox ([d] o [3]) para rechazar propuestas".to_string();
            }
        }
        KeyCode::Tab => {
            state.focused = match state.focused {
                FocusedPane::Sessions => FocusedPane::Events,
                FocusedPane::Events => {
                    state.right_tab = RightTab::Diff;
                    FocusedPane::Diff
                }
                FocusedPane::Diff => {
                    state.right_tab = RightTab::Checkpoints;
                    FocusedPane::Checkpoints
                }
                FocusedPane::Checkpoints => {
                    state.right_tab = RightTab::Inbox;
                    FocusedPane::Inbox
                }
                FocusedPane::Inbox => FocusedPane::Sessions,
            };
        }
        KeyCode::BackTab => {
            state.focused = match state.focused {
                FocusedPane::Sessions => {
                    state.right_tab = RightTab::Inbox;
                    FocusedPane::Inbox
                }
                FocusedPane::Inbox => {
                    state.right_tab = RightTab::Checkpoints;
                    FocusedPane::Checkpoints
                }
                FocusedPane::Checkpoints => {
                    state.right_tab = RightTab::Diff;
                    FocusedPane::Diff
                }
                FocusedPane::Diff => FocusedPane::Events,
                FocusedPane::Events => FocusedPane::Sessions,
            };
        }
        KeyCode::Char('R') => {
            refresh_all(client, state).await;
        }
        KeyCode::Char('r') => {
            perform_rollback(client, state).await;
        }
        KeyCode::Up | KeyCode::Char('k') => {
            move_selection_up(client, state, 1).await;
        }
        KeyCode::Down | KeyCode::Char('j') => {
            move_selection_down(client, state, 1).await;
        }
        KeyCode::PageUp => {
            move_selection_up(client, state, 10).await;
        }
        KeyCode::PageDown => {
            move_selection_down(client, state, 10).await;
        }
        _ => {}
    }
    false
}

async fn handle_input_key(
    code: KeyCode,
    client: &IpcClient,
    default_model: &str,
    prompt_tx: &mpsc::UnboundedSender<PromptTaskResult>,
    state: &mut TuiState,
) {
    match code {
        KeyCode::Esc => {
            state.input_mode = InputMode::Normal;
            state.input_buffer.clear();
            state.status_line = "Entrada cancelada".to_string();
        }
        KeyCode::Backspace => {
            state.input_buffer.pop();
        }
        KeyCode::Char(c) => {
            state.input_buffer.push(c);
        }
        KeyCode::Enter => {
            let text = state.input_buffer.trim().to_string();
            let mode = state.input_mode;
            state.input_mode = InputMode::Normal;
            state.input_buffer.clear();

            if text.is_empty() {
                state.status_line = "Entrada vacía ignorada".to_string();
                return;
            }

            match mode {
                InputMode::Prompt => {
                    let Some(session) = state.current_session() else {
                        state.status_line = "No hay sesión seleccionada".to_string();
                        return;
                    };
                    let session_id = session.session_id;
                    let branch_name = session.branch_name.clone();
                    let client_clone = client.clone();
                    let tx = prompt_tx.clone();
                    state.busy = true;
                    state.status_line = format!("Ejecutando prompt en {branch_name}...");
                    tokio::spawn(async move {
                        let outcome = client_clone.send_prompt(session_id, text).await;
                        let _ = tx.send(PromptTaskResult {
                            session_id,
                            outcome,
                        });
                    });
                }
                InputMode::NewSessionRepo => {
                    state.status_line = format!("Creando sesión en {text}...");
                    match client
                        .create_session(
                            PathBuf::from(text),
                            None,
                            default_model.to_string(),
                            CapabilityProfile::LocalCompact,
                            NetworkPolicy::DenyAll,
                        )
                        .await
                    {
                        Ok(created) => {
                            let new_id = created.session_id;
                            refresh_all(client, state).await;
                            if let Some(pos) =
                                state.sessions.iter().position(|s| s.session_id == new_id)
                            {
                                state.selected_session = pos;
                                refresh_selected_session(client, state).await;
                            }
                            state.status_line = format!("Sesión creada: {}", created.branch_name);
                        }
                        Err(err) => {
                            state.status_line = format!("Error creando sesión: {err}");
                        }
                    }
                }
                InputMode::Normal => {}
            }
        }
        _ => {}
    }
}

async fn move_selection_up(client: &IpcClient, state: &mut TuiState, step: usize) {
    match state.focused {
        FocusedPane::Sessions => {
            if state.selected_session > 0 {
                state.selected_session = state.selected_session.saturating_sub(step);
                state.event_scroll = 0;
                state.diff_scroll = 0;
                state.selected_checkpoint = 0;
                refresh_selected_session(client, state).await;
            }
        }
        FocusedPane::Events => {
            state.event_scroll = state.event_scroll.saturating_sub(step);
        }
        FocusedPane::Diff => {
            state.diff_scroll = state.diff_scroll.saturating_sub(step);
        }
        FocusedPane::Checkpoints => {
            state.selected_checkpoint = state.selected_checkpoint.saturating_sub(step);
        }
        FocusedPane::Inbox => {
            state.selected_proposal = state.selected_proposal.saturating_sub(step);
        }
    }
}

async fn move_selection_down(client: &IpcClient, state: &mut TuiState, step: usize) {
    match state.focused {
        FocusedPane::Sessions => {
            if !state.sessions.is_empty() {
                let max_idx = state.sessions.len() - 1;
                let next = (state.selected_session + step).min(max_idx);
                if next != state.selected_session {
                    state.selected_session = next;
                    state.event_scroll = 0;
                    state.diff_scroll = 0;
                    state.selected_checkpoint = 0;
                    refresh_selected_session(client, state).await;
                }
            }
        }
        FocusedPane::Events => {
            state.event_scroll = state.event_scroll.saturating_add(step);
        }
        FocusedPane::Diff => {
            state.diff_scroll = state.diff_scroll.saturating_add(step);
        }
        FocusedPane::Checkpoints => {
            if !state.checkpoints.is_empty() {
                let max_idx = state.checkpoints.len() - 1;
                state.selected_checkpoint = (state.selected_checkpoint + step).min(max_idx);
            }
        }
        FocusedPane::Inbox => {
            if !state.inbox_proposals.is_empty() {
                let max_idx = state.inbox_proposals.len() - 1;
                state.selected_proposal = (state.selected_proposal + step).min(max_idx);
            }
        }
    }
}

async fn perform_rollback(client: &IpcClient, state: &mut TuiState) {
    if state.busy {
        state.status_line =
            "No se puede hacer rollback mientras hay un prompt en curso".to_string();
        return;
    }
    let Some(session) = state.current_session() else {
        state.status_line = "No hay sesión seleccionada".to_string();
        return;
    };
    let Some(cp) = state.current_checkpoint() else {
        state.status_line = "No hay checkpoint seleccionado para rollback".to_string();
        return;
    };

    let session_id = session.session_id;
    let cp_id = cp.id.clone();
    match client.rollback(session_id, cp_id).await {
        Ok((_, rolled_id)) => {
            refresh_selected_session(client, state).await;
            state.status_line = format!("Rollback completado al checkpoint {rolled_id}");
        }
        Err(err) => {
            state.status_line = format!("Error en rollback: {err}");
        }
    }
}

async fn decide_selected_proposal(client: &IpcClient, state: &mut TuiState, approve: bool) {
    let Some(proposal) = state.current_proposal().cloned() else {
        state.status_line = "No hay propuesta seleccionada en el Inbox".to_string();
        return;
    };

    match client
        .inbox_decide(proposal.id.clone(), approve, None)
        .await
    {
        Ok(outcome) => {
            state.system1_metrics = Some(outcome.system1_metrics.clone());
            let action = if approve { "aprobada" } else { "rechazada" };
            state.status_line = if let Some(promoted) = outcome.promoted_node {
                format!(
                    "Propuesta {} {action} (promovida: {}) | S1: {} ej.",
                    outcome.proposal.id, promoted.id, outcome.system1_metrics.labeled_examples
                )
            } else {
                format!(
                    "Propuesta {} {action} | S1: {} ej.",
                    outcome.proposal.id, outcome.system1_metrics.labeled_examples
                )
            };
            refresh_inbox_and_system1(client, state).await;
        }
        Err(err) => {
            state.status_line = format!("Error decidiendo propuesta: {err}");
        }
    }
}

async fn refresh_all(client: &IpcClient, state: &mut TuiState) {
    debug!("Refrescando estado completo de la TUI");
    match client.health().await {
        Ok(health) => state.health = Some(health),
        Err(err) => {
            warn!(%err, "No se pudo consultar health de corvusd en TUI");
            state.health = None;
            state.status_line = err.to_string();
        }
    }

    match client.list_sessions().await {
        Ok(sessions) => {
            state.sessions = sessions;
            state.clamp_indices();
        }
        Err(err) => {
            state.sessions.clear();
            state.events.clear();
            state.diff = None;
            state.checkpoints.clear();
            state.inbox_proposals.clear();
            state.system1_metrics = None;
            state.status_line = err.to_string();
            return;
        }
    }

    refresh_selected_session(client, state).await;
    refresh_inbox_and_system1(client, state).await;
}

async fn refresh_selected_session(client: &IpcClient, state: &mut TuiState) {
    let Some(session_id) = state.current_session().map(|s| s.session_id) else {
        state.events.clear();
        state.diff = None;
        state.checkpoints.clear();
        return;
    };

    if let Ok(events) = client.get_events(session_id, Some(200)).await {
        state.events = events;
    }
    if let Ok(diff) = client.get_diff(session_id).await {
        state.diff = Some(diff);
    }
    if let Ok(checkpoints) = client.list_checkpoints(session_id).await {
        state.checkpoints = checkpoints;
        state.clamp_indices();
    }
}

async fn refresh_inbox_and_system1(client: &IpcClient, state: &mut TuiState) {
    if let Ok(proposals) = client.inbox_list(None).await {
        state.inbox_proposals = proposals;
        state.clamp_indices();
    }
    if let Ok(metrics) = client.system1_status().await {
        state.system1_metrics = Some(metrics);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use corvus_core::{
        CheckpointId, FileDiffStat, GraphView, InboxProposalKind, IpcPayload, IpcRequest,
        IpcResponse, MemoryLayer, MemoryNodeSummary, MemoryScope, ProjectId,
    };
    use ratatui::backend::TestBackend;
    use tempfile::TempDir;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::UnixListener;

    fn buffer_to_string(backend: &TestBackend) -> String {
        let buf = backend.buffer();
        let mut out = String::new();
        for y in 0..buf.area.height {
            for x in 0..buf.area.width {
                out.push_str(buf[(x, y)].symbol());
            }
            out.push('\n');
        }
        out
    }

    fn find_text_cell_fg(backend: &TestBackend, needle: &str) -> Option<Color> {
        let buf = backend.buffer();
        for y in 0..buf.area.height {
            let mut row = String::new();
            let mut col_starts = Vec::new();
            for x in 0..buf.area.width {
                col_starts.push((x, row.len()));
                row.push_str(buf[(x, y)].symbol());
            }
            if let Some(byte_idx) = row.find(needle)
                && let Some((cell_x, _)) = col_starts.iter().find(|(_, b)| *b == byte_idx)
            {
                return Some(buf[(*cell_x, y)].fg);
            }
        }
        None
    }

    fn sample_state() -> TuiState {
        let session_id = SessionId::new();
        TuiState {
            health: Some(HealthStatus {
                version: "0.1.0".to_string(),
                pid: 4242,
                socket_path: PathBuf::from("/tmp/corvus/corvusd.sock"),
                git_available: true,
                bwrap_available: true,
                ollama_reachable: true,
                active_sessions: 1,
            }),
            sessions: vec![SessionSummary {
                session_id,
                repo_path: PathBuf::from("/tmp/repo-demo"),
                worktree_path: PathBuf::from("/tmp/wt-demo"),
                branch_name: "corvus/fix-parser".to_string(),
                model: "gemma4:e4b-it-qat".to_string(),
                profile: CapabilityProfile::LocalCompact,
                network_policy: NetworkPolicy::DenyAll,
                status: SessionStatus::Active,
                created_at: Utc::now(),
            }],
            selected_session: 0,
            events: vec![
                AgentEventEnvelope::new(
                    session_id,
                    AgentEvent::PromptSubmitted {
                        prompt: "Corrige el parser".to_string(),
                    },
                ),
                AgentEventEnvelope::new(
                    session_id,
                    AgentEvent::LlmTurnStarted {
                        iteration: 1,
                        model: "gemma4:e4b-it-qat".to_string(),
                        estimated_tokens: 512,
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
                    AgentEvent::ToolCallBlocked {
                        tool_name: "run_shell".to_string(),
                        reason: "red denegada".to_string(),
                    },
                ),
                AgentEventEnvelope::new(
                    session_id,
                    AgentEvent::AssistantMessage {
                        content: "Listo el parche".to_string(),
                        tokens_used: 120,
                    },
                ),
                AgentEventEnvelope::new(
                    session_id,
                    AgentEvent::CheckpointCreated {
                        checkpoint_id: CheckpointId::new("0001-init"),
                        label: "estado inicial".to_string(),
                        tree_hash: "abcdef123456".to_string(),
                    },
                ),
                AgentEventEnvelope::new(
                    session_id,
                    AgentEvent::CircuitBreakerTriggered {
                        reason: "max_iterations".to_string(),
                    },
                ),
                AgentEventEnvelope::new(
                    session_id,
                    AgentEvent::ErrorOccurred {
                        message: "error simulado".to_string(),
                    },
                ),
            ],
            event_scroll: 0,
            diff: Some(DiffSummary {
                files: vec![FileDiffStat {
                    path: "src/lib.rs".to_string(),
                    status: FileChangeStatus::Modified,
                    additions: 1,
                    deletions: 1,
                }],
                total_additions: 1,
                total_deletions: 1,
                unified_patch: "@@ -1,2 +1,2 @@\n-linea_antigua\n+linea_nueva\n".to_string(),
            }),
            diff_scroll: 0,
            checkpoints: vec![CheckpointInfo {
                id: CheckpointId::new("0001-init"),
                session_id,
                seq: 1,
                label: "estado inicial".to_string(),
                tree_hash: "abcdef1234567890".to_string(),
                commit_hash: "1234567890abcdef".to_string(),
                ref_name: "refs/corvus/checkpoints/0001-init".to_string(),
                created_at: Utc::now(),
            }],
            selected_checkpoint: 0,
            inbox_proposals: vec![
                InboxProposal {
                    id: "prop-1".to_string(),
                    kind: InboxProposalKind::PromoteToGlobal,
                    project_id: Some(ProjectId::from_repo_path(std::path::Path::new(
                        "/tmp/repo-demo",
                    ))),
                    source_node_id: Some("node-1".to_string()),
                    title: "Usar Result con CorvusError".to_string(),
                    sanitized_summary: "Propagar errores tipados sin panic en daemons".to_string(),
                    sanitized_body: "Detalle sanitizado".to_string(),
                    rationale: "Repetido en múltiples sesiones".to_string(),
                    recommended_action: "approve".to_string(),
                    confidence: 0.78,
                    status: InboxProposalStatus::Pending,
                    created_at: Utc::now(),
                    decided_at: None,
                },
                InboxProposal {
                    id: "prop-2".to_string(),
                    kind: InboxProposalKind::CandidateRule,
                    project_id: None,
                    source_node_id: Some("node-2".to_string()),
                    title: "Evitar bloqueos sobre Mutex".to_string(),
                    sanitized_summary: "No sostener std::sync::Mutex cruzando await".to_string(),
                    sanitized_body: "Detalle".to_string(),
                    rationale: "Regla estable".to_string(),
                    recommended_action: "approve".to_string(),
                    confidence: 0.92,
                    status: InboxProposalStatus::Approved,
                    created_at: Utc::now(),
                    decided_at: Some(Utc::now()),
                },
            ],
            selected_proposal: 0,
            system1_metrics: Some(SystemOneMetrics {
                total_decisions: 12,
                labeled_examples: 8,
                accuracy: 0.875,
                brier_score: 0.11,
                model_version: 2,
                last_trained_at: Some(Utc::now()),
            }),
            focused: FocusedPane::Sessions,
            right_tab: RightTab::Diff,
            input_mode: InputMode::Normal,
            input_buffer: String::new(),
            status_line: "Listo".to_string(),
            busy: false,
        }
    }

    #[test]
    fn draw_tui_renders_empty_state() {
        let backend = TestBackend::new(140, 32);
        let mut terminal = Terminal::new(backend).unwrap();
        let state = TuiState::default();

        terminal.draw(|frame| draw_tui(frame, &state)).unwrap();
        let screen = buffer_to_string(terminal.backend());

        assert!(screen.contains("CORVUS v0.1 | ADE Zero-Trust"));
        assert!(screen.contains("DESCONECTADO"));
        assert!(screen.contains("Sin sesiones activas"));
        assert!(screen.contains("[i] Prompt"));
        assert!(screen.contains("[n] Nueva sesión"));
        assert!(screen.contains("[q] Salir"));
    }

    #[test]
    fn draw_tui_renders_sessions_events_colored_diff_and_prompt_mode() {
        let backend = TestBackend::new(150, 36);
        let mut terminal = Terminal::new(backend).unwrap();
        let mut state = sample_state();
        state.input_mode = InputMode::Prompt;
        state.input_buffer = "optimiza el loop".to_string();

        terminal.draw(|frame| draw_tui(frame, &state)).unwrap();
        let screen = buffer_to_string(terminal.backend());

        assert!(screen.contains("CORVUS v0.1 | ADE Zero-Trust"));
        assert!(screen.contains("corvusd: OK (v0.1.0, PID 4242)"));
        assert!(screen.contains("gemma4:e4b-it-qat"));
        assert!(screen.contains("local-compact"));
        assert!(screen.contains("DENY_ALL"));
        assert!(screen.contains("corvus/fix-parser"));
        assert!(screen.contains("Corrige el parser"));
        assert!(screen.contains("BLOQUEADO"));
        assert!(screen.contains("Listo el parche"));
        assert!(screen.contains("@@ -1,2 +1,2 @@"));
        assert!(screen.contains("+linea_nueva"));
        assert!(screen.contains("-linea_antigua"));
        assert!(screen.contains("optimiza el loop"));

        assert_eq!(
            find_text_cell_fg(terminal.backend(), "@@ -1,2 +1,2 @@"),
            Some(Color::Cyan)
        );
        assert_eq!(
            find_text_cell_fg(terminal.backend(), "+linea_nueva"),
            Some(Color::Green)
        );
        assert_eq!(
            find_text_cell_fg(terminal.backend(), "-linea_antigua"),
            Some(Color::Red)
        );
    }

    #[test]
    fn draw_tui_renders_checkpoints_when_right_tab_toggled() {
        let backend = TestBackend::new(140, 32);
        let mut terminal = Terminal::new(backend).unwrap();
        let mut state = sample_state();
        state.right_tab = RightTab::Checkpoints;
        state.focused = FocusedPane::Checkpoints;

        terminal.draw(|frame| draw_tui(frame, &state)).unwrap();
        let screen = buffer_to_string(terminal.backend());

        assert!(screen.contains("Checkpoints Sombra"));
        assert!(screen.contains("0001-init"));
        assert!(screen.contains("estado inicial"));
    }

    #[test]
    fn draw_tui_renders_inbox_tab_proposals_and_brain_bar() {
        let backend = TestBackend::new(150, 36);
        let mut terminal = Terminal::new(backend).unwrap();
        let mut state = sample_state();
        state.right_tab = RightTab::Inbox;
        state.focused = FocusedPane::Inbox;

        terminal.draw(|frame| draw_tui(frame, &state)).unwrap();
        let screen = buffer_to_string(terminal.backend());

        assert!(screen.contains("Inbox: 1 | S1: 8 ej. (88%)"));
        assert!(screen.contains("Inbox (1/2)"));
        assert!(screen.contains("[PENDING]"));
        assert!(screen.contains("promote_to_global"));
        assert!(screen.contains("Usar Result con CorvusError"));
        assert!(screen.contains("Propagar errores tipados sin panic en"));
        assert!(screen.contains("daemons"));
        assert!(screen.contains("[S1: approve 78%]"));
        assert!(screen.contains("[APPROVED]"));
        assert!(screen.contains("candidate_rule"));
        assert!(screen.contains("[a] Aprobar  [x] Rechazar"));
        assert!(screen.contains("[d] Diff/CP/Inbox"));
        assert!(screen.contains("[a/x] Aprobar/Rechazar"));

        assert_eq!(
            find_text_cell_fg(terminal.backend(), "[PENDING]"),
            Some(Color::Yellow)
        );
        assert_eq!(
            find_text_cell_fg(terminal.backend(), "[APPROVED]"),
            Some(Color::Green)
        );
    }

    #[test]
    fn draw_tui_renders_hito2_memory_and_system1_events_with_distinct_colors() {
        let backend = TestBackend::new(160, 40);
        let mut terminal = Terminal::new(backend).unwrap();
        let mut state = sample_state();
        let session_id = state.sessions[0].session_id;
        state.events = vec![
            AgentEventEnvelope::new(
                session_id,
                AgentEvent::MemoryRetrieved {
                    nodes_count: 4,
                    views: vec![GraphView::Semantic, GraphView::Causal],
                    used_summaries_only: true,
                },
            ),
            AgentEventEnvelope::new(
                session_id,
                AgentEvent::MemoryRecorded {
                    node_id: "node-99".to_string(),
                    layer: MemoryLayer::Procedural,
                    is_global: false,
                },
            ),
            AgentEventEnvelope::new(
                session_id,
                AgentEvent::InboxProposalCreated {
                    proposal_id: "prop-99".to_string(),
                    kind: InboxProposalKind::PromoteToGlobal,
                    title: "Regla async".to_string(),
                },
            ),
            AgentEventEnvelope::new(
                session_id,
                AgentEvent::InboxProposalDecided {
                    proposal_id: "prop-99".to_string(),
                    approved: true,
                },
            ),
            AgentEventEnvelope::new(
                session_id,
                AgentEvent::SystemOneTrained {
                    labeled_examples: 10,
                    accuracy_pct: 90,
                },
            ),
        ];

        terminal.draw(|frame| draw_tui(frame, &state)).unwrap();
        let screen = buffer_to_string(terminal.backend());

        assert!(screen.contains("[MEMORIA<-]"));
        assert!(screen.contains("4 nodos [semantic,causal]"));
        assert!(screen.contains("[MEMORIA+]"));
        assert!(screen.contains("node-99 (procedural, proyecto)"));
        assert!(screen.contains("[INBOX+]"));
        assert!(screen.contains("prop-99 [promote_to_global] Regla async"));
        assert!(screen.contains("[INBOX OK]"));
        assert!(screen.contains("[SYSTEM-1]"));
        assert!(screen.contains("entrenado: 10 ej. (90% acc)"));

        assert_eq!(
            find_text_cell_fg(terminal.backend(), "[MEMORIA<-]"),
            Some(Color::LightCyan)
        );
        assert_eq!(
            find_text_cell_fg(terminal.backend(), "[MEMORIA+]"),
            Some(Color::LightGreen)
        );
        assert_eq!(
            find_text_cell_fg(terminal.backend(), "[INBOX+]"),
            Some(Color::LightYellow)
        );
        assert_eq!(
            find_text_cell_fg(terminal.backend(), "[INBOX OK]"),
            Some(Color::Green)
        );
        assert_eq!(
            find_text_cell_fg(terminal.backend(), "[SYSTEM-1]"),
            Some(Color::LightMagenta)
        );
    }

    #[tokio::test]
    async fn tui_key_navigation_and_one_key_inbox_decision_work() {
        use std::sync::{Arc, Mutex};

        let tmp = TempDir::new().unwrap();
        let sock = tmp.path().join("tui-inbox.sock");
        let now = Utc::now();
        let proposals_store = Arc::new(Mutex::new(vec![
            InboxProposal {
                id: "prop-a".to_string(),
                kind: InboxProposalKind::PromoteToGlobal,
                project_id: None,
                source_node_id: Some("node-a".to_string()),
                title: "Primera propuesta".to_string(),
                sanitized_summary: "Resumen A".to_string(),
                sanitized_body: "Body A".to_string(),
                rationale: "Frecuente".to_string(),
                recommended_action: "approve".to_string(),
                confidence: 0.85,
                status: InboxProposalStatus::Pending,
                created_at: now,
                decided_at: None,
            },
            InboxProposal {
                id: "prop-b".to_string(),
                kind: InboxProposalKind::CandidateRule,
                project_id: None,
                source_node_id: Some("node-b".to_string()),
                title: "Segunda propuesta".to_string(),
                sanitized_summary: "Resumen B".to_string(),
                sanitized_body: "Body B".to_string(),
                rationale: "Baja señal".to_string(),
                recommended_action: "reject".to_string(),
                confidence: 0.62,
                status: InboxProposalStatus::Pending,
                created_at: now,
                decided_at: None,
            },
        ]));

        let listener = UnixListener::bind(&sock).unwrap();
        let store_srv = Arc::clone(&proposals_store);
        let _server = tokio::spawn(async move {
            let mut labeled = 4usize;
            while let Ok((stream, _)) = listener.accept().await {
                let (reader, mut writer) = stream.into_split();
                let mut lines = BufReader::new(reader);
                let mut raw = String::new();
                if lines.read_line(&mut raw).await.unwrap_or(0) == 0 {
                    continue;
                }
                let req: IpcRequest = serde_json::from_str(raw.trim()).unwrap();
                let resp = match req {
                    IpcRequest::InboxList { .. } => {
                        let list = store_srv.lock().unwrap().clone();
                        IpcResponse::ok(IpcPayload::InboxProposals(list))
                    }
                    IpcRequest::InboxDecide {
                        proposal_id,
                        approve,
                        ..
                    } => {
                        let mut guard = store_srv.lock().unwrap();
                        let updated = guard
                            .iter_mut()
                            .find(|p| p.id == proposal_id)
                            .expect("propuesta existente");
                        updated.status = if approve {
                            InboxProposalStatus::Approved
                        } else {
                            InboxProposalStatus::Rejected
                        };
                        updated.decided_at = Some(Utc::now());
                        let proposal_copy = updated.clone();
                        drop(guard);

                        labeled += 1;
                        let promoted = approve.then(|| {
                            Box::new(MemoryNodeSummary {
                                id: "global-promoted".to_string(),
                                scope: MemoryScope::Global,
                                view: GraphView::Semantic,
                                title: proposal_copy.title.clone(),
                                short_summary: proposal_copy.sanitized_summary.clone(),
                                body: None,
                                score: 1.0,
                                valid_from: Utc::now(),
                                valid_to: None,
                            })
                        });
                        IpcResponse::ok(IpcPayload::InboxDecided {
                            proposal: Box::new(proposal_copy),
                            promoted_node: promoted,
                            system1_metrics: SystemOneMetrics {
                                total_decisions: labeled,
                                labeled_examples: labeled,
                                accuracy: 0.8,
                                brier_score: 0.14,
                                model_version: 2,
                                last_trained_at: Some(Utc::now()),
                            },
                        })
                    }
                    IpcRequest::SystemOneStatus => {
                        IpcResponse::ok(IpcPayload::SystemOneMetrics(SystemOneMetrics {
                            total_decisions: labeled,
                            labeled_examples: labeled,
                            accuracy: 0.8,
                            brier_score: 0.14,
                            model_version: 2,
                            last_trained_at: Some(Utc::now()),
                        }))
                    }
                    other => IpcResponse::err("UNHANDLED", format!("{other:?}")),
                };
                let mut out = serde_json::to_string(&resp).unwrap();
                out.push('\n');
                let _ = writer.write_all(out.as_bytes()).await;
                let _ = writer.flush().await;
            }
        });

        let client = IpcClient::new(sock);
        let mut state = sample_state();
        refresh_inbox_and_system1(&client, &mut state).await;
        assert_eq!(state.inbox_proposals.len(), 2);

        // `d` rota Diff -> Checkpoints -> Inbox -> Diff
        assert_eq!(state.right_tab, RightTab::Diff);
        handle_normal_key(KeyCode::Char('d'), &client, &mut state).await;
        assert_eq!(state.right_tab, RightTab::Checkpoints);
        handle_normal_key(KeyCode::Char('d'), &client, &mut state).await;
        assert_eq!(state.right_tab, RightTab::Inbox);
        handle_normal_key(KeyCode::Char('d'), &client, &mut state).await;
        assert_eq!(state.right_tab, RightTab::Diff);

        // `3` salta directo a Inbox y lo enfoca
        handle_normal_key(KeyCode::Char('3'), &client, &mut state).await;
        assert_eq!(state.right_tab, RightTab::Inbox);
        assert_eq!(state.focused, FocusedPane::Inbox);
        assert_eq!(state.selected_proposal, 0);

        // `a` aprueba la primera propuesta
        handle_normal_key(KeyCode::Char('a'), &client, &mut state).await;
        assert!(state.status_line.contains("prop-a aprobada"));
        assert!(state.status_line.contains("global-promoted"));
        assert_eq!(
            state.inbox_proposals[0].status,
            InboxProposalStatus::Approved
        );
        assert_eq!(state.system1_metrics.as_ref().unwrap().labeled_examples, 5);

        // `↓` navega a la segunda propuesta y `x` la rechaza
        handle_normal_key(KeyCode::Down, &client, &mut state).await;
        assert_eq!(state.selected_proposal, 1);
        handle_normal_key(KeyCode::Char('x'), &client, &mut state).await;
        assert!(state.status_line.contains("prop-b rechazada"));
        assert_eq!(
            state.inbox_proposals[1].status,
            InboxProposalStatus::Rejected
        );
        assert_eq!(state.system1_metrics.as_ref().unwrap().labeled_examples, 6);
    }
}
