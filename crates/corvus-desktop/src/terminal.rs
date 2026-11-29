//! Gestor de sesiones interactivas de terminal PTY (`bash` en Linux/macOS, `pwsh`/`powershell.exe` en Windows).
//!
//! Diseñado para ejecutarse 100% en Rust puro (`portable-pty`) y exponerse
//! exclusivamente en modo local Zero-Trust (loopback) tanto en Studio Web/PWA como en `--native`.

use std::collections::{HashMap, VecDeque};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU16, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, anyhow, bail};
use portable_pty::{Child, CommandBuilder, MasterPty, PtySize, native_pty_system};
use serde::Serialize;

/// Límite máximo de pestañas de terminal activas simultáneamente.
pub const MAX_TERMINALS: usize = 8;
const MAX_BUFFER_BYTES: usize = 256 * 1024;
const MAX_INPUT_BYTES: usize = 64 * 1024;

/// Especificación de shell interactivo resuelta para el sistema operativo actual.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ShellSpec {
    pub program: String,
    pub args: Vec<String>,
    pub display_name: String,
}

/// Resumen serializable de una sesión PTY activa o recién finalizada.
#[derive(Debug, Clone, Serialize)]
pub struct TerminalSummary {
    pub id: u64,
    pub title: String,
    pub shell_name: String,
    pub cwd: String,
    pub cols: u16,
    pub rows: u16,
    pub running: bool,
    pub exit_code: Option<u32>,
}

/// Respuesta incremental del polling de salida de una terminal PTY.
#[derive(Debug, Clone, Serialize)]
pub struct TerminalPollResponse {
    pub id: u64,
    pub data: String,
    pub cursor: u64,
    pub truncated: bool,
    pub running: bool,
    pub exit_code: Option<u32>,
    pub shell_name: String,
    pub cwd: String,
}

struct TerminalOutputBuffer {
    total_written: u64,
    buf: VecDeque<u8>,
    exited: bool,
    exit_code: Option<u32>,
}

impl TerminalOutputBuffer {
    fn new() -> Self {
        Self {
            total_written: 0,
            buf: VecDeque::with_capacity(8192),
            exited: false,
            exit_code: None,
        }
    }

    fn push_bytes(&mut self, bytes: &[u8]) {
        for &b in bytes {
            if self.buf.len() >= MAX_BUFFER_BYTES {
                self.buf.pop_front();
            }
            self.buf.push_back(b);
            self.total_written = self.total_written.saturating_add(1);
        }
    }

    fn read_since(&self, cursor: u64) -> (String, u64, bool) {
        let len = self.buf.len() as u64;
        let oldest = self.total_written.saturating_sub(len);
        let (start_cursor, truncated) = if cursor < oldest {
            (oldest, true)
        } else {
            (cursor.min(self.total_written), false)
        };
        let skip = start_cursor.saturating_sub(oldest) as usize;
        let mut slice = Vec::with_capacity(self.buf.len().saturating_sub(skip));
        for &b in self.buf.iter().skip(skip) {
            slice.push(b);
        }
        let text = String::from_utf8_lossy(&slice).into_owned();
        (text, self.total_written, truncated)
    }
}

struct TerminalSession {
    id: u64,
    title: String,
    shell_name: String,
    cwd: PathBuf,
    cols: AtomicU16,
    rows: AtomicU16,
    master: Mutex<Box<dyn MasterPty + Send>>,
    writer: Mutex<Box<dyn Write + Send>>,
    child: Mutex<Box<dyn Child + Send + Sync>>,
    output: Arc<Mutex<TerminalOutputBuffer>>,
}

impl TerminalSession {
    fn refresh_exit_status(&self) -> (bool, Option<u32>) {
        if let Ok(mut child) = self.child.lock()
            && let Ok(Some(status)) = child.try_wait()
        {
            let code = Some(status.exit_code());
            if let Ok(mut out) = self.output.lock() {
                out.exited = true;
                out.exit_code = code;
            }
            return (false, code);
        }
        if let Ok(out) = self.output.lock() {
            (!out.exited, out.exit_code)
        } else {
            (true, None)
        }
    }

