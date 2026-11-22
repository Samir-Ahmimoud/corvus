//! Binario CLI y TUI `corvus` para interactuar con el daemon `corvusd`.

mod client;
mod doctor;
mod tui;

use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use corvus_core::{
    AgentEvent, CapabilityProfile, CheckpointId, FileChangeStatus, GraphView, InboxProposalStatus,
    MemoryLayer, MemoryScope, NetworkPolicy, SessionId, SystemOneMetrics, default_socket_path,
};
use tracing_subscriber::EnvFilter;

use crate::client::{IpcClient, MemoryAddInput};

const DEFAULT_MODEL: &str = "gemma4:e4b-it-qat";
const DEFAULT_OLLAMA_URL: &str = "http://127.0.0.1:11434";
const DAEMON_START_TIMEOUT: Duration = Duration::from_secs(3);
const DAEMON_POLL_INTERVAL: Duration = Duration::from_millis(100);

/// Cliente CLI y TUI para el Entorno de Desarrollo Agéntico (ADE) Zero-Trust `corvus`.
#[derive(Debug, Parser)]
#[command(name = "corvus", version, about = "Cliente CLI y TUI para corvusd")]
struct Cli {
    /// Ruta al Unix Domain Socket de `corvusd`.
    #[arg(long, global = true, value_name = "PATH")]
    socket: Option<PathBuf>,

    /// URL base del servidor local o remoto de Ollama.
    #[arg(long, global = true, value_name = "URL")]
    ollama_url: Option<String>,

    #[command(subcommand)]
    command: Commands,
}

impl Cli {
    fn effective_socket_path(&self) -> PathBuf {
        self.socket.clone().unwrap_or_else(default_socket_path)
    }

    fn effective_ollama_url(&self) -> &str {
        self.ollama_url.as_deref().unwrap_or(DEFAULT_OLLAMA_URL)
    }
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Verifica el entorno local (kernel, Git, bwrap, Ollama y corvusd).
    Doctor,

    /// Gestiona el ciclo de vida del daemon `corvusd`.
    Daemon {
        #[command(subcommand)]
        command: DaemonCommand,
    },

    /// Crea y administra sesiones aisladas en Git worktrees.
    Session {
        #[command(subcommand)]
        command: SessionCommand,
    },

    /// Administra secretos de la bóveda secretless sin exponer valores al LLM/sandbox.
    Vault {
        #[command(subcommand)]
        command: VaultCommand,
    },

    /// Consulta, añade, corrige y sincroniza memoria en el Context Graph temporal.
    Memory {
        #[command(subcommand)]
        command: MemoryCommand,
    },

    /// Revisa, aprueba o rechaza propuestas del Inbox de aprendizaje (1 tecla / CLI).
    Inbox {
        #[command(subcommand)]
        command: InboxCommand,
    },

    /// Inspecciona y entrena el plano de decisiones local System-One.
    System1 {
        #[command(subcommand)]
        command: System1Command,
    },

    /// Inicia la interfaz interactiva en terminal (TUI).
    Tui {
        /// Modelo LLM por defecto al crear sesiones nuevas desde la TUI.
        #[arg(long, default_value = DEFAULT_MODEL, value_name = "MODEL")]
        model: String,
    },
}

#[derive(Debug, Subcommand)]
enum DaemonCommand {
    /// Inicia `corvusd` en segundo plano y espera a que acepte peticiones IPC.
    Start {
        /// Ruta personalizada a la base de datos SQLite de `corvusd`.
        #[arg(long, value_name = "PATH")]
        db: Option<PathBuf>,
        /// Ruta personalizada a la bóveda Markdown Obsidian de `corvusd`.
        #[arg(long, value_name = "PATH")]
        vault: Option<PathBuf>,
    },
    /// Consulta el estado de salud de `corvusd`.
    Status,
    /// Detiene ordenadamente el daemon `corvusd`.
    Stop,
}

#[derive(Debug, Subcommand)]
enum SessionCommand {
    /// Crea una nueva sesión con worktree aislado y política Zero-Trust.
    Create {
        /// Ruta del repositorio Git base.
        #[arg(long, value_name = "PATH")]
        repo: PathBuf,
        /// Nombre opcional de rama para el worktree.
        #[arg(long, value_name = "NAME")]
        branch: Option<String>,
        /// Modelo LLM asignado a la sesión.
        #[arg(long, default_value = DEFAULT_MODEL, value_name = "MODEL")]
        model: String,
        /// Perfil de capacidades (`local-compact`, `local-medium` o `frontier`).
        #[arg(long, default_value_t = CapabilityProfile::LocalCompact, value_name = "PROFILE")]
        profile: CapabilityProfile,
        /// Hosts permitidos en el sandbox (si se omite, se aplica `DENY_ALL`).
        #[arg(long = "allow-host", value_name = "HOST", num_args = 1..)]
        allow_hosts: Vec<String>,
    },
    /// Lista todas las sesiones registradas en `corvusd`.
    List,
    /// Envía un prompt a una sesión existente.
    Prompt {
        /// Identificador UUID de la sesión.
        session_id: SessionId,
        /// Instrucción o prompt para el agente.
        prompt: String,
    },
    /// Muestra el diff acumulado del worktree de una sesión.
    Diff {
        /// Identificador UUID de la sesión.
        session_id: SessionId,
    },
    /// Lista los checkpoints sombra (*time-travel*) de una sesión.
    Checkpoints {
        /// Identificador UUID de la sesión.
        session_id: SessionId,
    },
    /// Revierte el worktree de la sesión a un checkpoint sombra anterior.
    Rollback {
        /// Identificador UUID de la sesión.
        session_id: SessionId,
        /// Identificador del checkpoint sombra (p. ej. `0001-init`).
        checkpoint_id: CheckpointId,
    },
    /// Muestra el historial de eventos de una sesión.
    Events {
        /// Identificador UUID de la sesión.
        session_id: SessionId,
        /// Número máximo de eventos a mostrar.
        #[arg(long, default_value_t = 50, value_name = "N")]
        limit: usize,
    },
    /// Cierra una sesión y opcionalmente conserva su worktree.
    Close {
        /// Identificador UUID de la sesión.
        session_id: SessionId,
        /// Conserva el directorio de worktree en disco tras cerrar la sesión.
        #[arg(long)]
        keep_worktree: bool,
    },
}

