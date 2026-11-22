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
    AgentEvent, CapabilityProfile, CheckpointId, FileChangeStatus, NetworkPolicy, SessionId,
    default_socket_path,
};
use tracing_subscriber::EnvFilter;

use crate::client::IpcClient;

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
        DaemonCommand::Start { db } => {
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
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::doctor::{CheckItem, DoctorReport, format_doctor_report};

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
        ])
        .unwrap();

        assert_eq!(cli.socket, Some(PathBuf::from("/tmp/custom.sock")));
        assert_eq!(cli.ollama_url.as_deref(), Some("http://127.0.0.1:11435"));
        match cli.command {
            Commands::Daemon {
                command: DaemonCommand::Start { db },
            } => assert_eq!(db, Some(PathBuf::from("/tmp/corvusd.db"))),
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
}