    fn summary(&self) -> TerminalSummary {
        let (running, exit_code) = self.refresh_exit_status();
        TerminalSummary {
            id: self.id,
            title: self.title.clone(),
            shell_name: self.shell_name.clone(),
            cwd: self.cwd.display().to_string(),
            cols: self.cols.load(Ordering::Relaxed),
            rows: self.rows.load(Ordering::Relaxed),
            running,
            exit_code,
        }
    }
}

/// Resuelve el shell interactivo nativo del dispositivo (`bash` o `PowerShell`) a partir de candidatos probados.
#[must_use]
pub fn resolve_shell_from_candidates(is_windows: bool, candidates: &[(&str, bool)]) -> ShellSpec {
    if is_windows {
        for &(candidate, available) in candidates {
            if available {
                let is_pwsh = candidate.to_ascii_lowercase().contains("pwsh");
                return ShellSpec {
                    program: candidate.to_string(),
                    args: vec!["-NoLogo".to_string()],
                    display_name: if is_pwsh {
                        "PowerShell 7".to_string()
                    } else {
                        "PowerShell".to_string()
                    },
                };
            }
        }
        return ShellSpec {
            program: "powershell.exe".to_string(),
            args: vec!["-NoLogo".to_string()],
            display_name: "PowerShell".to_string(),
        };
    }

    for &(candidate, available) in candidates {
        if available {
            let leaf = Path::new(candidate)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("sh")
                .to_string();
            return ShellSpec {
                program: candidate.to_string(),
                args: Vec::new(),
                display_name: leaf,
            };
        }
    }

    ShellSpec {
        program: "/bin/sh".to_string(),
        args: Vec::new(),
        display_name: "sh".to_string(),
    }
}

fn find_in_path(binary: &str) -> Option<String> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let full = dir.join(binary);
        if full.is_file() {
            return Some(full.display().to_string());
        }
    }
    None
}

/// Resuelve el shell por defecto según la plataforma actual (`bash` en Linux/macOS, `pwsh`/`powershell.exe` en Windows).
#[must_use]
pub fn resolve_default_shell() -> ShellSpec {
    #[cfg(windows)]
    {
        let pwsh = find_in_path("pwsh.exe").or_else(|| find_in_path("pwsh"));
        let winps = find_in_path("powershell.exe");
        let c1 = pwsh.as_deref().unwrap_or("pwsh.exe");
        let c2 = winps.as_deref().unwrap_or("powershell.exe");
        resolve_shell_from_candidates(true, &[(c1, pwsh.is_some()), (c2, winps.is_some())])
    }

    #[cfg(not(windows))]
    {
        let bash_in_path = find_in_path("bash");
        let usr_bin_bash = Path::new("/usr/bin/bash").is_file();
        let bin_bash = Path::new("/bin/bash").is_file();
        let sh_ok = Path::new("/bin/sh").is_file();
        let mut owned_candidates: Vec<(String, bool)> = vec![
            ("/usr/bin/bash".to_string(), usr_bin_bash),
            ("/bin/bash".to_string(), bin_bash),
        ];
        if let Some(found) = bash_in_path {
            owned_candidates.push((found, true));
        }
        owned_candidates.push(("/bin/sh".to_string(), sh_ok));
        let refs: Vec<(&str, bool)> = owned_candidates
            .iter()
            .map(|(p, ok)| (p.as_str(), *ok))
            .collect();
        resolve_shell_from_candidates(false, &refs)
    }
}

/// Gestor concurrente en memoria de sesiones interactivas PTY para `corvus-desktop`.
pub struct TerminalManager {
    next_id: AtomicU64,
    sessions: Mutex<HashMap<u64, Arc<TerminalSession>>>,
    spawn_lock: Mutex<()>,
}

impl Default for TerminalManager {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Debug for TerminalManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let count = self.sessions.lock().map(|g| g.len()).unwrap_or(0);
        f.debug_struct("TerminalManager")
            .field("active_sessions", &count)
            .finish()
    }
}