#[derive(Debug, Subcommand)]
enum VaultCommand {
    /// Registra o actualiza un secreto asociado a una lista blanca de hosts.
    Set {
        /// Nombre lógico del secreto (p. ej. `GITHUB_TOKEN`).
        name: String,
        /// Lista de hosts permitidos separados por coma (p. ej. `api.github.com,github.com`).
        #[arg(
            long = "hosts",
            value_name = "HOST1,HOST2",
            value_delimiter = ',',
            required = true
        )]
        hosts: Vec<String>,
        /// Lee el secreto directamente desde la entrada estándar sin mostrar prompt interactivo.
        #[arg(long)]
        value_stdin: bool,
    },
    /// Lista los secretos almacenados en la bóveda (solo metadatos, nunca valores).
    List,
}

#[derive(Debug, Subcommand)]
enum MemoryCommand {
    /// Añade manualmente un nodo al Context Graph (proyecto o global).
    Add {
        /// Ruta del repositorio Git para memoria de proyecto.
        #[arg(long, value_name = "PATH")]
        repo: Option<PathBuf>,
        /// Guarda el nodo en la capa de memoria global (sanitizada).
        #[arg(long)]
        global: bool,
        /// Vista del Context Graph (`semantic`, `temporal`, `causal`, `entity`).
        #[arg(long, default_value = "semantic", value_name = "VIEW")]
        view: GraphView,
        /// Capa cognitiva (`episodic`, `semantic`, `procedural`).
        #[arg(long, default_value = "semantic", value_name = "LAYER")]
        layer: MemoryLayer,
        /// Título breve del nodo.
        #[arg(long, value_name = "TITLE")]
        title: String,
        /// Resumen compacto del nodo.
        #[arg(long, value_name = "SUMMARY")]
        summary: String,
        /// Cuerpo detallado opcional (si se omite, se reutiliza `--summary`).
        #[arg(long, value_name = "BODY")]
        body: Option<String>,
        /// Etiquetas asociadas al nodo (puede repetirse).
        #[arg(long = "tag", value_name = "TAG")]
        tags: Vec<String>,
    },
    /// Consulta nodos relevantes en el Context Graph mediante enrutamiento Jev-Mem y PPR.
    Query {
        /// Ruta del repositorio Git del proyecto.
        #[arg(long, value_name = "PATH")]
        repo: PathBuf,
        /// Texto de consulta semántica, temporal o causal.
        query: String,
        /// Vistas explícitas a consultar (si se omite, enruta automáticamente).
        #[arg(long = "view", value_name = "VIEW")]
        views: Vec<GraphView>,
        /// Límite máximo de nodos devueltos.
        #[arg(long, value_name = "N")]
        max_nodes: Option<usize>,
        /// Incluye también nodos aprobados de la memoria global.
        #[arg(long, default_value_t = true, action = clap::ArgAction::Set, value_name = "BOOL")]
        include_global: bool,
    },
    /// Corrige un nodo existente invalidándolo temporalmente mediante un nuevo nodo causal.
    Correct {
        /// Ruta del repositorio Git del proyecto propietario del nodo.
        #[arg(long, value_name = "PATH")]
        repo: PathBuf,
        /// Identificador del nodo antiguo a invalidar.
        target_node_id: String,
        /// Título del nodo corregido.
        #[arg(long, value_name = "TITLE")]
        title: String,
        /// Resumen compacto actualizado.
        #[arg(long, value_name = "SUMMARY")]
        summary: String,
        /// Cuerpo detallado opcional (si se omite, se reutiliza `--summary`).
        #[arg(long, value_name = "BODY")]
        body: Option<String>,
        /// Motivo de la corrección temporal.
        #[arg(long, value_name = "REASON")]
        reason: String,
    },
    /// Muestra estadísticas del Context Graph y de la bóveda Obsidian.
    Stats {
        /// Ruta opcional del repositorio Git para incluir conteo de proyecto.
        #[arg(long, value_name = "PATH")]
        repo: Option<PathBuf>,
    },
    /// Sincroniza bidireccionalmente el grafo SQLite con la bóveda Markdown Obsidian.
    Sync,
}

