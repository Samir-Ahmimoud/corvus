//! Cliente IPC JSON-lines y puente asíncrono entre `egui` y `corvusd`.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::Child;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow};
use corvus_core::{
    AgentEventEnvelope, CapabilityProfile, CdpTargetInfo, CheckpointId, CheckpointInfo,
    DagRunReport, DesignNodeSnapshot, DiffAnnotation, DiffSummary, ExternalIssue, ExternalProvider,
    FanOutReport, FanOutSpec, GraphStats, HealthStatus, InboxProposal, IpcPayload, IpcRequest,
    IpcResponse, MemoryNodeSummary, NetworkPolicy, PairedDeviceInfo, RemoteAlert,
    RemotePairingTicket, RemoteStatus, SessionId, SessionSummary, SkillRecord, SystemOneMetrics,
};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::runtime::Builder;
use tokio::sync::mpsc::{self, UnboundedSender};
use tracing::debug;

use crate::daemon::{DaemonBootStatus, ensure_corvusd_running, stop_corvusd};
use crate::voice::{
    ActiveRecording, VoiceDiagnostics, VoiceSettings, probe_voice_environment,
    spawn_audio_playback, synthesize_with_piper, transcribe_wav,
};
use crate::workspace::{pick_file_native, pick_folder_native, save_file_native};

static IPC_TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Comandos emitidos desde la interfaz `egui` hacia el hilo Tokio de fondo.
#[derive(Debug, Clone, PartialEq)]
pub enum DesktopCommand {
    EnsureDaemonAndRefresh {
        selected_session: Option<SessionId>,
        repo_path: Option<PathBuf>,
    },
    EnsureDaemon,
    StopDaemon,
    RefreshAll {
        selected_session: Option<SessionId>,
        repo_path: Option<PathBuf>,
    },
    RefreshSession(SessionId),
    CreateSession {
        repo_path: PathBuf,
        model: String,
        profile: CapabilityProfile,
    },
    SendPrompt {
        session_id: SessionId,
        prompt: String,
    },
    SendChatPrompt {
        chat_id: u64,
        session_id: Option<SessionId>,
        repo_path: PathBuf,
        model: String,
        profile: CapabilityProfile,
        prompt: String,
        auto_speak: bool,
        voice_settings: Box<VoiceSettings>,
    },
    Rollback {
        session_id: SessionId,
        checkpoint_id: CheckpointId,
    },
    DecideInbox {
        proposal_id: String,
        approve: bool,
    },
    DecideSkill {
        name: String,
        approve: bool,
    },
    AnnotateDiff {
        session_id: SessionId,
        file_path: String,
        line: u32,
        comment: String,
    },
    SendDiffReview(SessionId),
    RunFanOut(FanOutSpec),
    RunDag {
        session_id: SessionId,
        pipeline_toml: String,
    },
    QueryMemory {
        repo_path: PathBuf,
        query: String,
    },
    SyncVault,
    DiscoverDesignTargets(String),
    InspectDesign {
        ws_url: String,
        selector: String,
        session_id: Option<SessionId>,
        instruction: Option<String>,
    },
    ListExternalIssues {
        provider: ExternalProvider,
        target: String,
        secret_name: String,
        api_base: Option<String>,
    },
    RemoteRefresh,
    RemoteStartPairing,
    RemoteRevokeDevice(String),
    PickFileDialog {
        initial_dir: Option<PathBuf>,
    },
    PickFolderDialog {
        initial_dir: Option<PathBuf>,
    },
    SaveFileDialog {
        editor_id: u64,
        initial_dir: Option<PathBuf>,
        default_name: Option<String>,
    },
    VoiceProbe(Box<VoiceSettings>),
    VoiceStartRecording(Box<VoiceSettings>),
    VoiceStopAndTranscribe(Box<VoiceSettings>),
    VoiceSpeak {
        text: String,
        settings: Box<VoiceSettings>,
    },
    VoiceStopPlayback,
}

/// Eventos tipados enviados desde el hilo Tokio hacia el estado de la UI.
#[derive(Debug, Clone)]
pub enum DesktopEvent {
    StatusMessage(String),
    Busy(bool),
    DaemonBooted(DaemonBootStatus),
    Health(HealthStatus),
    HealthCleared,
    Sessions(Vec<SessionSummary>),
    SessionCreated(SessionSummary),
    ChatBoundToSession {
        chat_id: u64,
        session_id: SessionId,
    },
    ChatPromptFinished {
        chat_id: u64,
        response: String,
    },
    SessionDetails {
        session_id: SessionId,
        events: Vec<AgentEventEnvelope>,
        diff: DiffSummary,
        annotations: Vec<DiffAnnotation>,
        checkpoints: Vec<CheckpointInfo>,
    },
    FilePicked(PathBuf),
    FolderPicked(PathBuf),
    SaveFilePicked {
        editor_id: u64,
        path: PathBuf,
    },
    OpenPathModalRequested {
        is_dir: bool,
        reason: String,
    },
    VoiceDiagnosticsReady(VoiceDiagnostics),
    VoiceRecordingChanged(bool),
    VoiceTranscribed {
        text: String,
        auto_send: bool,
    },
    VoiceSpeakingChanged(bool),
    InboxAndSystem1 {
        proposals: Vec<InboxProposal>,
        metrics: Option<SystemOneMetrics>,
    },
    Skills(Vec<SkillRecord>),
    MemoryQueryResult {
        nodes: Vec<MemoryNodeSummary>,
        stats: Option<GraphStats>,
    },
    MemoryStats(GraphStats),
    FanOutCompleted(FanOutReport),
    DagCompleted(DagRunReport),
    DesignTargets(Vec<CdpTargetInfo>),
    DesignSnapshot {
        snapshot: DesignNodeSnapshot,
        prompt_response: Option<String>,
    },
    ExternalIssues(Vec<ExternalIssue>),
    RemoteSnapshot {
        status: RemoteStatus,
        devices: Vec<PairedDeviceInfo>,
        alerts: Vec<RemoteAlert>,
    },
    PairingTicket(RemotePairingTicket),
    Error(String),
}

#[derive(Default)]
struct WorkerMediaState {
    recording: Option<ActiveRecording>,
    playback: Arc<Mutex<Option<Child>>>,
    playback_gen: Arc<AtomicU64>,
}