impl TerminalManager {
    /// Crea un gestor vacío de terminales PTY.
    #[must_use]
    pub fn new() -> Self {
        Self {
            next_id: AtomicU64::new(1),
            sessions: Mutex::new(HashMap::new()),
            spawn_lock: Mutex::new(()),
        }
    }

    /// Lista todas las sesiones PTY ordenadas por identificador ascendente.
    #[must_use]
    pub fn list(&self) -> Vec<TerminalSummary> {
        let sessions: Vec<Arc<TerminalSession>> = {
            let guard = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
            guard.values().cloned().collect()
        };
        let mut out: Vec<TerminalSummary> = sessions.iter().map(|s| s.summary()).collect();
        out.sort_by_key(|s| s.id);
        out
    }

    /// Inicia una nueva terminal interactiva PTY en `cwd` usando el shell del dispositivo.
    pub fn spawn(&self, cwd: PathBuf, cols: u16, rows: u16) -> Result<TerminalSummary> {
        // Serializa el alta: el conteo del límite y la inserción deben ser atómicos entre
        // conexiones concurrentes, que corren cada una en su propia tarea.
        let _spawn_guard = self.spawn_lock.lock().unwrap_or_else(|e| e.into_inner());

        let resolved_cwd = std::fs::canonicalize(&cwd).unwrap_or(cwd);
        if !resolved_cwd.is_dir() {
            bail!(
                "El directorio de trabajo '{}' no existe",
                resolved_cwd.display()
            );
        }

        let running_count = {
            let guard = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
            guard
                .values()
                .filter(|s| s.refresh_exit_status().0)
                .count()
        };
        if running_count >= MAX_TERMINALS {
            bail!(
                "Se alcanzó el límite de {MAX_TERMINALS} terminales simultáneas; cierra una pestaña antes de abrir otra."
            );
        }

        let cols = cols.clamp(20, 300);
        let rows = rows.clamp(5, 120);
        let shell = resolve_default_shell();

        let pty_system = native_pty_system();
        let pair = pty_system
            .openpty(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .context("No se pudo abrir el pseudoterminal (PTY) del sistema")?;

        let mut cmd = CommandBuilder::new(&shell.program);
        for arg in &shell.args {
            cmd.arg(arg);
        }
        cmd.cwd(&resolved_cwd);
        cmd.env("TERM", "xterm-256color");
        cmd.env("COLORTERM", "truecolor");
        cmd.env("CORVUS_TERMINAL", "1");
        cmd.env_remove("CORVUS_STUDIO_TOKEN");

        let child = pair
            .slave
            .spawn_command(cmd)
            .with_context(|| format!("No se pudo lanzar el shell '{}'", shell.program))?;
        drop(pair.slave);

        let mut reader = pair
            .master
            .try_clone_reader()
            .context("No se pudo clonar el lector del PTY")?;
        let writer = pair
            .master
            .take_writer()
            .context("No se pudo obtener el escritor del PTY")?;

        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let title = format!("Terminal {} ({})", id, shell.display_name);
        let output = Arc::new(Mutex::new(TerminalOutputBuffer::new()));
        let output_bg = Arc::clone(&output);

        let reader_thread = std::thread::Builder::new()
            .name(format!("corvus-pty-{id}"))
            .spawn(move || {
                let mut chunk = [0u8; 4096];
                loop {
                    match reader.read(&mut chunk) {
                        Ok(0) => break,
                        Ok(n) => {
                            if let Ok(mut guard) = output_bg.lock() {
                                guard.push_bytes(&chunk[..n]);
                            }
                        }
                        Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(_) => break,
                    }
                }
                if let Ok(mut guard) = output_bg.lock() {
                    guard.exited = true;
                }
            });
        if let Err(err) = reader_thread {
            let mut child = child;
            let _ = child.kill();
            let _ = child.wait();
            return Err(anyhow!(
                "No se pudo iniciar el hilo lector del PTY: {err}. La terminal no se abrió."
            ));
        }

        let session = Arc::new(TerminalSession {
            id,
            title,
            shell_name: shell.display_name,
            cwd: resolved_cwd,
            cols: AtomicU16::new(cols),
            rows: AtomicU16::new(rows),
            master: Mutex::new(pair.master),
            writer: Mutex::new(writer),
            child: Mutex::new(child),
            output,
        });

        let summary = session.summary();
        self.sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id, session);
        self.prune_finished_sessions();
        Ok(summary)
    }

