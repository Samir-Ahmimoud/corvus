//! Cliente IPC JSON-lines y puente asíncrono entre `egui` y `corvusd`.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;
use std::thread::{self, JoinHandle};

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

/// Comandos emitidos desde la interfaz `egui` hacia el hilo Tokio de fondo.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DesktopCommand {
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
}

/// Eventos tipados enviados desde el hilo Tokio hacia el estado de la UI.
#[derive(Debug, Clone)]
pub enum DesktopEvent {
    StatusMessage(String),
    Busy(bool),
    Health(HealthStatus),
    Sessions(Vec<SessionSummary>),
    SessionCreated(SessionSummary),
    SessionDetails {
        session_id: SessionId,
        events: Vec<AgentEventEnvelope>,
        diff: DiffSummary,
        annotations: Vec<DiffAnnotation>,
        checkpoints: Vec<CheckpointInfo>,
    },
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
    pub fn connect(
        socket_path: PathBuf,
        event_tx: Sender<DesktopEvent>,
        egui_ctx: Option<egui::Context>,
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
                    while let Some(cmd) = cmd_rx.recv().await {
                        process_command(&worker_socket, cmd, &event_tx, egui_ctx.as_ref()).await;
                    }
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

/// Envía una petición [`IpcRequest`] a `corvusd` usando el protocolo JSON-lines sobre Unix socket.
pub async fn send_ipc_request(socket_path: &Path, req: &IpcRequest) -> Result<IpcPayload> {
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
) {
    emit_event(event_tx, egui_ctx, DesktopEvent::Busy(true));
    if let Err(err) = dispatch_command(socket_path, cmd, event_tx, egui_ctx).await {
        emit_event(event_tx, egui_ctx, DesktopEvent::Error(format!("{err:#}")));
    }
    emit_event(event_tx, egui_ctx, DesktopEvent::Busy(false));
}

async fn dispatch_command(
    socket_path: &Path,
    cmd: DesktopCommand,
    event_tx: &Sender<DesktopEvent>,
    egui_ctx: Option<&egui::Context>,
) -> Result<()> {
    match cmd {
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
            let summary = match payload {
                IpcPayload::SessionCreated(summary) => summary,
                other => return Err(unexpected_payload("CreateSession", other)),
            };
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
            emit_event(
                event_tx,
                egui_ctx,
                DesktopEvent::StatusMessage("Ejecutando turno de agente...".to_string()),
            );
            let payload =
                send_ipc_request(socket_path, &IpcRequest::SendPrompt { session_id, prompt })
                    .await?;
            let msg = match payload {
                IpcPayload::PromptCompleted {
                    iterations,
                    total_tokens,
                    tripped_breaker,
                    ..
                } => match tripped_breaker {
                    Some(breaker) => format!(
                        "Prompt completado con breaker ({breaker}): {iterations} iter., {total_tokens} tok"
                    ),
                    None => format!("Prompt completado: {iterations} iter., {total_tokens} tok"),
                },
                other => return Err(unexpected_payload("SendPrompt", other)),
            };
            refresh_after_agent_action(socket_path, session_id, event_tx, egui_ctx).await;
            emit_event(event_tx, egui_ctx, DesktopEvent::StatusMessage(msg));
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

fn unexpected_payload(op: &str, payload: IpcPayload) -> anyhow::Error {
    anyhow!("Respuesta IPC inesperada para `{op}`: {payload:?}")
}