impl WorkerMediaState {
    fn shutdown(&mut self) {
        if let Some(rec) = self.recording.take() {
            let _ = rec.stop();
        }
        self.playback_gen.fetch_add(1, Ordering::SeqCst);
        let child_opt = {
            let mut guard = self.playback.lock().unwrap_or_else(|e| e.into_inner());
            guard.take()
        };
        if let Some(mut child) = child_opt {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// Puente no bloqueante entre el hilo de renderizado `egui` y un runtime Tokio dedicado.
pub struct DesktopBridge {
    socket_path: PathBuf,
    cmd_tx: Option<UnboundedSender<DesktopCommand>>,
    _worker: Option<JoinHandle<()>>,
}

impl DesktopBridge {
    /// Crea un puente desconectado sin levantar hilos (útil en tests headless).
    #[allow(dead_code)]
    #[must_use]
    pub fn new_disconnected(socket_path: PathBuf) -> Self {
        Self {
            socket_path,
            cmd_tx: None,
            _worker: None,
        }
    }

    /// Inicia el hilo en segundo plano con runtime Tokio y conecta los canales UI <-> IPC.
    #[allow(dead_code)]
    pub fn connect(
        socket_path: PathBuf,
        event_tx: Sender<DesktopEvent>,
        egui_ctx: Option<egui::Context>,
    ) -> Result<Self> {
        Self::connect_with_options(socket_path, event_tx, egui_ctx, false)
    }

    /// Inicia el hilo en segundo plano permitiendo activar el autoarranque de `corvusd`.
    pub fn connect_with_options(
        socket_path: PathBuf,
        event_tx: Sender<DesktopEvent>,
        egui_ctx: Option<egui::Context>,
        auto_start_daemon: bool,
    ) -> Result<Self> {
        let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<DesktopCommand>();
        let worker_socket = socket_path.clone();

        let handle = thread::Builder::new()
            .name("corvus-desktop-ipc".to_string())
            .spawn(move || {
                let runtime = match Builder::new_current_thread().enable_all().build() {
                    Ok(rt) => rt,
                    Err(err) => {
                        emit_event(
                            &event_tx,
                            egui_ctx.as_ref(),
                            DesktopEvent::Error(format!(
                                "No se pudo inicializar el runtime Tokio: {err}"
                            )),
                        );
                        return;
                    }
                };

                runtime.block_on(async move {
                    let mut media = WorkerMediaState::default();
                    while let Some(cmd) = cmd_rx.recv().await {
                        process_command(
                            &worker_socket,
                            cmd,
                            &event_tx,
                            egui_ctx.as_ref(),
                            auto_start_daemon,
                            &mut media,
                        )
                        .await;
                    }
                    media.shutdown();
                });
            })
            .context("No se pudo lanzar el hilo IPC de corvus-desktop")?;

        Ok(Self {
            socket_path,
            cmd_tx: Some(cmd_tx),
            _worker: Some(handle),
        })
    }

    /// Encola un comando para ejecución asíncrona sin bloquear la interfaz.
    pub fn send(&self, cmd: DesktopCommand) -> bool {
        let Some(tx) = &self.cmd_tx else {
            return false;
        };
        tx.send(cmd).is_ok()
    }

    /// Indica si el puente cuenta con un hilo activo para despachar comandos.
    #[allow(dead_code)]
    #[must_use]
    pub fn is_connected(&self) -> bool {
        self.cmd_tx.is_some()
    }

    /// Devuelve la ruta del Unix Domain Socket configurado.
    #[allow(dead_code)]
    #[must_use]
    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }
}

/// Tiempo máximo de espera para una petición IPC completa (conexión, escritura y respuesta).
pub const IPC_REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// Envía una petición [`IpcRequest`] a `corvusd` usando el protocolo JSON-lines sobre Unix socket.
pub async fn send_ipc_request(socket_path: &Path, req: &IpcRequest) -> Result<IpcPayload> {
    match tokio::time::timeout(
        IPC_REQUEST_TIMEOUT,
        send_ipc_request_inner(socket_path, req),
    )
    .await
    {
        Ok(result) => result,
        Err(_) => Err(anyhow!(
            "`corvusd` no respondió en {}s ({}). El daemon puede estar colgado; reinícialo desde la barra superior.",
            IPC_REQUEST_TIMEOUT.as_secs(),
            socket_path.display()
        )),
    }
}

async fn send_ipc_request_inner(socket_path: &Path, req: &IpcRequest) -> Result<IpcPayload> {
    debug!(socket = %socket_path.display(), "Enviando petición IPC a corvusd");
    let stream = match UnixStream::connect(socket_path).await {
        Ok(stream) => stream,
        Err(err)
            if matches!(
                err.kind(),
                ErrorKind::ConnectionRefused | ErrorKind::NotFound
            ) =>
        {
            return Err(anyhow!(
                "No se pudo conectar con `corvusd` en {} ({err}). Inicia `corvusd` primero.",
                socket_path.display()
            ));
        }
        Err(err) => {
            return Err(anyhow!(
                "Error conectando al socket IPC {}: {err}",
                socket_path.display()
            ));
        }
    };

    let (reader, mut writer) = stream.into_split();
    let mut encoded =
        serde_json::to_string(req).context("Error serializando petición IPC hacia `corvusd`")?;
    encoded.push('\n');

    writer
        .write_all(encoded.as_bytes())
        .await
        .context("Error escribiendo petición IPC hacia `corvusd`")?;
    writer
        .flush()
        .await
        .context("Error haciendo flush del stream IPC hacia `corvusd`")?;

    let mut buf_reader = BufReader::new(reader);
    let mut response_line = String::new();
    let bytes_read = buf_reader
        .read_line(&mut response_line)
        .await
        .context("Error leyendo respuesta IPC desde `corvusd`")?;

    if bytes_read == 0 {
        return Err(anyhow!(
            "`corvusd` cerró la conexión IPC sin enviar respuesta ({})",
            socket_path.display()
        ));
    }

    let response: IpcResponse = serde_json::from_str(response_line.trim_end())
        .context("Error deserializando respuesta JSON-lines de `corvusd`")?;

    match response {
        IpcResponse::Ok { payload } => Ok(payload),
        IpcResponse::Err { code, message } => Err(anyhow!("[{code}] {message}")),
    }
}

fn emit_event(
    event_tx: &Sender<DesktopEvent>,
    egui_ctx: Option<&egui::Context>,
    event: DesktopEvent,
) {
    let _ = event_tx.send(event);
    if let Some(ctx) = egui_ctx {
        ctx.request_repaint();
    }
}

async fn process_command(
    socket_path: &Path,
    cmd: DesktopCommand,
    event_tx: &Sender<DesktopEvent>,
    egui_ctx: Option<&egui::Context>,
    auto_start_daemon: bool,
    media: &mut WorkerMediaState,
) {
    emit_event(event_tx, egui_ctx, DesktopEvent::Busy(true));
    if let Err(err) = dispatch_command(
        socket_path,
        cmd,
        event_tx,
        egui_ctx,
        auto_start_daemon,
        media,
    )
    .await
    {
        emit_event(event_tx, egui_ctx, DesktopEvent::Error(format!("{err:#}")));
    }
    emit_event(event_tx, egui_ctx, DesktopEvent::Busy(false));
}

async fn dispatch_command(
    socket_path: &Path,
    cmd: DesktopCommand,
    event_tx: &Sender<DesktopEvent>,
    egui_ctx: Option<&egui::Context>,
    auto_start_daemon: bool,
    media: &mut WorkerMediaState,
) -> Result<()> {
    match cmd {
        DesktopCommand::EnsureDaemonAndRefresh {
            selected_session,
            repo_path,
        } => {
            if auto_start_daemon {
                ensure_daemon_and_emit(socket_path, event_tx, egui_ctx, true).await?;
            }
            handle_refresh_all(socket_path, selected_session, repo_path, event_tx, egui_ctx).await
        }
        DesktopCommand::EnsureDaemon => {
            ensure_daemon_and_emit(socket_path, event_tx, egui_ctx, true).await?;
            handle_refresh_all(socket_path, None, None, event_tx, egui_ctx).await
        }
        DesktopCommand::StopDaemon => {
            stop_corvusd(socket_path).await?;
            emit_event(event_tx, egui_ctx, DesktopEvent::HealthCleared);
            emit_event(
                event_tx,
                egui_ctx,
                DesktopEvent::StatusMessage("Daemon corvusd detenido".to_string()),
            );
            Ok(())
        }
        DesktopCommand::RefreshAll {
            selected_session,
            repo_path,
        } => handle_refresh_all(socket_path, selected_session, repo_path, event_tx, egui_ctx).await,
        DesktopCommand::RefreshSession(session_id) => {
            let details = fetch_session_details(socket_path, session_id).await?;
            emit_event(event_tx, egui_ctx, details);
            emit_event(
                event_tx,
                egui_ctx,
                DesktopEvent::StatusMessage(format!("Sesión {session_id} actualizada")),
            );
            Ok(())
        }
        DesktopCommand::CreateSession {
            repo_path,
            model,
            profile,
        } => {
            let summary =
                create_session_via_ipc(socket_path, repo_path, model, profile, event_tx, egui_ctx)
                    .await?;
            let new_id = summary.session_id;
            let branch = summary.branch_name.clone();
            emit_event(event_tx, egui_ctx, DesktopEvent::SessionCreated(summary));
            if let Ok(sessions) = fetch_sessions(socket_path).await {
                emit_event(event_tx, egui_ctx, DesktopEvent::Sessions(sessions));
            }
            if let Ok(details) = fetch_session_details(socket_path, new_id).await {
                emit_event(event_tx, egui_ctx, details);
            }
            emit_event(
                event_tx,
                egui_ctx,
                DesktopEvent::StatusMessage(format!("Sesión {new_id} creada en rama {branch}")),
            );
            Ok(())
        }
        DesktopCommand::SendPrompt { session_id, prompt } => {
            let (_, msg) =
                send_prompt_via_ipc(socket_path, session_id, prompt, event_tx, egui_ctx).await?;
            refresh_after_agent_action(socket_path, session_id, event_tx, egui_ctx).await;
            emit_event(event_tx, egui_ctx, DesktopEvent::StatusMessage(msg));
            Ok(())
        }
        DesktopCommand::SendChatPrompt {
            chat_id,
            session_id,
            repo_path,
            model,
            profile,
            prompt,
            auto_speak,
            voice_settings,
        } => {
            if auto_start_daemon {
                ensure_daemon_and_emit(socket_path, event_tx, egui_ctx, false).await?;
            }

            let effective_session_id = match session_id {
                Some(id) => id,
                None => {
                    let summary = create_session_via_ipc(
                        socket_path,
                        repo_path,
                        model,
                        profile,
                        event_tx,
                        egui_ctx,
                    )
                    .await?;
                    let new_id = summary.session_id;
                    emit_event(event_tx, egui_ctx, DesktopEvent::SessionCreated(summary));
                    emit_event(
                        event_tx,
                        egui_ctx,
                        DesktopEvent::ChatBoundToSession {
                            chat_id,
                            session_id: new_id,
                        },
                    );
                    new_id
                }
            };

            let (response, msg) = send_prompt_via_ipc(
                socket_path,
                effective_session_id,
                prompt,
                event_tx,
                egui_ctx,
            )
            .await?;

            refresh_after_agent_action(socket_path, effective_session_id, event_tx, egui_ctx).await;
            if let Ok(sessions) = fetch_sessions(socket_path).await {
                emit_event(event_tx, egui_ctx, DesktopEvent::Sessions(sessions));
            }
            emit_event(
                event_tx,
                egui_ctx,
                DesktopEvent::ChatPromptFinished {
                    chat_id,
                    response: response.clone(),
                },
            );
            emit_event(event_tx, egui_ctx, DesktopEvent::StatusMessage(msg));

            if auto_speak && !response.trim().is_empty() {
                spawn_tts_playback(media, response, *voice_settings, event_tx, egui_ctx);
            }
            Ok(())
        }
        DesktopCommand::Rollback {
            session_id,
            checkpoint_id,
        } => {
            let payload = send_ipc_request(
                socket_path,
                &IpcRequest::Rollback {
                    session_id,
                    checkpoint_id: checkpoint_id.clone(),
                },
            )
            .await?;
            match payload {
                IpcPayload::RolledBack { checkpoint_id, .. } => {
                    if let Ok(details) = fetch_session_details(socket_path, session_id).await {
                        emit_event(event_tx, egui_ctx, details);
                    }
                    emit_event(
                        event_tx,
                        egui_ctx,
                        DesktopEvent::StatusMessage(format!(
                            "Worktree revertido al checkpoint {checkpoint_id}"
                        )),
                    );
                    Ok(())
                }
                other => Err(unexpected_payload("Rollback", other)),
            }
        }
        DesktopCommand::DecideInbox {
            proposal_id,
            approve,
        } => {
            let payload = send_ipc_request(
                socket_path,
                &IpcRequest::InboxDecide {
                    proposal_id,
                    approve,
                    note: None,
                },
            )
            .await?;
            let (decided_id, metrics) = match payload {
                IpcPayload::InboxDecided {
                    proposal,
                    system1_metrics,
                    ..
                } => (proposal.id, system1_metrics),
                other => return Err(unexpected_payload("InboxDecide", other)),
            };
            let proposals = fetch_inbox(socket_path).await?;
            emit_event(
                event_tx,
                egui_ctx,
                DesktopEvent::InboxAndSystem1 {
                    proposals,
                    metrics: Some(metrics),
                },
            );
            let verdict = if approve { "aprobada" } else { "rechazada" };
            emit_event(
                event_tx,
                egui_ctx,
                DesktopEvent::StatusMessage(format!("Propuesta {decided_id} {verdict}")),
            );
            Ok(())
        }
        DesktopCommand::DecideSkill { name, approve } => {
            let payload = send_ipc_request(
                socket_path,
                &IpcRequest::SkillDecide {
                    name,
                    approve,
                    note: None,
                },
            )
            .await?;
            let (skill, metrics) = match payload {
                IpcPayload::SkillDecided {
                    skill,
                    system1_metrics,
                } => (*skill, system1_metrics),
                other => return Err(unexpected_payload("SkillDecide", other)),
            };
            let skills = fetch_skills(socket_path).await?;
            emit_event(event_tx, egui_ctx, DesktopEvent::Skills(skills));
            if let Some(metrics) = metrics
                && let Ok(proposals) = fetch_inbox(socket_path).await
            {
                emit_event(
                    event_tx,
                    egui_ctx,
                    DesktopEvent::InboxAndSystem1 {
                        proposals,
                        metrics: Some(metrics),
                    },
                );
            }
            emit_event(
                event_tx,
                egui_ctx,
                DesktopEvent::StatusMessage(format!(
                    "Skill '{}' -> {}",
                    skill.manifest.name, skill.status
                )),
            );
            Ok(())
        }
        DesktopCommand::AnnotateDiff {
            session_id,
            file_path,
            line,
            comment,
        } => {
            let payload = send_ipc_request(
                socket_path,
                &IpcRequest::DiffAnnotate {
                    session_id,
                    file_path,
                    line,
                    comment,
                },
            )
            .await?;
            let ann = match payload {
                IpcPayload::DiffAnnotationAdded(ann) => *ann,
                other => return Err(unexpected_payload("DiffAnnotate", other)),
            };
            if let Ok(details) = fetch_session_details(socket_path, session_id).await {
                emit_event(event_tx, egui_ctx, details);
            }
            emit_event(
                event_tx,
                egui_ctx,
                DesktopEvent::StatusMessage(format!(
                    "Anotación añadida en {}:{}",
                    ann.file_path, ann.line
                )),
            );
            Ok(())
        }
        DesktopCommand::SendDiffReview(session_id) => {
            emit_event(
                event_tx,
                egui_ctx,
                DesktopEvent::StatusMessage(
                    "Enviando anotaciones de diff al agente...".to_string(),
                ),
            );
            let payload =
                send_ipc_request(socket_path, &IpcRequest::DiffReviewSend { session_id }).await?;
            let resolved = match payload {
                IpcPayload::DiffReviewCompleted {
                    annotations_resolved,
                    ..
                } => annotations_resolved,
                other => return Err(unexpected_payload("DiffReviewSend", other)),
            };
            refresh_after_agent_action(socket_path, session_id, event_tx, egui_ctx).await;
            emit_event(
                event_tx,
                egui_ctx,
                DesktopEvent::StatusMessage(format!(
                    "Revisión completada ({resolved} anotaciones resueltas)"
                )),
            );
            Ok(())
        }
        DesktopCommand::RunFanOut(spec) => {
            emit_event(
                event_tx,
                egui_ctx,
                DesktopEvent::StatusMessage("Ejecutando Fan-Out Best-of-N...".to_string()),
            );
            let payload = send_ipc_request(
                socket_path,
                &IpcRequest::FanOutRun {
                    spec: Box::new(spec),
                },
            )
            .await?;
            let report = match payload {
                IpcPayload::FanOutCompleted(report) => *report,
                other => return Err(unexpected_payload("FanOutRun", other)),
            };
            let winner = report.winner_label.clone();
            emit_event(event_tx, egui_ctx, DesktopEvent::FanOutCompleted(report));
            if let Ok(sessions) = fetch_sessions(socket_path).await {
                emit_event(event_tx, egui_ctx, DesktopEvent::Sessions(sessions));
            }
            emit_event(
                event_tx,
                egui_ctx,
                DesktopEvent::StatusMessage(format!(
                    "Fan-Out finalizado (ganador: {})",
                    winner.as_deref().unwrap_or("ninguno")
                )),
            );
            Ok(())
        }
        DesktopCommand::RunDag {
            session_id,
            pipeline_toml,
        } => {
            emit_event(
                event_tx,
                egui_ctx,
                DesktopEvent::StatusMessage("Ejecutando pipeline DAG...".to_string()),
            );
            let payload = send_ipc_request(
                socket_path,
                &IpcRequest::DagRun {
                    session_id,
                    pipeline_toml,
                },
            )
            .await?;
            let report = match payload {
                IpcPayload::DagCompleted(report) => *report,
                other => return Err(unexpected_payload("DagRun", other)),
            };
            let pipeline_name = report.pipeline_name.clone();
            let succeeded = report.succeeded;
            emit_event(event_tx, egui_ctx, DesktopEvent::DagCompleted(report));
            if let Ok(details) = fetch_session_details(socket_path, session_id).await {
                emit_event(event_tx, egui_ctx, details);
            }
            emit_event(
                event_tx,
                egui_ctx,
                DesktopEvent::StatusMessage(format!(
                    "Pipeline DAG '{pipeline_name}' {}",
                    if succeeded { "exitoso" } else { "con fallos" }
                )),
            );
            Ok(())
        }
        DesktopCommand::QueryMemory { repo_path, query } => {
            let req_query = IpcRequest::MemoryQuery {
                repo_path: repo_path.clone(),
                query,
                views: Vec::new(),
                max_nodes: Some(25),
                include_global: true,
            };
            let req_stats = IpcRequest::MemoryStats {
                repo_path: Some(repo_path),
            };
            let (query_res, stats_res) = tokio::join!(
                send_ipc_request(socket_path, &req_query),
                send_ipc_request(socket_path, &req_stats)
            );
            let nodes = match query_res? {
                IpcPayload::MemoryQueryResult { nodes, .. } => nodes,
                other => return Err(unexpected_payload("MemoryQuery", other)),
            };
            let stats = match stats_res {
                Ok(IpcPayload::MemoryStats(stats)) => Some(stats),
                _ => None,
            };
            let count = nodes.len();
            emit_event(
                event_tx,
                egui_ctx,
                DesktopEvent::MemoryQueryResult { nodes, stats },
            );
            emit_event(
                event_tx,
                egui_ctx,
                DesktopEvent::StatusMessage(format!("Context Graph: {count} nodos recuperados")),
            );
            Ok(())
        }
        DesktopCommand::SyncVault => {
            let payload = send_ipc_request(socket_path, &IpcRequest::MemorySyncVault).await?;
            let report = match payload {
                IpcPayload::VaultSynced(report) => report,
                other => return Err(unexpected_payload("MemorySyncVault", other)),
            };
            emit_event(
                event_tx,
                egui_ctx,
                DesktopEvent::StatusMessage(format!(
                    "Vault Obsidian sincronizada: {} exportados, {} importados ({})",
                    report.exported_files,
                    report.imported_updates,
                    report.vault_path.display()
                )),
            );
            Ok(())
        }
        DesktopCommand::DiscoverDesignTargets(cdp_http_url) => {
            let payload =
                send_ipc_request(socket_path, &IpcRequest::DesignTargets { cdp_http_url }).await?;
            let targets = match payload {
                IpcPayload::DesignTargets(targets) => targets,
                other => return Err(unexpected_payload("DesignTargets", other)),
            };
            let count = targets.len();
            emit_event(event_tx, egui_ctx, DesktopEvent::DesignTargets(targets));
            emit_event(
                event_tx,
                egui_ctx,
                DesktopEvent::StatusMessage(format!("CDP: {count} targets descubiertos")),
            );
            Ok(())
        }
        DesktopCommand::InspectDesign {
            ws_url,
            selector,
            session_id,
            instruction,
        } => {
            let payload = send_ipc_request(
                socket_path,
                &IpcRequest::DesignInspect {
                    cdp_ws_url: ws_url,
                    selector,
                    session_id,
                    instruction,
                },
            )
            .await?;
            let (snapshot, prompt_response) = match payload {
                IpcPayload::DesignInspected {
                    snapshot,
                    prompt_response,
                } => (*snapshot, prompt_response),
                other => return Err(unexpected_payload("DesignInspect", other)),
            };
            let has_prompt_reply = prompt_response.is_some();
            emit_event(
                event_tx,
                egui_ctx,
                DesktopEvent::DesignSnapshot {
                    snapshot,
                    prompt_response,
                },
            );
            if has_prompt_reply
                && let Some(sid) = session_id
                && let Ok(details) = fetch_session_details(socket_path, sid).await
            {
                emit_event(event_tx, egui_ctx, details);
            }
            emit_event(
                event_tx,
                egui_ctx,
                DesktopEvent::StatusMessage("Instantánea DOM capturada vía CDP".to_string()),
            );
            Ok(())
        }
        DesktopCommand::ListExternalIssues {
            provider,
            target,
            secret_name,
            api_base,
        } => {
            let payload = send_ipc_request(
                socket_path,
                &IpcRequest::ConnectorListIssues {
                    provider,
                    target,
                    secret_name,
                    api_base_url: api_base,
                    limit: Some(25),
                },
            )
            .await?;
            let issues = match payload {
                IpcPayload::ExternalIssues(issues) => issues,
                other => return Err(unexpected_payload("ConnectorListIssues", other)),
            };
            let count = issues.len();
            emit_event(event_tx, egui_ctx, DesktopEvent::ExternalIssues(issues));
            emit_event(
                event_tx,
                egui_ctx,
                DesktopEvent::StatusMessage(format!(
                    "Conector {provider}: {count} incidencias cargadas"
                )),
            );
            Ok(())
        }
        DesktopCommand::RemoteRefresh => {
            let snapshot = fetch_remote_snapshot(socket_path).await?;
            emit_event(event_tx, egui_ctx, snapshot);
            emit_event(
                event_tx,
                egui_ctx,
                DesktopEvent::StatusMessage("Estado remoto E2EE actualizado".to_string()),
            );
            Ok(())
        }
        DesktopCommand::RemoteStartPairing => {
            let payload = send_ipc_request(
                socket_path,
                &IpcRequest::RemoteStartPairing {
                    ttl_secs: Some(300),
                },
            )
            .await?;
            let ticket = match payload {
                IpcPayload::RemotePairingStarted(ticket) => *ticket,
                other => return Err(unexpected_payload("RemoteStartPairing", other)),
            };
            emit_event(event_tx, egui_ctx, DesktopEvent::PairingTicket(ticket));
            emit_event(
                event_tx,
                egui_ctx,
                DesktopEvent::StatusMessage("Ticket de emparejamiento E2EE generado".to_string()),
            );
            Ok(())
        }
        DesktopCommand::RemoteRevokeDevice(device_id) => {
            let payload = send_ipc_request(
                socket_path,
                &IpcRequest::RemoteRevokeDevice {
                    device_id: device_id.clone(),
                },
            )
            .await?;
            match payload {
                IpcPayload::RemoteDeviceRevoked { device_id: revoked } => {
                    if let Ok(snapshot) = fetch_remote_snapshot(socket_path).await {
                        emit_event(event_tx, egui_ctx, snapshot);
                    }
                    emit_event(
                        event_tx,
                        egui_ctx,
                        DesktopEvent::StatusMessage(format!(
                            "Dispositivo remoto '{revoked}' revocado"
                        )),
                    );
                    Ok(())
                }
                other => Err(unexpected_payload("RemoteRevokeDevice", other)),
            }
        }
        DesktopCommand::PickFileDialog { initial_dir } => {
            handle_native_dialog(
                false,
                tokio::task::spawn_blocking(move || pick_file_native(initial_dir.as_deref())),
                DesktopEvent::FilePicked,
                event_tx,
                egui_ctx,
            )
            .await
        }
        DesktopCommand::PickFolderDialog { initial_dir } => {
            handle_native_dialog(
                true,
                tokio::task::spawn_blocking(move || pick_folder_native(initial_dir.as_deref())),
                DesktopEvent::FolderPicked,
                event_tx,
                egui_ctx,
            )
            .await
        }
        DesktopCommand::SaveFileDialog {
            editor_id,
            initial_dir,
            default_name,
        } => {
            handle_native_dialog(
                false,
                tokio::task::spawn_blocking(move || {
                    save_file_native(initial_dir.as_deref(), default_name.as_deref())
                }),
                move |path| DesktopEvent::SaveFilePicked { editor_id, path },
                event_tx,
                egui_ctx,
            )
            .await
        }
        DesktopCommand::VoiceProbe(settings) => {
            let diag = tokio::task::spawn_blocking(move || probe_voice_environment(&settings))
                .await
                .context("Error ejecutando sondeo de entorno de voz")?;
            let notes_count = diag.notes.len();
            emit_event(
                event_tx,
                egui_ctx,
                DesktopEvent::VoiceDiagnosticsReady(diag),
            );
            let msg = if notes_count == 0 {
                "Entorno de voz verificado sin incidencias".to_string()
            } else {
                format!("Diagnóstico de voz completado ({notes_count} advertencias)")
            };
            emit_event(event_tx, egui_ctx, DesktopEvent::StatusMessage(msg));
            Ok(())
        }
        DesktopCommand::VoiceStartRecording(settings) => {
            if let Some(prev) = media.recording.take() {
                let _ = tokio::task::spawn_blocking(move || prev.stop()).await;
                emit_event(
                    event_tx,
                    egui_ctx,
                    DesktopEvent::VoiceRecordingChanged(false),
                );
            }
            let wav_path = next_temp_wav_path("corvus-stt");
            let rec = tokio::task::spawn_blocking(move || {
                ActiveRecording::start_recording(&settings, wav_path)
            })
            .await
            .context("Error lanzando grabación de voz")??;
            media.recording = Some(rec);
            emit_event(
                event_tx,
                egui_ctx,
                DesktopEvent::VoiceRecordingChanged(true),
            );
            emit_event(
                event_tx,
                egui_ctx,
                DesktopEvent::StatusMessage("Grabando audio desde micrófono...".to_string()),
            );
            Ok(())
        }
        DesktopCommand::VoiceStopAndTranscribe(settings) => {
            let Some(rec) = media.recording.take() else {
                emit_event(
                    event_tx,
                    egui_ctx,
                    DesktopEvent::VoiceRecordingChanged(false),
                );
                return Err(anyhow!("No hay ninguna grabación de voz activa."));
            };
            emit_event(
                event_tx,
                egui_ctx,
                DesktopEvent::StatusMessage("Deteniendo grabación y transcribiendo...".to_string()),
            );
            let stop_res = tokio::task::spawn_blocking(move || rec.stop())
                .await
                .context("Error esperando cierre del grabador de audio")?;
            emit_event(
                event_tx,
                egui_ctx,
                DesktopEvent::VoiceRecordingChanged(false),
            );
            let wav_path = stop_res?;
            let auto_send = settings.auto_send_after_stt;
            let wav_cleanup = wav_path.clone();

            let transcribe_res =
                tokio::task::spawn_blocking(move || transcribe_wav(&wav_path, &settings))
                    .await
                    .context("Error ejecutando tarea de transcripción Whisper");
            let _ = std::fs::remove_file(&wav_cleanup);

            let text = transcribe_res??;
            emit_event(
                event_tx,
                egui_ctx,
                DesktopEvent::VoiceTranscribed { text, auto_send },
            );
            Ok(())
        }
        DesktopCommand::VoiceSpeak { text, settings } => {
            if text.trim().is_empty() {
                return Err(anyhow!("No hay texto para sintetizar con Piper."));
            }
            spawn_tts_playback(media, text, *settings, event_tx, egui_ctx);
            Ok(())
        }
        DesktopCommand::VoiceStopPlayback => {
            stop_playback_and_notify(media, event_tx, egui_ctx);
            emit_event(
                event_tx,
                egui_ctx,
                DesktopEvent::StatusMessage("Reproducción de voz detenida".to_string()),
            );
            Ok(())
        }
    }
}

async fn handle_refresh_all(
    socket_path: &Path,
    selected_session: Option<SessionId>,
    repo_path: Option<PathBuf>,
    event_tx: &Sender<DesktopEvent>,
    egui_ctx: Option<&egui::Context>,
) -> Result<()> {
    emit_event(
        event_tx,
        egui_ctx,
        DesktopEvent::StatusMessage("Sincronizando con corvusd...".to_string()),
    );

    let health = match send_ipc_request(socket_path, &IpcRequest::Health).await? {
        IpcPayload::Health(health) => health,
        other => return Err(unexpected_payload("Health", other)),
    };
    emit_event(event_tx, egui_ctx, DesktopEvent::Health(health));

    let (sessions_res, inbox_res, sys1_res, skills_res) = tokio::join!(
        fetch_sessions(socket_path),
        fetch_inbox(socket_path),
        fetch_system1_metrics(socket_path),
        fetch_skills(socket_path),
    );

    let sessions = sessions_res?;
    let active_session = selected_session
        .filter(|id| sessions.iter().any(|s| s.session_id == *id))
        .or_else(|| sessions.first().map(|s| s.session_id));
    let effective_repo = repo_path.or_else(|| {
        active_session
            .and_then(|id| sessions.iter().find(|s| s.session_id == id))
            .map(|s| s.repo_path.clone())
    });

    emit_event(event_tx, egui_ctx, DesktopEvent::Sessions(sessions));

    if let Ok(proposals) = inbox_res {
        emit_event(
            event_tx,
            egui_ctx,
            DesktopEvent::InboxAndSystem1 {
                proposals,
                metrics: sys1_res.ok(),
            },
        );
    }

    if let Ok(skills) = skills_res {
        emit_event(event_tx, egui_ctx, DesktopEvent::Skills(skills));
    }

    if let Some(session_id) = active_session
        && let Ok(details) = fetch_session_details(socket_path, session_id).await
    {
        emit_event(event_tx, egui_ctx, details);
    }

    if let Ok(IpcPayload::MemoryStats(stats)) = send_ipc_request(
        socket_path,
        &IpcRequest::MemoryStats {
            repo_path: effective_repo,
        },
    )
    .await
    {
        emit_event(event_tx, egui_ctx, DesktopEvent::MemoryStats(stats));
    }

    if let Ok(remote) = fetch_remote_snapshot(socket_path).await {
        emit_event(event_tx, egui_ctx, remote);
    }

    emit_event(
        event_tx,
        egui_ctx,
        DesktopEvent::StatusMessage("Sincronizado con corvusd".to_string()),
    );
    Ok(())
}

async fn refresh_after_agent_action(
    socket_path: &Path,
    session_id: SessionId,
    event_tx: &Sender<DesktopEvent>,
    egui_ctx: Option<&egui::Context>,
) {
    let (details_res, inbox_res, sys1_res, skills_res) = tokio::join!(
        fetch_session_details(socket_path, session_id),
        fetch_inbox(socket_path),
        fetch_system1_metrics(socket_path),
        fetch_skills(socket_path),
    );
    if let Ok(details) = details_res {
        emit_event(event_tx, egui_ctx, details);
    }
    if let Ok(proposals) = inbox_res {
        emit_event(
            event_tx,
            egui_ctx,
            DesktopEvent::InboxAndSystem1 {
                proposals,
                metrics: sys1_res.ok(),
            },
        );
    }
    if let Ok(skills) = skills_res {
        emit_event(event_tx, egui_ctx, DesktopEvent::Skills(skills));
    }
}

async fn fetch_sessions(socket_path: &Path) -> Result<Vec<SessionSummary>> {
    match send_ipc_request(socket_path, &IpcRequest::ListSessions).await? {
        IpcPayload::Sessions(sessions) => Ok(sessions),
        other => Err(unexpected_payload("ListSessions", other)),
    }
}

async fn fetch_inbox(socket_path: &Path) -> Result<Vec<InboxProposal>> {
    match send_ipc_request(socket_path, &IpcRequest::InboxList { status: None }).await? {
        IpcPayload::InboxProposals(proposals) => Ok(proposals),
        other => Err(unexpected_payload("InboxList", other)),
    }
}

async fn fetch_system1_metrics(socket_path: &Path) -> Result<SystemOneMetrics> {
    match send_ipc_request(socket_path, &IpcRequest::SystemOneStatus).await? {
        IpcPayload::SystemOneMetrics(metrics) => Ok(metrics),
        other => Err(unexpected_payload("SystemOneStatus", other)),
    }
}

async fn fetch_skills(socket_path: &Path) -> Result<Vec<SkillRecord>> {
    match send_ipc_request(socket_path, &IpcRequest::SkillList { status: None }).await? {
        IpcPayload::Skills(skills) => Ok(skills),
        other => Err(unexpected_payload("SkillList", other)),
    }
}

async fn fetch_session_details(socket_path: &Path, session_id: SessionId) -> Result<DesktopEvent> {
    let req_events = IpcRequest::GetEvents {
        session_id,
        limit: Some(200),
    };
    let req_diff = IpcRequest::GetDiff { session_id };
    let req_ann = IpcRequest::DiffAnnotationsList {
        session_id,
        unresolved_only: false,
    };
    let req_cp = IpcRequest::ListCheckpoints { session_id };

    let (events_res, diff_res, ann_res, cp_res) = tokio::try_join!(
        send_ipc_request(socket_path, &req_events),
        send_ipc_request(socket_path, &req_diff),
        send_ipc_request(socket_path, &req_ann),
        send_ipc_request(socket_path, &req_cp),
    )?;

    let events = match events_res {
        IpcPayload::Events(events) => events,
        other => return Err(unexpected_payload("GetEvents", other)),
    };
    let diff = match diff_res {
        IpcPayload::Diff(diff) => diff,
        other => return Err(unexpected_payload("GetDiff", other)),
    };
    let annotations = match ann_res {
        IpcPayload::DiffAnnotations(annotations) => annotations,
        other => return Err(unexpected_payload("DiffAnnotationsList", other)),
    };
    let checkpoints = match cp_res {
        IpcPayload::Checkpoints(checkpoints) => checkpoints,
        other => return Err(unexpected_payload("ListCheckpoints", other)),
    };

    Ok(DesktopEvent::SessionDetails {
        session_id,
        events,
        diff,
        annotations,
        checkpoints,
    })
}

async fn fetch_remote_snapshot(socket_path: &Path) -> Result<DesktopEvent> {
    let (status_res, devices_res, alerts_res) = tokio::try_join!(
        send_ipc_request(socket_path, &IpcRequest::RemoteStatus),
        send_ipc_request(socket_path, &IpcRequest::RemoteListDevices),
        send_ipc_request(socket_path, &IpcRequest::RemoteListAlerts),
    )?;

    let status = match status_res {
        IpcPayload::RemoteStatus(status) => *status,
        other => return Err(unexpected_payload("RemoteStatus", other)),
    };
    let devices = match devices_res {
        IpcPayload::RemoteDevices(devices) => devices,
        other => return Err(unexpected_payload("RemoteListDevices", other)),
    };
    let alerts = match alerts_res {
        IpcPayload::RemoteAlerts(alerts) => alerts,
        other => return Err(unexpected_payload("RemoteListAlerts", other)),
    };

    Ok(DesktopEvent::RemoteSnapshot {
        status,
        devices,
        alerts,
    })
}

async fn ensure_daemon_and_emit(
    socket_path: &Path,
    event_tx: &Sender<DesktopEvent>,
    egui_ctx: Option<&egui::Context>,
    emit_already_running: bool,
) -> Result<()> {
    emit_event(
        event_tx,
        egui_ctx,
        DesktopEvent::StatusMessage("Comprobando daemon corvusd...".to_string()),
    );
    let status = ensure_corvusd_running(socket_path).await?;
    if emit_already_running || matches!(status, DaemonBootStatus::AutoStarted { .. }) {
        emit_event(event_tx, egui_ctx, DesktopEvent::DaemonBooted(status));
    }
    Ok(())
}

async fn create_session_via_ipc(
    socket_path: &Path,
    repo_path: PathBuf,
    model: String,
    profile: CapabilityProfile,
    event_tx: &Sender<DesktopEvent>,
    egui_ctx: Option<&egui::Context>,
) -> Result<SessionSummary> {
    emit_event(
        event_tx,
        egui_ctx,
        DesktopEvent::StatusMessage("Creando sesión aislada en worktree...".to_string()),
    );
    let payload = send_ipc_request(
        socket_path,
        &IpcRequest::CreateSession {
            repo_path,
            branch_name: None,
            model,
            profile,
            network_policy: NetworkPolicy::DenyAll,
        },
    )
    .await?;
    match payload {
        IpcPayload::SessionCreated(summary) => Ok(summary),
        other => Err(unexpected_payload("CreateSession", other)),
    }
}

async fn send_prompt_via_ipc(
    socket_path: &Path,
    session_id: SessionId,
    prompt: String,
    event_tx: &Sender<DesktopEvent>,
    egui_ctx: Option<&egui::Context>,
) -> Result<(String, String)> {
    emit_event(
        event_tx,
        egui_ctx,
        DesktopEvent::StatusMessage("Ejecutando turno de agente...".to_string()),
    );
    let payload =
        send_ipc_request(socket_path, &IpcRequest::SendPrompt { session_id, prompt }).await?;
    match payload {
        IpcPayload::PromptCompleted {
            response,
            iterations,
            total_tokens,
            tripped_breaker,
            ..
        } => {
            let msg = match tripped_breaker {
                Some(breaker) => format!(
                    "Prompt completado con breaker ({breaker}): {iterations} iter., {total_tokens} tok"
                ),
                None => format!("Prompt completado: {iterations} iter., {total_tokens} tok"),
            };
            Ok((response, msg))
        }
        other => Err(unexpected_payload("SendPrompt", other)),
    }
}

async fn handle_native_dialog(
    is_dir: bool,
    task: tokio::task::JoinHandle<Result<Option<PathBuf>>>,
    on_picked: impl FnOnce(PathBuf) -> DesktopEvent,
    event_tx: &Sender<DesktopEvent>,
    egui_ctx: Option<&egui::Context>,
) -> Result<()> {
    match task
        .await
        .context("Error ejecutando diálogo nativo de archivos")?
    {
        Ok(Some(path)) => {
            emit_event(event_tx, egui_ctx, on_picked(path));
        }
        Ok(None) => {
            emit_event(
                event_tx,
                egui_ctx,
                DesktopEvent::StatusMessage("Selección cancelada".to_string()),
            );
        }
        Err(err) => {
            emit_event(
                event_tx,
                egui_ctx,
                DesktopEvent::OpenPathModalRequested {
                    is_dir,
                    reason: format!("{err:#}"),
                },
            );
        }
    }
    Ok(())
}

fn spawn_tts_playback(
    media: &WorkerMediaState,
    text: String,
    settings: VoiceSettings,
    event_tx: &Sender<DesktopEvent>,
    egui_ctx: Option<&egui::Context>,
) {
    let playback = Arc::clone(&media.playback);
    let playback_gen = Arc::clone(&media.playback_gen);
    let my_gen = playback_gen.fetch_add(1, Ordering::SeqCst) + 1;

    let prev_child = {
        let mut guard = playback.lock().unwrap_or_else(|e| e.into_inner());
        guard.take()
    };
    if let Some(mut child) = prev_child {
        let _ = child.kill();
        let _ = child.wait();
    }

    let event_tx = event_tx.clone();
    let egui_ctx = egui_ctx.cloned();
    emit_event(
        &event_tx,
        egui_ctx.as_ref(),
        DesktopEvent::VoiceSpeakingChanged(true),
    );

    tokio::spawn(async move {
        let wav_path = next_temp_wav_path("corvus-tts");
        let wav_for_block = wav_path.clone();

        let synth_res = tokio::task::spawn_blocking(move || {
            synthesize_with_piper(&text, &settings, &wav_for_block)?;
            spawn_audio_playback(&wav_for_block, &settings)
        })
        .await;

        let child = match synth_res {
            Ok(Ok(child)) => child,
            Ok(Err(err)) => {
                let _ = std::fs::remove_file(&wav_path);
                if playback_gen.load(Ordering::SeqCst) == my_gen {
                    emit_event(
                        &event_tx,
                        egui_ctx.as_ref(),
                        DesktopEvent::VoiceSpeakingChanged(false),
                    );
                    emit_event(
                        &event_tx,
                        egui_ctx.as_ref(),
                        DesktopEvent::Error(format!("{err:#}")),
                    );
                }
                return;
            }
            Err(join_err) => {
                let _ = std::fs::remove_file(&wav_path);
                if playback_gen.load(Ordering::SeqCst) == my_gen {
                    emit_event(
                        &event_tx,
                        egui_ctx.as_ref(),
                        DesktopEvent::VoiceSpeakingChanged(false),
                    );
                    emit_event(
                        &event_tx,
                        egui_ctx.as_ref(),
                        DesktopEvent::Error(format!("Error en tarea TTS: {join_err}")),
                    );
                }
                return;
            }
        };

        if playback_gen.load(Ordering::SeqCst) != my_gen {
            let mut cancelled = child;
            let _ = cancelled.kill();
            let _ = cancelled.wait();
            let _ = std::fs::remove_file(&wav_path);
            return;
        }

        {
            let mut guard = playback.lock().unwrap_or_else(|e| e.into_inner());
            *guard = Some(child);
        }

        loop {
            if playback_gen.load(Ordering::SeqCst) != my_gen {
                break;
            }
            let finished = {
                let mut guard = playback.lock().unwrap_or_else(|e| e.into_inner());
                match guard.as_mut() {
                    Some(running) => match running.try_wait() {
                        Ok(Some(_)) | Err(_) => {
                            *guard = None;
                            true
                        }
                        Ok(None) => false,
                    },
                    None => true,
                }
            };
            if finished {
                break;
            }
            tokio::time::sleep(Duration::from_millis(40)).await;
        }

        let _ = std::fs::remove_file(&wav_path);
        if playback_gen.load(Ordering::SeqCst) == my_gen {
            emit_event(
                &event_tx,
                egui_ctx.as_ref(),
                DesktopEvent::VoiceSpeakingChanged(false),
            );
        }
    });
}

fn stop_playback_and_notify(
    media: &WorkerMediaState,
    event_tx: &Sender<DesktopEvent>,
    egui_ctx: Option<&egui::Context>,
) {
    media.playback_gen.fetch_add(1, Ordering::SeqCst);
    let child_opt = {
        let mut guard = media.playback.lock().unwrap_or_else(|e| e.into_inner());
        guard.take()
    };
    if let Some(mut child) = child_opt {
        let _ = child.kill();
        let _ = child.wait();
    }
    emit_event(
        event_tx,
        egui_ctx,
        DesktopEvent::VoiceSpeakingChanged(false),
    );
}

fn next_temp_wav_path(prefix: &str) -> PathBuf {
    let seq = IPC_TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    std::env::temp_dir().join(format!("{prefix}-{}-{nanos}-{seq}.wav", std::process::id()))
}

fn unexpected_payload(op: &str, payload: IpcPayload) -> anyhow::Error {
    anyhow!("Respuesta IPC inesperada para `{op}`: {payload:?}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    use chrono::Utc;
    use corvus_core::{AgentEvent, SessionStatus};
    use tempfile::TempDir;
    use tokio::net::UnixListener;

    async fn spawn_mock_daemon(
        socket_path: PathBuf,
        handler: impl Fn(IpcRequest) -> IpcResponse + Send + Sync + 'static,
    ) -> tokio::task::JoinHandle<()> {
        let listener = UnixListener::bind(&socket_path).expect("bind mock socket");
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let (reader, mut writer) = stream.into_split();
                let mut lines = BufReader::new(reader);
                let mut raw = String::new();
                if lines.read_line(&mut raw).await.unwrap_or(0) == 0 {
                    continue;
                }
                let req: IpcRequest = serde_json::from_str(raw.trim()).expect("request válido");
                let resp = handler(req);
                let mut out = serde_json::to_string(&resp).expect("response válido");
                out.push('\n');
                let _ = writer.write_all(out.as_bytes()).await;
                let _ = writer.flush().await;
            }
        })
    }