    /// Descarta sesiones ya finalizadas cuando el mapa supera la retención máxima,
    /// conservando las más recientes para que la UI aún pueda leer su salida final.
    fn prune_finished_sessions(&self) {
        const RETENTION: usize = MAX_TERMINALS * 3;
        let mut guard = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        if guard.len() <= RETENTION {
            return;
        }
        let mut finished: Vec<u64> = guard
            .iter()
            .filter(|(_, s)| !s.refresh_exit_status().0)
            .map(|(id, _)| *id)
            .collect();
        finished.sort_unstable();
        let excess = guard.len().saturating_sub(RETENTION);
        for id in finished.into_iter().take(excess) {
            guard.remove(&id);
        }
    }

    fn get_session(&self, id: u64) -> Result<Arc<TerminalSession>> {
        self.sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&id)
            .cloned()
            .ok_or_else(|| anyhow!("No existe la sesión de terminal #{id}"))
    }

    /// Lee los nuevos bytes emitidos por el PTY desde `cursor`.
    pub fn poll(&self, id: u64, cursor: u64) -> Result<TerminalPollResponse> {
        let session = self.get_session(id)?;
        let (running, exit_code) = session.refresh_exit_status();
        let (data, new_cursor, truncated) = {
            let guard = session.output.lock().unwrap_or_else(|e| e.into_inner());
            guard.read_since(cursor)
        };
        Ok(TerminalPollResponse {
            id,
            data,
            cursor: new_cursor,
            truncated,
            running,
            exit_code,
            shell_name: session.shell_name.clone(),
            cwd: session.cwd.display().to_string(),
        })
    }

    /// Envía entrada de teclado o comandos al PTY activo.
    pub fn write_input(&self, id: u64, data: &str) -> Result<()> {
        if data.len() > MAX_INPUT_BYTES {
            bail!("La entrada supera el máximo permitido ({MAX_INPUT_BYTES} bytes) por operación.");
        }
        let session = self.get_session(id)?;
        let mut writer = session.writer.lock().unwrap_or_else(|e| e.into_inner());
        writer
            .write_all(data.as_bytes())
            .context("Error escribiendo al PTY")?;
        writer.flush().context("Error vaciando buffer del PTY")?;
        Ok(())
    }

    /// Ajusta las dimensiones visibles (`cols` × `rows`) del PTY.
    pub fn resize(&self, id: u64, cols: u16, rows: u16) -> Result<()> {
        let session = self.get_session(id)?;
        let cols = cols.clamp(20, 300);
        let rows = rows.clamp(5, 120);
        {
            let master = session.master.lock().unwrap_or_else(|e| e.into_inner());
            master
                .resize(PtySize {
                    rows,
                    cols,
                    pixel_width: 0,
                    pixel_height: 0,
                })
                .context("Error redimensionando el PTY")?;
        }
        session.cols.store(cols, Ordering::Relaxed);
        session.rows.store(rows, Ordering::Relaxed);
        Ok(())
    }

    /// Cierra una sesión de terminal PTY y termina el proceso shell hijo si sigue vivo.
    pub fn close(&self, id: u64) -> Result<()> {
        let removed = self
            .sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&id);
        if let Some(session) = removed {
            if let Ok(mut child) = session.child.lock() {
                let _ = child.kill();
                let _ = child.wait();
            }
            Ok(())
        } else {
            bail!("No existe la sesión de terminal #{id}")
        }
    }
}