#[derive(Debug, Subcommand)]
enum InboxCommand {
    /// Lista propuestas del Inbox (por defecto solo las pendientes).
    List {
        /// Muestra todas las propuestas, incluidas aprobadas y rechazadas.
        #[arg(long)]
        all: bool,
    },
    /// Aprueba una propuesta del Inbox y entrena System-One con la etiqueta positiva.
    Approve {
        /// Identificador de la propuesta a aprobar.
        proposal_id: String,
        /// Nota opcional de auditoría.
        #[arg(long, value_name = "NOTE")]
        note: Option<String>,
    },
    /// Rechaza una propuesta del Inbox y entrena System-One con la etiqueta negativa.
    Reject {
        /// Identificador de la propuesta a rechazar.
        proposal_id: String,
        /// Nota opcional de auditoría.
        #[arg(long, value_name = "NOTE")]
        note: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
enum System1Command {
    /// Muestra las métricas calibradas actuales de System-One.
    Status,
    /// Reentrena el clasificador local System-One con los ejemplos etiquetados.
    Train,
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    if !matches!(cli.command, Commands::Tui { .. }) {
        let _ = tracing_subscriber::fmt()
            .with_env_filter(EnvFilter::from_default_env())
            .with_writer(io::stderr)
            .try_init();
    }

    run_cli(cli).await
}

async fn run_cli(cli: Cli) -> Result<()> {
    let socket_path = cli.effective_socket_path();
    let ollama_url = cli.effective_ollama_url().to_string();
    let client = IpcClient::new(&socket_path);

    match cli.command {
        Commands::Doctor => {
            let report = doctor::run_doctor(&socket_path, &ollama_url).await;
            print!("{}", doctor::format_doctor_report(&report));
            Ok(())
        }
        Commands::Daemon { command } => {
            handle_daemon_command(
                command,
                &client,
                cli.socket.as_deref(),
                cli.ollama_url.as_deref(),
            )
            .await
        }
        Commands::Session { command } => handle_session_command(command, &client).await,
        Commands::Vault { command } => handle_vault_command(command, &client).await,
        Commands::Memory { command } => handle_memory_command(command, &client).await,
        Commands::Inbox { command } => handle_inbox_command(command, &client).await,
        Commands::System1 { command } => handle_system1_command(command, &client).await,
        Commands::Tui { model } => tui::run_tui(client, model).await,
    }
}

async fn handle_daemon_command(
    command: DaemonCommand,
    client: &IpcClient,
    explicit_socket: Option<&Path>,
    explicit_ollama_url: Option<&str>,
) -> Result<()> {
    match command {
        DaemonCommand::Start { db, vault } => {
            if matches!(
                tokio::time::timeout(Duration::from_millis(250), client.ping()).await,
                Ok(Ok(()))
            ) {
                println!(
                    "`corvusd` ya está en ejecución en {}",
                    client.socket_path().display()
                );
                return Ok(());
            }

            let bin = resolve_corvusd_binary();
            let mut cmd = Command::new(&bin);
            if let Some(socket) = explicit_socket {
                cmd.arg("--socket").arg(socket);
            }
            if let Some(db_path) = db {
                cmd.arg("--db").arg(db_path);
            }
            if let Some(vault_path) = vault {
                cmd.arg("--vault").arg(vault_path);
            }
            if let Some(url) = explicit_ollama_url {
                cmd.arg("--ollama-url").arg(url);
            }
            cmd.stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());

            let mut child = cmd.spawn().with_context(|| {
                format!(
                    "No se pudo iniciar `corvusd` ({}). Asegúrate de que esté compilado junto a `corvus` o en PATH.",
                    bin.display()
                )
            })?;
            let pid = child.id();

            let deadline = Instant::now() + DAEMON_START_TIMEOUT;
            while Instant::now() < deadline {
                if let Some(status) = child
                    .try_wait()
                    .context("Error consultando el estado del proceso `corvusd`")?
                {
                    bail!("`corvusd` terminó prematuramente con estado {status}");
                }

                if matches!(
                    tokio::time::timeout(Duration::from_millis(250), client.ping()).await,
                    Ok(Ok(()))
                ) {
                    println!(
                        "`corvusd` iniciado (PID {pid}) en {}",
                        client.socket_path().display()
                    );
                    return Ok(());
                }

                tokio::time::sleep(DAEMON_POLL_INTERVAL).await;
            }

            bail!(
                "Tiempo de espera agotado (3s) esperando a que `corvusd` responda en {}",
                client.socket_path().display()
            );
        }
        DaemonCommand::Status => {
            let health = client.health().await?;
            println!("Estado de corvusd: ACTIVO");
            println!("  Versión:          {}", health.version);
            println!("  PID:              {}", health.pid);
            println!("  Socket:           {}", health.socket_path.display());
            println!("  Git disponible:   {}", bool_si_no(health.git_available));
            println!("  bwrap disponible: {}", bool_si_no(health.bwrap_available));
            println!(
                "  Ollama accesible: {}",
                bool_si_no(health.ollama_reachable)
            );
            println!("  Sesiones activas: {}", health.active_sessions);
            Ok(())
        }
        DaemonCommand::Stop => {
            client.shutdown().await?;
            println!(
                "Señal de apagado enviada a `corvusd` ({}).",
                client.socket_path().display()
            );
            Ok(())
        }
    }
}

async fn handle_session_command(command: SessionCommand, client: &IpcClient) -> Result<()> {
    match command {
        SessionCommand::Create {
            repo,
            branch,
            model,
            profile,
            allow_hosts,
        } => {
            let network_policy = if allow_hosts.is_empty() {
                NetworkPolicy::DenyAll
            } else {
                NetworkPolicy::Allowlist(allow_hosts)
            };
            let summary = client
                .create_session(repo, branch, model, profile, network_policy)
                .await?;
            println!("Sesión creada:");
            print_session_summary(&summary);
            Ok(())
        }
        SessionCommand::List => {
            let sessions = client.list_sessions().await?;
            if sessions.is_empty() {
                println!("No hay sesiones registradas.");
                return Ok(());
            }
            for (idx, session) in sessions.iter().enumerate() {
                if idx > 0 {
                    println!();
                }
                print_session_summary(session);
            }
            Ok(())
        }
        SessionCommand::Prompt { session_id, prompt } => {
            let outcome = client.send_prompt(session_id, prompt).await?;
            println!("{}", outcome.response);
            println!();
            println!(
                "--- Resumen del turno (sesión {}, {} iteraciones, {} tokens, diff +{} -{}) ---",
                outcome.session_id,
                outcome.iterations,
                outcome.total_tokens,
                outcome.diff.total_additions,
                outcome.diff.total_deletions
            );
            if let Some(breaker) = outcome.tripped_breaker {
                println!("AVISO Circuit Breaker activado: {breaker}");
            }
            Ok(())
        }
        SessionCommand::Diff { session_id } => {
            let diff = client.get_diff(session_id).await?;
            println!(
                "Archivos modificados: {} (+{} -{})",
                diff.files.len(),
                diff.total_additions,
                diff.total_deletions
            );
            for file in &diff.files {
                let kind = match file.status {
                    FileChangeStatus::Modified => "M",
                    FileChangeStatus::Added => "A",
                    FileChangeStatus::Deleted => "D",
                    FileChangeStatus::Renamed => "R",
                    FileChangeStatus::Untracked => "?",
                };
                println!(
                    "  [{kind}] {} (+{} -{})",
                    file.path, file.additions, file.deletions
                );
            }
            if !diff.unified_patch.trim().is_empty() {
                println!();
                print!("{}", diff.unified_patch);
                if !diff.unified_patch.ends_with('\n') {
                    println!();
                }
            }
            Ok(())
        }
        SessionCommand::Checkpoints { session_id } => {
            let checkpoints = client.list_checkpoints(session_id).await?;
            if checkpoints.is_empty() {
                println!("No hay checkpoints sombra para la sesión {session_id}.");
                return Ok(());
            }
            for cp in checkpoints {
                println!(
                    "#{:03} | {} | {} | tree={} | {}",
                    cp.seq,
                    cp.id,
                    cp.label,
                    cp.tree_hash,
                    cp.created_at.format("%Y-%m-%d %H:%M:%S UTC")
                );
            }
            Ok(())
        }
        SessionCommand::Rollback {
            session_id,
            checkpoint_id,
        } => {
            let (sid, cpid) = client.rollback(session_id, checkpoint_id).await?;
            println!("Rollback aplicado en sesión {sid} al checkpoint {cpid}.");
            Ok(())
        }
        SessionCommand::Events { session_id, limit } => {
            let events = client.get_events(session_id, Some(limit)).await?;
            if events.is_empty() {
                println!("No hay eventos registrados para la sesión {session_id}.");
                return Ok(());
            }
            for env in events {
                println!(
                    "[{}] {}",
                    env.timestamp.format("%Y-%m-%d %H:%M:%S"),
                    describe_event(&env.event)
                );
            }
            Ok(())
        }
        SessionCommand::Close {
            session_id,
            keep_worktree,
        } => {
            let closed_id = client.close_session(session_id, !keep_worktree).await?;
            if keep_worktree {
                println!("Sesión {closed_id} cerrada (worktree conservado).");
            } else {
                println!("Sesión {closed_id} cerrada y worktree eliminado.");
            }
            Ok(())
        }
    }
}

async fn handle_vault_command(command: VaultCommand, client: &IpcClient) -> Result<()> {
    match command {
        VaultCommand::Set {
            name,
            hosts,
            value_stdin,
        } => {
            let cleaned_hosts: Vec<String> = hosts
                .into_iter()
                .map(|h| h.trim().to_string())
                .filter(|h| !h.is_empty())
                .collect();
            if cleaned_hosts.is_empty() {
                bail!("Debes especificar al menos un host permitido con --hosts.");
            }

            let secret_value = read_secret_from_stdin(&name, value_stdin)?;
            let meta = client.vault_set(name, secret_value, cleaned_hosts).await?;
            println!(
                "Secreto `{}` guardado en la bóveda (placeholder: {}, hosts: {}).",
                meta.name,
                meta.placeholder,
                meta.allowed_hosts.join(", ")
            );
            Ok(())
        }
        VaultCommand::List => {
            let entries = client.vault_list().await?;
            if entries.is_empty() {
                println!("La bóveda secretless está vacía.");
                return Ok(());
            }
            for entry in entries {
                println!(
                    "- {} | placeholder={} | hosts=[{}]",
                    entry.name,
                    entry.placeholder,
                    entry.allowed_hosts.join(", ")
                );
            }
            Ok(())
        }
    }
}

async fn handle_memory_command(command: MemoryCommand, client: &IpcClient) -> Result<()> {
    match command {
        MemoryCommand::Add {
            repo,
            global,
            view,
            layer,
            title,
            summary,
            body,
            tags,
        } => {
            let effective_body = body.unwrap_or_else(|| summary.clone());
            let node = client
                .memory_add(MemoryAddInput {
                    repo_path: repo,
                    global,
                    view,
                    layer,
                    title,
                    short_summary: summary,
                    body: effective_body,
                    tags,
                })
                .await?;
            println!("Nodo de memoria registrado:");
            print_memory_node(&node);
            Ok(())
        }
        MemoryCommand::Query {
            repo,
            query,
            views,
            max_nodes,
            include_global,
        } => {
            let outcome = client
                .memory_query(repo, query, views, max_nodes, include_global)
                .await?;
            let routed: Vec<String> = outcome
                .routed_views
                .iter()
                .map(ToString::to_string)
                .collect();
            println!(
                "Vistas consultadas: [{}] | Nodos recuperados: {}",
                routed.join(", "),
                outcome.nodes.len()
            );
            if outcome.nodes.is_empty() {
                println!("No se encontraron nodos relevantes.");
                return Ok(());
            }
            for node in &outcome.nodes {
                println!();
                print_memory_node(node);
            }
            Ok(())
        }
        MemoryCommand::Correct {
            repo,
            target_node_id,
            title,
            summary,
            body,
            reason,
        } => {
            let effective_body = body.unwrap_or_else(|| summary.clone());
            let (new_node, superseded_id) = client
                .memory_correct(repo, target_node_id, title, summary, effective_body, reason)
                .await?;
            println!("Corrección temporal aplicada (nodo invalidado: {superseded_id}):");
            print_memory_node(&new_node);
            Ok(())
        }
        MemoryCommand::Stats { repo } => {
            let stats = client.memory_stats(repo).await?;
            println!("Estadísticas del Context Graph:");
            println!("  Nodos totales:      {}", stats.total_nodes);
            println!("  Nodos activos:      {}", stats.active_nodes);
            println!("  Nodos invalidados:  {}", stats.superseded_nodes);
            println!("  Aristas totales:    {}", stats.total_edges);
            println!("  Memoria proyecto:   {}", stats.project_nodes);
            println!("  Memoria global:     {}", stats.global_nodes);
            println!("  Inbox pendiente:    {}", stats.pending_inbox);
            println!("  Bóveda Obsidian:    {}", stats.vault_path.display());
            Ok(())
        }
        MemoryCommand::Sync => {
            let report = client.memory_sync_vault().await?;
            println!(
                "Bóveda sincronizada ({}): {} archivos exportados, {} actualizaciones importadas.",
                report.vault_path.display(),
                report.exported_files,
                report.imported_updates
            );
            Ok(())
        }
    }
}

async fn handle_inbox_command(command: InboxCommand, client: &IpcClient) -> Result<()> {
    match command {
        InboxCommand::List { all } => {
            let status = if all {
                None
            } else {
                Some(InboxProposalStatus::Pending)
            };
            let proposals = client.inbox_list(status).await?;
            if proposals.is_empty() {
                println!("No hay propuestas en el Inbox.");
                return Ok(());
            }
            for prop in proposals {
                println!(
                    "[{}] {} | {} | {}",
                    prop.status.to_string().to_uppercase(),
                    prop.id,
                    prop.kind,
                    prop.title
                );
                println!("  Resumen: {}", prop.sanitized_summary);
                println!(
                    "  System-One: {} ({:.0}%) | {}",
                    prop.recommended_action,
                    prop.confidence * 100.0,
                    prop.rationale
                );
            }
            Ok(())
        }
        InboxCommand::Approve { proposal_id, note } => {
            let outcome = client.inbox_decide(proposal_id, true, note).await?;
            println!(
                "Propuesta {} marcada como {}.",
                outcome.proposal.id, outcome.proposal.status
            );
            if let Some(node) = outcome.promoted_node {
                println!("Promovido a memoria global:");
                print_memory_node(&node);
            }
            print_system1_metrics(&outcome.system1_metrics);
            Ok(())
        }
        InboxCommand::Reject { proposal_id, note } => {
            let outcome = client.inbox_decide(proposal_id, false, note).await?;
            println!(
                "Propuesta {} marcada como {}.",
                outcome.proposal.id, outcome.proposal.status
            );
            print_system1_metrics(&outcome.system1_metrics);
            Ok(())
        }
    }
}

async fn handle_system1_command(command: System1Command, client: &IpcClient) -> Result<()> {
    match command {
        System1Command::Status => {
            let metrics = client.system1_status().await?;
            print_system1_metrics(&metrics);
            Ok(())
        }
        System1Command::Train => {
            let metrics = client.system1_train().await?;
            println!("Modelo System-One reentrenado:");
            print_system1_metrics(&metrics);
            Ok(())
        }
    }
}

fn print_memory_node(node: &corvus_core::MemoryNodeSummary) {
    let scope = match node.scope {
        MemoryScope::Global => "global".to_string(),
        MemoryScope::Project(pid) => format!("project({pid})"),
    };
    println!(
        "- {} | {} | vista={} | score={:.3}",
        node.id, scope, node.view, node.score
    );
    println!("  Título:  {}", node.title);
    println!("  Resumen: {}", node.short_summary);
    if let Some(body) = &node.body
        && !body.trim().is_empty()
        && body != &node.short_summary
    {
        println!("  Cuerpo:  {body}");
    }
}

fn print_system1_metrics(metrics: &SystemOneMetrics) {
    println!(
        "System-One v{} | decisiones={} | ejemplos_etiquetados={} | accuracy={:.1}% | brier={:.3}",
        metrics.model_version,
        metrics.total_decisions,
        metrics.labeled_examples,
        metrics.accuracy * 100.0,
        metrics.brier_score
    );
}

fn read_secret_from_stdin(name: &str, value_stdin: bool) -> Result<String> {
    let raw = if value_stdin {
        let mut buf = String::new();
        io::stdin()
            .read_to_string(&mut buf)
            .context("Error leyendo el secreto desde stdin")?;
        buf
    } else {
        eprint!("Introduce el valor del secreto `{name}` (y pulsa Enter): ");
        io::stderr()
            .flush()
            .context("Error vaciando stderr al solicitar secreto")?;
        let mut line = String::new();
        io::stdin()
            .read_line(&mut line)
            .context("Error leyendo la línea del secreto desde stdin")?;
        line
    };

    let trimmed = raw.trim_end_matches(['\r', '\n']).to_string();
    if trimmed.is_empty() {
        bail!("El valor del secreto `{name}` no puede estar vacío.");
    }
    Ok(trimmed)
}

fn resolve_corvusd_binary() -> PathBuf {
    if let Ok(exe) = std::env::current_exe()
        && let Some(parent) = exe.parent()
    {
        let sibling = parent.join("corvusd");
        if sibling.is_file() {
            return sibling;
        }
    }
    PathBuf::from("corvusd")
}

fn bool_si_no(value: bool) -> &'static str {
    if value { "sí" } else { "no" }
}