    #[tokio::test]
    async fn send_chat_prompt_creates_binds_session_and_handles_stop_daemon() {
        let tmp = TempDir::new().expect("tempdir");
        let sock = tmp.path().join("chat-daemon.sock");
        let sock_copy = sock.clone();
        let created_sid = SessionId::new();
        let now = Utc::now();

        let server = spawn_mock_daemon(sock.clone(), move |req| match req {
            IpcRequest::Ping => IpcResponse::ok(IpcPayload::Pong),
            IpcRequest::Health => IpcResponse::ok(IpcPayload::Health(HealthStatus {
                version: "0.1.0".to_string(),
                pid: 321,
                socket_path: sock_copy.clone(),
                git_available: true,
                bwrap_available: true,
                ollama_reachable: true,
                active_sessions: 1,
            })),
            IpcRequest::CreateSession {
                repo_path,
                model,
                profile,
                ..
            } => IpcResponse::ok(IpcPayload::SessionCreated(SessionSummary {
                session_id: created_sid,
                repo_path,
                worktree_path: PathBuf::from("/tmp/wt-chat"),
                branch_name: "corvus/chat-1".to_string(),
                model,
                profile,
                network_policy: NetworkPolicy::DenyAll,
                status: SessionStatus::Active,
                created_at: now,
            })),
            IpcRequest::SendPrompt { prompt, .. } => IpcResponse::ok(IpcPayload::PromptCompleted {
                session_id: created_sid,
                response: format!("Respuesta a: {prompt}"),
                iterations: 1,
                total_tokens: 45,
                tripped_breaker: None,
                diff: DiffSummary::default(),
            }),
            IpcRequest::GetEvents { .. } => IpcResponse::ok(IpcPayload::Events(vec![
                AgentEventEnvelope::new(
                    created_sid,
                    AgentEvent::PromptSubmitted {
                        prompt: "hola".to_string(),
                    },
                ),
                AgentEventEnvelope::new(
                    created_sid,
                    AgentEvent::AssistantMessage {
                        content: "Respuesta a: hola".to_string(),
                        tokens_used: 45,
                    },
                ),
            ])),
            IpcRequest::GetDiff { .. } => IpcResponse::ok(IpcPayload::Diff(DiffSummary::default())),
            IpcRequest::DiffAnnotationsList { .. } => {
                IpcResponse::ok(IpcPayload::DiffAnnotations(Vec::new()))
            }
            IpcRequest::ListCheckpoints { .. } => {
                IpcResponse::ok(IpcPayload::Checkpoints(Vec::new()))
            }
            IpcRequest::ListSessions => IpcResponse::ok(IpcPayload::Sessions(Vec::new())),
            IpcRequest::InboxList { .. } => IpcResponse::ok(IpcPayload::InboxProposals(Vec::new())),
            IpcRequest::SystemOneStatus => {
                IpcResponse::ok(IpcPayload::SystemOneMetrics(SystemOneMetrics {
                    total_decisions: 0,
                    labeled_examples: 0,
                    accuracy: 0.0,
                    brier_score: 0.0,
                    model_version: 1,
                    last_trained_at: None,
                }))
            }
            IpcRequest::SkillList { .. } => IpcResponse::ok(IpcPayload::Skills(Vec::new())),
            IpcRequest::MemoryStats { .. } => {
                IpcResponse::ok(IpcPayload::MemoryStats(GraphStats {
                    total_nodes: 0,
                    active_nodes: 0,
                    superseded_nodes: 0,
                    total_edges: 0,
                    project_nodes: 0,
                    global_nodes: 0,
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
            IpcRequest::Shutdown => IpcResponse::ok(IpcPayload::ShuttingDown),
            _ => IpcResponse::err("UNHANDLED", "no manejado"),
        })
        .await;

        let (tx, rx) = mpsc::channel();
        let bridge = DesktopBridge::connect_with_options(sock, tx, None, true)
            .expect("conectar bridge con auto_start");

        assert!(bridge.send(DesktopCommand::EnsureDaemonAndRefresh {
            selected_session: None,
            repo_path: None,
        }));
        assert!(bridge.send(DesktopCommand::SendChatPrompt {
            chat_id: 1,
            session_id: None,
            repo_path: tmp.path().to_path_buf(),
            model: "gemma4:e4b-it-qat".to_string(),
            profile: CapabilityProfile::LocalCompact,
            prompt: "hola".to_string(),
            auto_speak: false,
            voice_settings: Box::default(),
        }));
        assert!(bridge.send(DesktopCommand::VoiceProbe(Box::default())));
        assert!(bridge.send(DesktopCommand::StopDaemon));

        let mut saw_booted = false;
        let mut saw_bound = false;
        let mut saw_finished = false;
        let mut saw_voice_diag = false;
        let mut saw_health_cleared = false;

        let deadline = tokio::time::Instant::now() + Duration::from_secs(4);
        while tokio::time::Instant::now() < deadline {
            while let Ok(ev) = rx.try_recv() {
                match ev {
                    DesktopEvent::DaemonBooted(DaemonBootStatus::AlreadyRunning) => {
                        saw_booted = true;
                    }
                    DesktopEvent::ChatBoundToSession {
                        chat_id: 1,
                        session_id,
                    } if session_id == created_sid => {
                        saw_bound = true;
                    }
                    DesktopEvent::ChatPromptFinished {
                        chat_id: 1,
                        response,
                    } if response == "Respuesta a: hola" => {
                        saw_finished = true;
                    }
                    DesktopEvent::VoiceDiagnosticsReady(_) => {
                        saw_voice_diag = true;
                    }
                    DesktopEvent::HealthCleared => {
                        saw_health_cleared = true;
                    }
                    _ => {}
                }
            }
            if saw_booted && saw_bound && saw_finished && saw_voice_diag && saw_health_cleared {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        assert!(saw_booted);
        assert!(saw_bound);
        assert!(saw_finished);
        assert!(saw_voice_diag);
        assert!(saw_health_cleared);

        server.abort();
    }
}