impl Drop for TerminalManager {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.sessions.lock() {
            for (_, session) in guard.drain() {
                if let Ok(mut child) = session.child.lock() {
                    let _ = child.kill();
                    let _ = child.wait();
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn resolve_shell_prefers_bash_on_unix_and_powershell_on_windows() {
        let unix_bash =
            resolve_shell_from_candidates(false, &[("/usr/bin/bash", true), ("/bin/sh", true)]);
        assert_eq!(unix_bash.program, "/usr/bin/bash");
        assert_eq!(unix_bash.display_name, "bash");

        let unix_fallback =
            resolve_shell_from_candidates(false, &[("/usr/bin/bash", false), ("/bin/sh", true)]);
        assert_eq!(unix_fallback.program, "/bin/sh");

        let win_pwsh = resolve_shell_from_candidates(
            true,
            &[
                ("C:\\Program Files\\PowerShell\\7\\pwsh.exe", true),
                ("powershell.exe", true),
            ],
        );
        assert!(win_pwsh.program.ends_with("pwsh.exe"));
        assert_eq!(win_pwsh.display_name, "PowerShell 7");
        assert_eq!(win_pwsh.args, vec!["-NoLogo"]);

        let win_legacy =
            resolve_shell_from_candidates(true, &[("pwsh.exe", false), ("powershell.exe", true)]);
        assert_eq!(win_legacy.program, "powershell.exe");
        assert_eq!(win_legacy.display_name, "PowerShell");
    }

    #[test]
    fn pty_lifecycle_spawns_runs_command_resizes_and_closes() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mgr = TerminalManager::new();
        let summary = mgr
            .spawn(tmp.path().to_path_buf(), 90, 28)
            .expect("spawn PTY");
        assert!(summary.running);

        mgr.write_input(summary.id, "echo CORVUS_PTY_MARKER_42\n")
            .expect("write echo");
        mgr.resize(summary.id, 110, 32).expect("resize PTY");
        let resized = mgr
            .list()
            .into_iter()
            .find(|s| s.id == summary.id)
            .expect("resumen tras resize");
        assert_eq!(
            (resized.cols, resized.rows),
            (110, 32),
            "resize debe reflejarse en el resumen de la sesión"
        );

        let deadline = Instant::now() + Duration::from_secs(5);
        let mut cursor = 0;
        let mut accumulated = String::new();
        while Instant::now() < deadline {
            let polled = mgr.poll(summary.id, cursor).expect("poll PTY");
            cursor = polled.cursor;
            accumulated.push_str(&polled.data);
            if accumulated.contains("CORVUS_PTY_MARKER_42") {
                break;
            }
            std::thread::sleep(Duration::from_millis(40));
        }
        assert!(
            accumulated.contains("CORVUS_PTY_MARKER_42"),
            "Salida capturada no contiene el marcador esperado: {accumulated}"
        );

        mgr.close(summary.id).expect("close PTY");
        assert!(mgr.list().is_empty());
    }

    #[test]
    fn spawn_enforces_max_terminals_limit() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mgr = TerminalManager::new();
        let mut ids = Vec::new();
        for _ in 0..MAX_TERMINALS {
            let s = mgr
                .spawn(tmp.path().to_path_buf(), 80, 24)
                .expect("spawn within cap");
            ids.push(s.id);
        }
        let err = mgr
            .spawn(tmp.path().to_path_buf(), 80, 24)
            .expect_err("must reject 9th terminal");
        assert!(err.to_string().contains("límite"));
        for id in ids {
            let _ = mgr.close(id);
        }
    }

    #[test]
    fn finished_sessions_do_not_hold_the_terminal_limit() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mgr = TerminalManager::new();
        let mut ids = Vec::new();
        for _ in 0..MAX_TERMINALS {
            let s = mgr
                .spawn(tmp.path().to_path_buf(), 80, 24)
                .expect("spawn within cap");
            ids.push(s.id);
        }
        for id in &ids {
            mgr.write_input(*id, "exit\n").expect("write exit");
        }
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            let running = mgr.list().into_iter().filter(|s| s.running).count();
            if running == 0 {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        assert_eq!(
            mgr.list().into_iter().filter(|s| s.running).count(),
            0,
            "todos los shells debieron terminar"
        );
        let fresh = mgr
            .spawn(tmp.path().to_path_buf(), 80, 24)
            .expect("una terminal nueva debe caber aunque las anteriores sigan en el mapa");
        assert!(fresh.running);
        for id in ids {
            let _ = mgr.close(id);
        }
        let _ = mgr.close(fresh.id);
    }
}
