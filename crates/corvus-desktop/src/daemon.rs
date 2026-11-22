//! Gestión del ciclo de vida y autoarranque del daemon `corvusd`.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use corvus_core::{IpcPayload, IpcRequest};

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

fn is_stale_corvusd_exe_path(exe_path: &Path) -> bool {
    exe_path
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name == "corvusd (deleted)")
}

fn is_running_daemon_binary_stale(pid: u32) -> bool {
    #[cfg(target_os = "linux")]
    {
        std::fs::read_link(format!("/proc/{pid}/exe"))
            .map(|exe| is_stale_corvusd_exe_path(&exe))
            .unwrap_or(false)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = pid;
        false
    }
}

/// Garantiza que `corvusd` esté en ejecución sobre `socket_path`, arrancándolo o actualizándolo si es necesario.
pub async fn ensure_corvusd_running(socket_path: &Path) -> Result<DaemonBootStatus> {
    if ping_daemon(socket_path).await {
        let health_res = tokio::time::timeout(
            Duration::from_millis(250),
            crate::ipc::send_ipc_request(socket_path, &IpcRequest::Health),
        )
        .await;
        if let Ok(Ok(IpcPayload::Health(health))) = health_res
            && is_running_daemon_binary_stale(health.pid)
        {
            tracing::warn!(
                "Detectado corvusd obsoleto (PID {}, binario reemplazado en disco); reiniciando automáticamente…",
                health.pid
            );
            let _ = stop_corvusd(socket_path).await;
            for _ in 0..20 {
                tokio::time::sleep(Duration::from_millis(100)).await;
                if !ping_daemon(socket_path).await && !socket_path.exists() {
                    break;
                }
            }
        } else {
            return Ok(DaemonBootStatus::AlreadyRunning);
        }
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

    #[test]
    fn stale_corvusd_exe_path_matches_only_deleted_corvusd() {
        assert!(is_stale_corvusd_exe_path(Path::new(
            "/home/sami/target/debug/corvusd (deleted)"
        )));
        assert!(!is_stale_corvusd_exe_path(Path::new(
            "/home/sami/target/debug/corvusd"
        )));
        assert!(!is_stale_corvusd_exe_path(Path::new(
            "/home/sami/target/debug/corvus-desktop (deleted)"
        )));
    }
}
