//! Gestión del ciclo de vida y autoarranque del daemon `corvusd`.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use corvus_core::IpcRequest;

/// Estado resultante al asegurar que `corvusd` esté activo sobre el socket IPC.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DaemonBootStatus {
    /// El daemon ya estaba escuchando y respondió al ping IPC.
    AlreadyRunning,
    /// El daemon se lanzó automáticamente en segundo plano con el PID indicado.
    AutoStarted { pid: u32 },
}

/// Resuelve la ruta al binario `corvusd`, priorizando el directorio del ejecutable actual.
#[must_use]
pub fn resolve_corvusd_binary() -> PathBuf {
    if let Ok(exe) = std::env::current_exe()
        && let Some(candidate) = exe.parent().map(|dir| dir.join("corvusd"))
        && candidate.is_file()
    {
        return candidate;
    }
    PathBuf::from("corvusd")
}

/// Comprueba si `corvusd` responde a un `Ping` IPC en el socket indicado en menos de 250 ms.
pub async fn ping_daemon(socket_path: &Path) -> bool {
    let res = tokio::time::timeout(
        Duration::from_millis(250),
        crate::ipc::send_ipc_request(socket_path, &IpcRequest::Ping),
    )
    .await;
    matches!(res, Ok(Ok(_)))
}

/// Garantiza que `corvusd` esté en ejecución sobre `socket_path`, arrancándolo si es necesario.
pub async fn ensure_corvusd_running(socket_path: &Path) -> Result<DaemonBootStatus> {
    if ping_daemon(socket_path).await {
        return Ok(DaemonBootStatus::AlreadyRunning);
    }

    let bin = resolve_corvusd_binary();
    let mut cmd = Command::new(&bin);
    cmd.arg("--socket")
        .arg(socket_path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    let mut child = cmd
        .spawn()
        .with_context(|| format!("No se pudo lanzar el daemon `{}`", bin.display()))?;
    let pid = child.id();

    for _ in 0..50 {
        tokio::time::sleep(Duration::from_millis(100)).await;
        if let Some(status) = child
            .try_wait()
            .context("Error consultando el estado del proceso `corvusd`")?
        {
            return Err(anyhow!(
                "`corvusd` (PID {pid}) se cerró prematuramente con código {status}"
            ));
        }
        if ping_daemon(socket_path).await {
            return Ok(DaemonBootStatus::AutoStarted { pid });
        }
    }

    Err(anyhow!(
        "Tiempo de espera agotado iniciando `corvusd` en {}",
        socket_path.display()
    ))
}

/// Solicita el apagado ordenado de `corvusd` mediante `IpcRequest::Shutdown`.
pub async fn stop_corvusd(socket_path: &Path) -> Result<()> {
    let _ = crate::ipc::send_ipc_request(socket_path, &IpcRequest::Shutdown).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_corvusd_binary_returns_valid_candidate() {
        let bin = resolve_corvusd_binary();
        assert_eq!(
            bin.file_name().and_then(|name| name.to_str()),
            Some("corvusd")
        );
        assert!(!bin.as_os_str().is_empty());
    }
}