fn print_session_summary(s: &corvus_core::SessionSummary) {
    let net = match &s.network_policy {
        NetworkPolicy::DenyAll => "DENY_ALL".to_string(),
        NetworkPolicy::Allowlist(hosts) => format!("ALLOWLIST({})", hosts.join(", ")),
    };
    println!("Sesión:   {}", s.session_id);
    println!("  Estado:   {:?}", s.status);
    println!("  Rama:     {}", s.branch_name);
    println!("  Modelo:   {} ({})", s.model, s.profile);
    println!("  Red:      {net}");
    println!("  Repo:     {}", s.repo_path.display());
    println!("  Worktree: {}", s.worktree_path.display());
    println!(
        "  Creada:   {}",
        s.created_at.format("%Y-%m-%d %H:%M:%S UTC")
    );
}

fn describe_event(event: &AgentEvent) -> String {
    match event {
        AgentEvent::SessionCreated {
            repo_path,
            model,
            profile,
        } => format!(
            "SessionCreated repo={} model={model} profile={profile}",
            repo_path.display()
        ),
        AgentEvent::WorktreePrepared {
            worktree_path,
            branch_name,
        } => format!(
            "WorktreePrepared branch={branch_name} path={}",
            worktree_path.display()
        ),
        AgentEvent::CheckpointCreated {
            checkpoint_id,
            label,
            tree_hash,
        } => format!("CheckpointCreated id={checkpoint_id} label={label} tree={tree_hash}"),
        AgentEvent::PromptSubmitted { prompt } => format!("PromptSubmitted: {prompt}"),
        AgentEvent::LlmTurnStarted {
            iteration,
            model,
            estimated_tokens,
        } => format!("LlmTurnStarted iter={iteration} model={model} est_tokens={estimated_tokens}"),
        AgentEvent::ToolCallRequested {
            tool_name,
            arguments_preview,
        } => format!("ToolCallRequested {tool_name}({arguments_preview})"),
        AgentEvent::ToolCallCompleted {
            tool_name,
            success,
            output_preview,
        } => format!("ToolCallCompleted {tool_name} success={success}: {output_preview}"),
        AgentEvent::ToolCallBlocked { tool_name, reason } => {
            format!("ToolCallBlocked {tool_name}: {reason}")
        }
        AgentEvent::AssistantMessage {
            content,
            tokens_used,
        } => format!("AssistantMessage ({tokens_used} tok): {content}"),
        AgentEvent::DiffUpdated {
            files_changed,
            total_additions,
            total_deletions,
        } => format!("DiffUpdated files={files_changed} +{total_additions} -{total_deletions}"),
        AgentEvent::CheckpointRolledBack { checkpoint_id } => {
            format!("CheckpointRolledBack id={checkpoint_id}")
        }
        AgentEvent::CircuitBreakerTriggered { reason } => {
            format!("CircuitBreakerTriggered: {reason}")
        }
        AgentEvent::SessionFinished { status } => format!("SessionFinished status={status:?}"),
        AgentEvent::ErrorOccurred { message } => format!("ErrorOccurred: {message}"),
        AgentEvent::MemoryRetrieved {
            nodes_count,
            views,
            used_summaries_only,
        } => {
            let views_str: Vec<String> = views.iter().map(ToString::to_string).collect();
            format!(
                "MemoryRetrieved nodes={nodes_count} views=[{}] summaries_only={used_summaries_only}",
                views_str.join(",")
            )
        }
        AgentEvent::MemoryRecorded {
            node_id,
            layer,
            is_global,
        } => {
            let scope = if *is_global { "global" } else { "project" };
            format!("MemoryRecorded id={node_id} layer={layer} scope={scope}")
        }
        AgentEvent::InboxProposalCreated {
            proposal_id,
            kind,
            title,
        } => format!("InboxProposalCreated id={proposal_id} kind={kind} title={title}"),
        AgentEvent::InboxProposalDecided {
            proposal_id,
            approved,
        } => {
            let decision = if *approved { "approved" } else { "rejected" };
            format!("InboxProposalDecided id={proposal_id} decision={decision}")
        }
        AgentEvent::SystemOneTrained {
            labeled_examples,
            accuracy_pct,
        } => format!("SystemOneTrained examples={labeled_examples} accuracy={accuracy_pct}%"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::doctor::{CheckItem, DoctorReport, format_doctor_report};
    use corvus_core::InboxProposalKind;

    #[test]
    fn cli_parses_global_flags_and_daemon_subcommands() {
        let cli = Cli::try_parse_from([
            "corvus",
            "--socket",
            "/tmp/custom.sock",
            "--ollama-url",
            "http://127.0.0.1:11435",
            "daemon",
            "start",
            "--db",
            "/tmp/corvusd.db",
            "--vault",
            "/tmp/corvus-vault",
        ])
        .unwrap();

        assert_eq!(cli.socket, Some(PathBuf::from("/tmp/custom.sock")));
        assert_eq!(cli.ollama_url.as_deref(), Some("http://127.0.0.1:11435"));
        match cli.command {
            Commands::Daemon {
                command: DaemonCommand::Start { db, vault },
            } => {
                assert_eq!(db, Some(PathBuf::from("/tmp/corvusd.db")));
                assert_eq!(vault, Some(PathBuf::from("/tmp/corvus-vault")));
            }
            other => panic!("comando inesperado: {other:?}"),
        }
    }

    #[test]
    fn cli_parses_session_create_defaults_and_allow_hosts() {
        let default_cli =
            Cli::try_parse_from(["corvus", "session", "create", "--repo", "/tmp/mi-repo"]).unwrap();
        match default_cli.command {
            Commands::Session {
                command:
                    SessionCommand::Create {
                        repo,
                        branch,
                        model,
                        profile,
                        allow_hosts,
                    },
            } => {
                assert_eq!(repo, PathBuf::from("/tmp/mi-repo"));
                assert_eq!(branch, None);
                assert_eq!(model, "gemma4:e4b-it-qat");
                assert_eq!(profile, CapabilityProfile::LocalCompact);
                assert!(allow_hosts.is_empty());
            }
            other => panic!("comando inesperado: {other:?}"),
        }

        let custom_cli = Cli::try_parse_from([
            "corvus",
            "session",
            "create",
            "--repo",
            "/tmp/mi-repo",
            "--branch",
            "feat/segura",
            "--model",
            "qwen2.5-coder:14b",
            "--profile",
            "local-medium",
            "--allow-host",
            "crates.io",
            "--allow-host",
            "github.com",
        ])
        .unwrap();
        match custom_cli.command {
            Commands::Session {
                command:
                    SessionCommand::Create {
                        branch,
                        model,
                        profile,
                        allow_hosts,
                        ..
                    },
            } => {
                assert_eq!(branch.as_deref(), Some("feat/segura"));
                assert_eq!(model, "qwen2.5-coder:14b");
                assert_eq!(profile, CapabilityProfile::LocalMedium);
                assert_eq!(allow_hosts, vec!["crates.io", "github.com"]);
            }
            other => panic!("comando inesperado: {other:?}"),
        }
    }

    #[test]
    fn cli_parses_session_operations_vault_and_tui() {
        let sid = SessionId::new();
        let sid_str = sid.to_string();

        let prompt_cli = Cli::try_parse_from([
            "corvus",
            "session",
            "prompt",
            &sid_str,
            "añade tests unitarios",
        ])
        .unwrap();
        assert!(matches!(
            prompt_cli.command,
            Commands::Session {
                command: SessionCommand::Prompt { session_id, .. }
            } if session_id == sid
        ));

        let events_cli = Cli::try_parse_from(["corvus", "session", "events", &sid_str]).unwrap();
        assert!(matches!(
            events_cli.command,
            Commands::Session {
                command: SessionCommand::Events { limit: 50, .. }
            }
        ));

        let close_cli =
            Cli::try_parse_from(["corvus", "session", "close", &sid_str, "--keep-worktree"])
                .unwrap();
        assert!(matches!(
            close_cli.command,
            Commands::Session {
                command: SessionCommand::Close {
                    keep_worktree: true,
                    ..
                }
            }
        ));

        let vault_cli = Cli::try_parse_from([
            "corvus",
            "vault",
            "set",
            "GITHUB_TOKEN",
            "--hosts",
            "api.github.com,github.com",
            "--value-stdin",
        ])
        .unwrap();
        match vault_cli.command {
            Commands::Vault {
                command:
                    VaultCommand::Set {
                        name,
                        hosts,
                        value_stdin,
                    },
            } => {
                assert_eq!(name, "GITHUB_TOKEN");
                assert_eq!(hosts, vec!["api.github.com", "github.com"]);
                assert!(value_stdin);
            }
            other => panic!("comando inesperado: {other:?}"),
        }

        let tui_cli =
            Cli::try_parse_from(["corvus", "tui", "--model", "gemma4:e4b-it-qat"]).unwrap();
        assert!(matches!(
            tui_cli.command,
            Commands::Tui { model } if model == "gemma4:e4b-it-qat"
        ));
    }

    #[test]
    fn cli_rejects_vault_set_without_hosts() {
        let parsed = Cli::try_parse_from(["corvus", "vault", "set", "API_KEY"]);
        assert!(parsed.is_err());
    }

    #[test]
    fn doctor_report_formatting_displays_checks_and_models() {
        let report = DoctorReport {
            checks: vec![
                CheckItem {
                    name: "Git".to_string(),
                    ok: true,
                    detail: "git version 2.53.0".to_string(),
                },
                CheckItem {
                    name: "Sandbox bwrap".to_string(),
                    ok: true,
                    detail: "bubblewrap 0.11.1 (prueba aislada OK: corvus-ok)".to_string(),
                },
            ],
            models: vec!["gemma4:e4b-it-qat".to_string()],
        };

        let text = format_doctor_report(&report);
        assert!(text.contains("[OK]"));
        assert!(text.contains("Git"));
        assert!(text.contains("Sandbox bwrap"));
        assert!(text.contains("gemma4:e4b-it-qat  [recomendado por defecto]"));
        assert!(text.contains("Resumen: 2/2 comprobaciones correctas."));
    }

    #[test]
    fn cli_parses_memory_subcommands() {
        let add_cli = Cli::try_parse_from([
            "corvus",
            "memory",
            "add",
            "--repo",
            "/tmp/repo-a",
            "--global",
            "--view",
            "causal",
            "--layer",
            "procedural",
            "--title",
            "Regla bwrap",
            "--summary",
            "Usar --unshare-net",
            "--body",
            "Aislamiento de red estricto",
            "--tag",
            "sandbox",
            "--tag",
            "linux",
        ])
        .unwrap();
        match add_cli.command {
            Commands::Memory {
                command:
                    MemoryCommand::Add {
                        repo,
                        global,
                        view,
                        layer,
                        title,
                        summary,
                        body,
                        tags,
                    },
            } => {
                assert_eq!(repo, Some(PathBuf::from("/tmp/repo-a")));
                assert!(global);
                assert_eq!(view, GraphView::Causal);
                assert_eq!(layer, MemoryLayer::Procedural);
                assert_eq!(title, "Regla bwrap");
                assert_eq!(summary, "Usar --unshare-net");
                assert_eq!(body.as_deref(), Some("Aislamiento de red estricto"));
                assert_eq!(tags, vec!["sandbox", "linux"]);
            }
            other => panic!("comando inesperado: {other:?}"),
        }

        let add_defaults = Cli::try_parse_from([
            "corvus",
            "memory",
            "add",
            "--title",
            "Nota",
            "--summary",
            "Resumen",
        ])
        .unwrap();
        match add_defaults.command {
            Commands::Memory {
                command:
                    MemoryCommand::Add {
                        repo,
                        global,
                        view,
                        layer,
                        body,
                        tags,
                        ..
                    },
            } => {
                assert_eq!(repo, None);
                assert!(!global);
                assert_eq!(view, GraphView::Semantic);
                assert_eq!(layer, MemoryLayer::Semantic);
                assert_eq!(body, None);
                assert!(tags.is_empty());
            }
            other => panic!("comando inesperado: {other:?}"),
        }

        let query_cli = Cli::try_parse_from([
            "corvus",
            "memory",
            "query",
            "--repo",
            "/tmp/repo-a",
            "errores tokio",
            "--view",
            "temporal",
            "--view",
            "causal",
            "--max-nodes",
            "6",
            "--include-global",
            "false",
        ])
        .unwrap();
        match query_cli.command {
            Commands::Memory {
                command:
                    MemoryCommand::Query {
                        repo,
                        query,
                        views,
                        max_nodes,
                        include_global,
                    },
            } => {
                assert_eq!(repo, PathBuf::from("/tmp/repo-a"));
                assert_eq!(query, "errores tokio");
                assert_eq!(views, vec![GraphView::Temporal, GraphView::Causal]);
                assert_eq!(max_nodes, Some(6));
                assert!(!include_global);
            }
            other => panic!("comando inesperado: {other:?}"),
        }

        let query_default_global = Cli::try_parse_from([
            "corvus",
            "memory",
            "query",
            "--repo",
            "/tmp/repo-a",
            "arquitectura",
        ])
        .unwrap();
        assert!(matches!(
            query_default_global.command,
            Commands::Memory {
                command: MemoryCommand::Query {
                    include_global: true,
                    max_nodes: None,
                    ..
                }
            }
        ));

        let correct_cli = Cli::try_parse_from([
            "corvus",
            "memory",
            "correct",
            "--repo",
            "/tmp/repo-a",
            "node-42",
            "--title",
            "Nuevo enfoque",
            "--summary",
            "Usar Tokio Mutex",
            "--reason",
            "Evita bloqueo entre awaits",
        ])
        .unwrap();
        match correct_cli.command {
            Commands::Memory {
                command:
                    MemoryCommand::Correct {
                        repo,
                        target_node_id,
                        title,
                        summary,
                        body,
                        reason,
                    },
            } => {
                assert_eq!(repo, PathBuf::from("/tmp/repo-a"));
                assert_eq!(target_node_id, "node-42");
                assert_eq!(title, "Nuevo enfoque");
                assert_eq!(summary, "Usar Tokio Mutex");
                assert_eq!(body, None);
                assert_eq!(reason, "Evita bloqueo entre awaits");
            }
            other => panic!("comando inesperado: {other:?}"),
        }

        let stats_cli =
            Cli::try_parse_from(["corvus", "memory", "stats", "--repo", "/tmp/repo-a"]).unwrap();
        assert!(matches!(
            stats_cli.command,
            Commands::Memory {
                command: MemoryCommand::Stats { repo: Some(_) }
            }
        ));

        let sync_cli = Cli::try_parse_from(["corvus", "memory", "sync"]).unwrap();
        assert!(matches!(
            sync_cli.command,
            Commands::Memory {
                command: MemoryCommand::Sync
            }
        ));
    }

    #[test]
    fn cli_parses_inbox_and_system1_subcommands() {
        let list_default = Cli::try_parse_from(["corvus", "inbox", "list"]).unwrap();
        assert!(matches!(
            list_default.command,
            Commands::Inbox {
                command: InboxCommand::List { all: false }
            }
        ));

        let list_all = Cli::try_parse_from(["corvus", "inbox", "list", "--all"]).unwrap();
        assert!(matches!(
            list_all.command,
            Commands::Inbox {
                command: InboxCommand::List { all: true }
            }
        ));

        let approve = Cli::try_parse_from([
            "corvus",
            "inbox",
            "approve",
            "prop-9",
            "--note",
            "verificado",
        ])
        .unwrap();
        match approve.command {
            Commands::Inbox {
                command: InboxCommand::Approve { proposal_id, note },
            } => {
                assert_eq!(proposal_id, "prop-9");
                assert_eq!(note.as_deref(), Some("verificado"));
            }
            other => panic!("comando inesperado: {other:?}"),
        }

        let reject =
            Cli::try_parse_from(["corvus", "inbox", "reject", "prop-10", "--note", "ruido"])
                .unwrap();
        match reject.command {
            Commands::Inbox {
                command: InboxCommand::Reject { proposal_id, note },
            } => {
                assert_eq!(proposal_id, "prop-10");
                assert_eq!(note.as_deref(), Some("ruido"));
            }
            other => panic!("comando inesperado: {other:?}"),
        }

        let s1_status = Cli::try_parse_from(["corvus", "system1", "status"]).unwrap();
        assert!(matches!(
            s1_status.command,
            Commands::System1 {
                command: System1Command::Status
            }
        ));

        let s1_train = Cli::try_parse_from(["corvus", "system1", "train"]).unwrap();
        assert!(matches!(
            s1_train.command,
            Commands::System1 {
                command: System1Command::Train
            }
        ));
    }

    #[test]
    fn describe_event_formats_hito2_variants() {
        let retrieved = describe_event(&AgentEvent::MemoryRetrieved {
            nodes_count: 3,
            views: vec![GraphView::Semantic, GraphView::Causal],
            used_summaries_only: true,
        });
        assert!(retrieved.contains("MemoryRetrieved"));
        assert!(retrieved.contains("nodes=3"));
        assert!(retrieved.contains("semantic,causal"));

        let recorded = describe_event(&AgentEvent::MemoryRecorded {
            node_id: "n-1".to_string(),
            layer: MemoryLayer::Episodic,
            is_global: false,
        });
        assert!(recorded.contains("MemoryRecorded"));
        assert!(recorded.contains("layer=episodic"));
        assert!(recorded.contains("scope=project"));

        let created = describe_event(&AgentEvent::InboxProposalCreated {
            proposal_id: "p-7".to_string(),
            kind: InboxProposalKind::CandidateRule,
            title: "Regla CLI".to_string(),
        });
        assert!(created.contains("InboxProposalCreated"));
        assert!(created.contains("kind=candidate_rule"));

        let decided = describe_event(&AgentEvent::InboxProposalDecided {
            proposal_id: "p-7".to_string(),
            approved: true,
        });
        assert!(decided.contains("InboxProposalDecided"));
        assert!(decided.contains("decision=approved"));

        let trained = describe_event(&AgentEvent::SystemOneTrained {
            labeled_examples: 12,
            accuracy_pct: 91,
        });
        assert!(trained.contains("SystemOneTrained"));
        assert!(trained.contains("examples=12"));
        assert!(trained.contains("accuracy=91%"));
    }
}
