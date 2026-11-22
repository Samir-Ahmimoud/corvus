//! Punto de entrada del daemon `corvusd` para orquestación de sesiones, sandbox e IPC Unix.

mod accounts;
mod extensions;
mod server;
mod session;
mod storage;

use std::path::PathBuf;
use std::sync::Arc;

use clap::Parser;
use corvus_core::{default_db_path, default_skills_dir, default_socket_path, default_vault_path};
use corvus_llm::DEFAULT_OLLAMA_URL;
use tracing::{error, info};

use crate::server::UnixIpcServer;
use crate::session::DaemonState;

/// Opciones de línea de comandos para el daemon `corvusd`.
#[derive(Debug, Parser)]
#[command(
    name = "corvusd",
    version,
    about = "Daemon de orquestación segura para Corvus"
)]
struct Cli {
    /// Ruta del Unix Domain Socket donde escuchará el servidor IPC.
    #[arg(long, value_name = "PATH", default_value_os_t = default_socket_path())]
    socket: PathBuf,

    /// Ruta de la base de datos SQLite para persistir sesiones, eventos y checkpoints.
    #[arg(long, value_name = "PATH", default_value_os_t = default_db_path())]
    db: PathBuf,

    /// Ruta de la bóveda Markdown estilo Obsidian para sincronizar el Context Graph.
    #[arg(long, value_name = "PATH", default_value_os_t = default_vault_path())]
    vault: PathBuf,

    /// Ruta del repositorio aislado de skills Zero-Trust.
    #[arg(long, value_name = "PATH", default_value_os_t = default_skills_dir())]
    skills_dir: PathBuf,

    /// URL base de la instancia local o remota de Ollama.
    #[arg(long, value_name = "URL", default_value = DEFAULT_OLLAMA_URL)]
    ollama_url: String,

    /// Dirección opcional `host:port` donde exponer el gateway HTTP remoto E2EE (desactivado por defecto).
    #[arg(long, value_name = "ADDR")]
    remote_bind: Option<String>,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    init_tracing();

    let cli = Cli::parse();
    info!(
        version = env!("CARGO_PKG_VERSION"),
        socket = %cli.socket.display(),
        db = %cli.db.display(),
        vault = %cli.vault.display(),
        skills_dir = %cli.skills_dir.display(),
        ollama_url = %cli.ollama_url,
        remote_bind = ?cli.remote_bind,
        "Iniciando daemon corvusd"
    );

    let state = Arc::new(DaemonState::new_with_paths(
        &cli.db,
        &cli.vault,
        &cli.skills_dir,
        &cli.socket,
        &cli.ollama_url,
    )?);

    let remote_gateway = if let Some(bind_addr) = cli.remote_bind.as_deref() {
        let gateway = corvus_remote::RemoteGateway::start(
            bind_addr,
            Arc::clone(state.remote()),
            Arc::new(session::DaemonRemoteHandler(Arc::clone(&state))),
        )
        .await?;
        let effective_addr = gateway.addr().to_string();
        state
            .set_remote_gateway_bind(Some(effective_addr.clone()))
            .await;
        info!(
            remote_gateway = %effective_addr,
            "Gateway HTTP remoto E2EE activo"
        );
        Some(gateway)
    } else {
        None
    };

    let server = UnixIpcServer::bind(Arc::clone(&state)).await?;

    let state_for_signal = Arc::clone(&state);
    let signal_task = tokio::spawn(async move {
        wait_for_shutdown_signal().await;
        state_for_signal.trigger_shutdown();
    });

    let serve_result = server.run().await;
    signal_task.abort();

    if let Some(gw) = remote_gateway {
        gw.shutdown().await;
    }

    serve_result?;
    Ok(())
}

fn init_tracing() {
    let env_filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));

    let _ = tracing_subscriber::fmt()
        .with_env_filter(env_filter)
        .with_target(false)
        .try_init();
}

async fn wait_for_shutdown_signal() {
    let ctrl_c = async {
        if let Err(err) = tokio::signal::ctrl_c().await {
            error!("No se pudo registrar manejador de señal SIGINT: {err}");
        }
    };

    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut sigterm) => {
                sigterm.recv().await;
            }
            Err(err) => {
                error!("No se pudo registrar manejador de señal SIGTERM: {err}");
                std::future::pending::<()>().await;
            }
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => info!("Señal SIGINT recibida; iniciando apagado limpio"),
        _ = terminate => info!("Señal SIGTERM recibida; iniciando apagado limpio"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_parses_defaults_and_custom_flags() {
        let default_cli = Cli::try_parse_from(["corvusd"]).unwrap();
        assert_eq!(default_cli.socket, default_socket_path());
        assert_eq!(default_cli.db, default_db_path());
        assert_eq!(default_cli.vault, default_vault_path());
        assert_eq!(default_cli.skills_dir, default_skills_dir());
        assert_eq!(default_cli.ollama_url, DEFAULT_OLLAMA_URL);
        assert!(default_cli.remote_bind.is_none());

        let custom_cli = Cli::try_parse_from([
            "corvusd",
            "--socket",
            "/tmp/custom.sock",
            "--db",
            "/tmp/custom.db",
            "--vault",
            "/tmp/custom-vault",
            "--skills-dir",
            "/tmp/custom-skills",
            "--ollama-url",
            "http://127.0.0.1:22434",
            "--remote-bind",
            "127.0.0.1:8443",
        ])
        .unwrap();
        assert_eq!(custom_cli.socket, PathBuf::from("/tmp/custom.sock"));
        assert_eq!(custom_cli.db, PathBuf::from("/tmp/custom.db"));
        assert_eq!(custom_cli.vault, PathBuf::from("/tmp/custom-vault"));
        assert_eq!(custom_cli.skills_dir, PathBuf::from("/tmp/custom-skills"));
        assert_eq!(custom_cli.ollama_url, "http://127.0.0.1:22434");
        assert_eq!(custom_cli.remote_bind.as_deref(), Some("127.0.0.1:8443"));
    }
}
