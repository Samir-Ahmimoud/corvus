//! Gestión de Git Worktrees y Checkpoints Sombra para `corvus`.

pub mod checkpoint;
pub mod worktree;

pub use checkpoint::CheckpointManager;
pub use git_cmd::is_git_available;
pub use worktree::WorktreeManager;

/// Utilidades internas compartidas para invocar el binario `git` sin interpolación de shell.
pub(crate) mod git_cmd {
    use std::ffi::OsStr;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Output};

    use corvus_core::{CorvusError, Result};

    /// Resultado normalizado de ejecutar un subcomando de `git`.
    #[derive(Debug, Clone)]
    pub(crate) struct GitOutput {
        pub(crate) status_code: i32,
        pub(crate) stdout: String,
        #[allow(dead_code)]
        pub(crate) stderr: String,
        pub(crate) stdout_bytes: Vec<u8>,
    }

    /// Comprueba si el binario `git` está disponible en el `PATH` del sistema.
    #[must_use]
    pub fn is_git_available() -> bool {
        Command::new("git")
            .arg("--version")
            .env("LC_ALL", "C")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .is_ok_and(|out| out.status.success())
    }

    /// Ejecuta `git` en `cwd` con argumentos separados y variables de entorno adicionales,
    /// exigiendo que el código de salida pertenezca a `accepted_codes`.
    pub(crate) fn run_git_with_codes<I, S, E, K, V>(
        cwd: &Path,
        args: I,
        extra_env: E,
        accepted_codes: &[i32],
    ) -> Result<GitOutput>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
        E: IntoIterator<Item = (K, V)>,
        K: AsRef<OsStr>,
        V: AsRef<OsStr>,
    {
        let args_vec: Vec<_> = args
            .into_iter()
            .map(|s| s.as_ref().to_os_string())
            .collect();

        let mut cmd = Command::new("git");
        cmd.args([
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "core.fsmonitor=false",
            "-c",
            "protocol.ext.allow=never",
            "-c",
            "diff.external=",
        ])
        .arg("-C")
        .arg(cwd)
        .args(&args_vec)
        .env("LC_ALL", "C")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_CONFIG_NOSYSTEM", "1");

        for (k, v) in extra_env {
            cmd.env(k, v);
        }

        let output: Output = cmd.output().map_err(|e| {
            CorvusError::Git(format!(
                "No se pudo ejecutar el binario 'git' en '{}': {e}",
                cwd.display()
            ))
        })?;

        let status_code = output.status.code().unwrap_or(-1);
        let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();

        if !accepted_codes.contains(&status_code) {
            let joined_args: Vec<String> = args_vec
                .iter()
                .map(|a| a.to_string_lossy().into_owned())
                .collect();
            let detail = if stderr.trim().is_empty() {
                stdout.trim().to_string()
            } else {
                stderr.trim().to_string()
            };
            return Err(CorvusError::Git(format!(
                "git {} falló (código {status_code}): {detail}",
                joined_args.join(" ")
            )));
        }

        Ok(GitOutput {
            status_code,
            stdout,
            stderr,
            stdout_bytes: output.stdout,
        })
    }

    /// Ejecuta `git` esperando código de salida `0`.
    pub(crate) fn run_git<I, S>(cwd: &Path, args: I) -> Result<GitOutput>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        run_git_with_codes::<_, _, [(&str, &str); 0], &str, &str>(cwd, args, [], &[0])
    }

    /// Ejecuta `git` con variables de entorno adicionales esperando código de salida `0`.
    pub(crate) fn run_git_env<I, S, E, K, V>(cwd: &Path, args: I, extra_env: E) -> Result<GitOutput>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
        E: IntoIterator<Item = (K, V)>,
        K: AsRef<OsStr>,
        V: AsRef<OsStr>,
    {
        run_git_with_codes(cwd, args, extra_env, &[0])
    }

    /// Valida que `path` pertenezca a un árbol de trabajo Git válido y devuelve `--show-toplevel`.
    pub(crate) fn ensure_git_work_tree(path: &Path) -> Result<PathBuf> {
        if !path.is_dir() {
            return Err(CorvusError::Git(format!(
                "La ruta '{}' no existe o no es un directorio",
                path.display()
            )));
        }

        let is_wt = run_git(path, ["rev-parse", "--is-inside-work-tree"])?;
        if is_wt.stdout.trim() != "true" {
            return Err(CorvusError::Git(format!(
                "La ruta '{}' no está dentro de un árbol de trabajo Git válido",
                path.display()
            )));
        }

        let toplevel = run_git(path, ["rev-parse", "--show-toplevel"])?;
        Ok(PathBuf::from(toplevel.stdout.trim()))
    }

    /// Resuelve `HEAD` si existe algún commit; devuelve `Ok(None)` si el repositorio está vacío.
    pub(crate) fn resolve_head_optional(path: &Path) -> Result<Option<String>> {
        let out = run_git_with_codes::<_, _, [(&str, &str); 0], &str, &str>(
            path,
            ["rev-parse", "--verify", "HEAD"],
            [],
            &[0, 128],
        )?;
        if out.status_code == 0 {
            let sha = out.stdout.trim().to_string();
            if sha.is_empty() {
                Ok(None)
            } else {
                Ok(Some(sha))
            }
        } else {
            Ok(None)
        }
    }

    /// Resuelve `HEAD` exigiendo que el repositorio tenga al menos un commit.
    pub(crate) fn require_head(path: &Path) -> Result<String> {
        run_git(path, ["rev-parse", "--verify", "HEAD"])
            .map(|out| out.stdout.trim().to_string())
            .map_err(|err| {
                CorvusError::Git(format!(
                    "El repositorio '{}' no tiene un HEAD válido (¿falta el commit inicial?): {err}",
                    path.display()
                ))
            })
    }

    /// Ejecuta una operación síncrona de Git en el pool bloqueante de Tokio.
    pub(crate) async fn spawn_git_blocking<F, T>(f: F) -> Result<T>
    where
        F: FnOnce() -> Result<T> + Send + 'static,
        T: Send + 'static,
    {
        tokio::task::spawn_blocking(f)
            .await
            .map_err(|e| CorvusError::Git(format!("Error en tarea bloqueante de Git: {e}")))?
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;
    use std::process::Command;

    use corvus_core::{CheckpointId, CorvusError, FileChangeStatus, SessionId};
    use tempfile::TempDir;

    use super::{CheckpointManager, WorktreeManager, is_git_available};

    fn git(cwd: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .arg("-C")
            .arg(cwd)
            .args(args)
            .env("LC_ALL", "C")
            .env("GIT_TERMINAL_PROMPT", "0")
            .output()
            .expect("debe ejecutar git en test");
        assert!(
            out.status.success(),
            "git {:?} falló: stdout={}, stderr={}",
            args,
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    fn init_repo_with_commit() -> TempDir {
        let dir = TempDir::new().expect("debe crear TempDir");
        let root = dir.path();

        git(root, &["init"]);
        git(root, &["config", "user.name", "Corvus Test"]);
        git(root, &["config", "user.email", "test@corvus.local"]);

        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(root.join("README.md"), "# Corvus Test Repo\n").unwrap();
        fs::write(
            root.join("src/lib.rs"),
            "pub fn version() -> u32 {\n    1\n}\n",
        )
        .unwrap();

        git(root, &["add", "."]);
        git(root, &["commit", "-m", "initial commit"]);
        dir
    }

    #[test]
    fn git_binary_is_available() {
        assert!(is_git_available());
    }

    #[test]
    fn parallel_worktrees_diff_and_time_travel_checkpoints() {
        let repo = init_repo_with_commit();
        let repo_path = repo.path();

        let session_1 = SessionId::new();
        let session_2 = SessionId::new();

        // Crear dos worktrees paralelos sin colisiones (uno con rama por defecto y otro custom).
        let wt1 = WorktreeManager::create_worktree(repo_path, session_1, None)
            .expect("debe crear worktree 1");
        let wt2 = WorktreeManager::create_worktree(repo_path, session_2, Some("feat/parallel-two"))
            .expect("debe crear worktree 2");

        assert_eq!(wt1.branch_name, format!("corvus/{session_1}"));
        assert_eq!(
            wt1.worktree_path,
            repo_path
                .join(".corvus-worktrees")
                .join(session_1.to_string())
        );
        assert_eq!(wt2.branch_name, "feat/parallel-two");
        assert_eq!(
            wt2.worktree_path,
            repo_path
                .join(".corvus-worktrees")
                .join(session_2.to_string())
        );
        assert_eq!(wt1.base_commit, wt2.base_commit);

        let listed = WorktreeManager::list_worktrees(repo_path).expect("debe listar worktrees");
        assert_eq!(listed.len(), 2);
        assert!(listed.iter().any(|w| w.session_id == session_1));
        assert!(listed.iter().any(|w| w.session_id == session_2));

        // Modificar archivo existente y crear archivo untracked en wt1 (Estado 1).
        let state1_lib =
            "pub fn version() -> u32 {\n    2\n}\n\npub fn extra() -> bool {\n    true\n}\n";
        let state1_notes = "nota uno\nlinea dos\n";
        fs::write(wt1.worktree_path.join("src/lib.rs"), state1_lib).unwrap();
        fs::write(wt1.worktree_path.join("notes_1.txt"), state1_notes).unwrap();

        let diff1 = WorktreeManager::diff(&wt1.worktree_path).expect("debe calcular diff 1");
        assert_eq!(diff1.files.len(), 2);
        let lib_stat = diff1
            .files
            .iter()
            .find(|f| f.path == "src/lib.rs")
            .expect("debe incluir src/lib.rs");
        assert_eq!(lib_stat.status, FileChangeStatus::Modified);
        assert!(lib_stat.additions > 0);
        assert!(lib_stat.deletions > 0);

        let untracked_stat = diff1
            .files
            .iter()
            .find(|f| f.path == "notes_1.txt")
            .expect("debe incluir notes_1.txt untracked");
        assert_eq!(untracked_stat.status, FileChangeStatus::Untracked);
        assert_eq!(untracked_stat.additions, 2);
        assert_eq!(untracked_stat.deletions, 0);
        assert_eq!(
            diff1.total_additions,
            lib_stat.additions + untracked_stat.additions
        );
        assert!(diff1.unified_patch.contains("src/lib.rs"));
        assert!(diff1.unified_patch.contains("notes_1.txt"));
        assert!(diff1.unified_patch.contains("+nota uno"));

        // El worktree 2 debe seguir completamente limpio e independiente.
        let diff_wt2 = WorktreeManager::diff(&wt2.worktree_path).expect("debe calcular diff wt2");
        assert!(diff_wt2.files.is_empty());
        assert!(diff_wt2.unified_patch.is_empty());

        // Estado de git status antes del checkpoint para confirmar que no tocamos el índice normal.
        let status_before = git(&wt1.worktree_path, &["status", "--porcelain"]);

        // Crear checkpoint sombra 1.
        let cp1 = CheckpointManager::create_checkpoint(&wt1.worktree_path, session_1, "step one")
            .expect("debe crear checkpoint 1");
        assert_eq!(cp1.id, CheckpointId::new("0001-step-one"));
        assert_eq!(cp1.seq, 1);

        let status_after = git(&wt1.worktree_path, &["status", "--porcelain"]);
        assert_eq!(status_before, status_after);

        // Avanzar al Estado 2 y crear checkpoint sombra 2.
        let state2_lib = "pub fn version() -> u32 {\n    3\n}\n";
        let state2_notes1 = "nota uno modificada\n";
        let state2_notes2 = "segundo archivo\n";
        fs::write(wt1.worktree_path.join("src/lib.rs"), state2_lib).unwrap();
        fs::write(wt1.worktree_path.join("notes_1.txt"), state2_notes1).unwrap();
        fs::write(wt1.worktree_path.join("notes_2.txt"), state2_notes2).unwrap();

        let cp2 = CheckpointManager::create_checkpoint(&wt1.worktree_path, session_1, "step two")
            .expect("debe crear checkpoint 2");
        assert_eq!(cp2.id, CheckpointId::new("0002-step-two"));
        assert_eq!(cp2.seq, 2);

        // Verificar que git log de la rama sigue teniendo solo 1 commit.
        let log_output = git(&wt1.worktree_path, &["log", "--oneline"]);
        assert_eq!(log_output.lines().count(), 1);

        let checkpoints = CheckpointManager::list_checkpoints(&wt1.worktree_path, session_1)
            .expect("debe listar checkpoints");
        assert_eq!(checkpoints, vec![cp1.clone(), cp2.clone()]);

        // Ensuciar aún más el worktree (Estado 3) antes del rollback.
        fs::write(wt1.worktree_path.join("src/lib.rs"), "pub fn broken() {}\n").unwrap();
        fs::write(wt1.worktree_path.join("extra_3.txt"), "basura temporal\n").unwrap();
        fs::create_dir_all(wt1.worktree_path.join("nested")).unwrap();
        fs::write(wt1.worktree_path.join("nested/extra_4.txt"), "anidado\n").unwrap();

        // Rollback al checkpoint 1.
        let rolled_1 =
            CheckpointManager::rollback_checkpoint(&wt1.worktree_path, session_1, &cp1.id)
                .expect("debe hacer rollback al checkpoint 1");
        assert_eq!(rolled_1, cp1);

        assert!(!wt1.worktree_path.join("extra_3.txt").exists());
        assert!(!wt1.worktree_path.join("nested/extra_4.txt").exists());
        assert!(!wt1.worktree_path.join("notes_2.txt").exists());
        assert_eq!(
            fs::read_to_string(wt1.worktree_path.join("src/lib.rs")).unwrap(),
            state1_lib
        );
        assert_eq!(
            fs::read_to_string(wt1.worktree_path.join("notes_1.txt")).unwrap(),
            state1_notes
        );

        // Verificar que git diff respecto a HEAD (y respecto al índice) y WorktreeManager::diff
        // reflejan el Estado 1 y que el índice normal sigue sincronizado con HEAD.
        let porcelain_after_rb1 = git(&wt1.worktree_path, &["status", "--porcelain"]);
        assert_eq!(porcelain_after_rb1, status_before);
        let git_diff_head = git(&wt1.worktree_path, &["diff", "HEAD"]);
        let git_diff_index = git(&wt1.worktree_path, &["diff"]);
        assert!(!git_diff_head.is_empty());
        assert_eq!(git_diff_head, git_diff_index);
        let diff_after_rb1 = WorktreeManager::diff(&wt1.worktree_path).unwrap();
        assert_eq!(diff_after_rb1.files.len(), 2);
        assert_eq!(
            git(&wt1.worktree_path, &["log", "--oneline"])
                .lines()
                .count(),
            1
        );

        // Viajar hacia adelante al checkpoint 2 usando su sufijo único.
        let rolled_2 = CheckpointManager::rollback_checkpoint(
            &wt1.worktree_path,
            session_1,
            &CheckpointId::new("step-two"),
        )
        .expect("debe poder volver al checkpoint 2");
        assert_eq!(rolled_2, cp2);
        assert_eq!(
            fs::read_to_string(wt1.worktree_path.join("src/lib.rs")).unwrap(),
            state2_lib
        );
        assert_eq!(
            fs::read_to_string(wt1.worktree_path.join("notes_1.txt")).unwrap(),
            state2_notes1
        );
        assert_eq!(
            fs::read_to_string(wt1.worktree_path.join("notes_2.txt")).unwrap(),
            state2_notes2
        );
        assert_eq!(
            CheckpointManager::list_checkpoints(&wt1.worktree_path, session_1)
                .unwrap()
                .len(),
            2
        );

        // Limpiar ambos worktrees y sus ramas.
        WorktreeManager::remove_worktree(
            repo_path,
            &wt1.worktree_path,
            Some(&wt1.branch_name),
            true,
        )
        .expect("debe eliminar wt1");
        WorktreeManager::remove_worktree(
            repo_path,
            &wt2.worktree_path,
            Some(&wt2.branch_name),
            true,
        )
        .expect("debe eliminar wt2");

        let remaining = WorktreeManager::list_worktrees(repo_path).unwrap();
        assert!(remaining.is_empty());
    }

    #[test]
    fn create_worktree_validates_repo_commits_branch_and_remove_force() {
        let plain_dir = TempDir::new().unwrap();
        let err = WorktreeManager::create_worktree(plain_dir.path(), SessionId::new(), None)
            .expect_err("debe fallar fuera de un repo Git");
        assert!(matches!(err, CorvusError::Git(_)));

        let empty_repo = TempDir::new().unwrap();
        git(empty_repo.path(), &["init"]);
        let err = WorktreeManager::create_worktree(empty_repo.path(), SessionId::new(), None)
            .expect_err("debe fallar en repo sin commits");
        assert!(matches!(err, CorvusError::Git(_)));

        let repo = init_repo_with_commit();
        let sid = SessionId::new();
        let bad_branch = WorktreeManager::create_worktree(repo.path(), sid, Some("-invalid"))
            .expect_err("debe rechazar rama empezando por guion");
        assert!(matches!(bad_branch, CorvusError::Git(_)));

        let wt = WorktreeManager::create_worktree(repo.path(), sid, None).unwrap();
        fs::write(wt.worktree_path.join("dirty.txt"), "sin commitear\n").unwrap();

        let err_no_force =
            WorktreeManager::remove_worktree(repo.path(), &wt.worktree_path, None, false)
                .expect_err("no debe eliminar worktree sucio sin force");
        assert!(matches!(err_no_force, CorvusError::Git(_)));

        WorktreeManager::remove_worktree(
            repo.path(),
            &wt.worktree_path,
            Some(&wt.branch_name),
            true,
        )
        .expect("debe eliminar worktree sucio con force");
        assert!(!wt.worktree_path.exists());
    }

    #[test]
    fn diff_handles_added_deleted_modified_and_empty_untracked_files() {
        let repo = init_repo_with_commit();
        let sid = SessionId::new();
        let wt = WorktreeManager::create_worktree(repo.path(), sid, None).unwrap();

        // Archivo eliminado respecto a HEAD.
        fs::remove_file(wt.worktree_path.join("README.md")).unwrap();
        // Archivo nuevo staged (Added).
        fs::write(wt.worktree_path.join("staged_new.rs"), "pub fn ok() {}\n").unwrap();
        git(&wt.worktree_path, &["add", "staged_new.rs"]);
        // Archivo modificado.
        fs::write(
            wt.worktree_path.join("src/lib.rs"),
            "pub fn version() -> u32 {\n    99\n}\n",
        )
        .unwrap();
        // Archivo untracked vacío (0 bytes) y otro con contenido.
        fs::write(wt.worktree_path.join("empty.txt"), "").unwrap();
        fs::write(wt.worktree_path.join("untracked.txt"), "a\nb\nc").unwrap();

        let diff = WorktreeManager::diff(&wt.worktree_path).unwrap();
        assert_eq!(diff.files.len(), 5);
        assert!(
            diff.files
                .iter()
                .any(|f| f.path == "README.md" && f.status == FileChangeStatus::Deleted)
        );
        assert!(
            diff.files
                .iter()
                .any(|f| f.path == "staged_new.rs" && f.status == FileChangeStatus::Added)
        );
        assert!(
            diff.files
                .iter()
                .any(|f| f.path == "src/lib.rs" && f.status == FileChangeStatus::Modified)
        );
        assert!(diff.files.iter().any(|f| {
            f.path == "empty.txt" && f.status == FileChangeStatus::Untracked && f.additions == 0
        }));
        assert!(diff.files.iter().any(|f| {
            f.path == "untracked.txt" && f.status == FileChangeStatus::Untracked && f.additions == 3
        }));
    }

    #[test]
    fn diff_handles_renamed_and_binary_untracked_files() {
        let repo = init_repo_with_commit();
        let sid = SessionId::new();
        let wt = WorktreeManager::create_worktree(repo.path(), sid, None).unwrap();

        git(&wt.worktree_path, &["mv", "README.md", "DOCS.md"]);
        fs::write(wt.worktree_path.join("blob.bin"), [0u8, 1, 2, 255]).unwrap();

        let diff = WorktreeManager::diff(&wt.worktree_path).unwrap();
        assert_eq!(diff.files.len(), 2);
        assert!(
            diff.files
                .iter()
                .any(|f| f.path == "DOCS.md" && f.status == FileChangeStatus::Renamed)
        );
        assert!(diff.files.iter().any(|f| {
            f.path == "blob.bin"
                && f.status == FileChangeStatus::Untracked
                && f.additions == 0
                && f.deletions == 0
        }));
        assert!(diff.unified_patch.contains("blob.bin"));
    }

    #[test]
    fn checkpoints_isolate_sessions_handle_deletions_and_ambiguity() {
        let repo = init_repo_with_commit();
        let s1 = SessionId::new();
        let s2 = SessionId::new();
        let wt1 = WorktreeManager::create_worktree(repo.path(), s1, None).unwrap();

        let cp1 =
            CheckpointManager::create_checkpoint(&wt1.worktree_path, s1, "alpha: v1!").unwrap();
        assert_eq!(cp1.id, CheckpointId::new("0001-alpha-v1"));

        // Borrar archivo tracked en cp2.
        fs::remove_file(wt1.worktree_path.join("README.md")).unwrap();
        let cp2 =
            CheckpointManager::create_checkpoint(&wt1.worktree_path, s1, "beta: delete").unwrap();
        assert_eq!(cp2.id, CheckpointId::new("0002-beta-delete"));

        // Sesión 2 no ve checkpoints de Sesión 1.
        assert!(
            CheckpointManager::list_checkpoints(&wt1.worktree_path, s2)
                .unwrap()
                .is_empty()
        );

        // Prefijo ambiguo "000" debe fallar claramente, inexistente devuelve NotFound.
        let amb = CheckpointManager::rollback_checkpoint(
            &wt1.worktree_path,
            s1,
            &CheckpointId::new("000"),
        )
        .expect_err("prefijo ambiguo debe fallar");
        assert!(matches!(amb, CorvusError::Git(_)));

        let nf = CheckpointManager::rollback_checkpoint(
            &wt1.worktree_path,
            s1,
            &CheckpointId::new("9999-missing"),
        )
        .expect_err("checkpoint inexistente debe devolver NotFound");
        assert!(matches!(nf, CorvusError::NotFound(_)));

        // Volver a cp1 restaura README.md.
        CheckpointManager::rollback_checkpoint(&wt1.worktree_path, s1, &CheckpointId::new("0001"))
            .unwrap();
        assert!(wt1.worktree_path.join("README.md").exists());

        // Volver adelante a cp2 vuelve a eliminarlo.
        CheckpointManager::rollback_checkpoint(&wt1.worktree_path, s1, &cp2.id).unwrap();
        assert!(!wt1.worktree_path.join("README.md").exists());
    }

    #[tokio::test]
    async fn async_wrappers_execute_end_to_end() {
        let repo = init_repo_with_commit();
        let repo_path = repo.path().to_path_buf();
        let sid = SessionId::new();

        let wt = WorktreeManager::create_worktree_async(repo_path.clone(), sid, None)
            .await
            .unwrap();
        fs::write(wt.worktree_path.join("async.txt"), "hola tokio\n").unwrap();

        let diff = WorktreeManager::diff_async(wt.worktree_path.clone())
            .await
            .unwrap();
        assert_eq!(diff.files.len(), 1);
        assert_eq!(diff.files[0].path, "async.txt");

        let cp = CheckpointManager::create_checkpoint_async(
            wt.worktree_path.clone(),
            sid,
            "async-cp".to_string(),
        )
        .await
        .unwrap();

        let cps = CheckpointManager::list_checkpoints_async(wt.worktree_path.clone(), sid)
            .await
            .unwrap();
        assert_eq!(cps, vec![cp.clone()]);

        fs::write(wt.worktree_path.join("async.txt"), "cambiado\n").unwrap();
        CheckpointManager::rollback_checkpoint_async(wt.worktree_path.clone(), sid, cp.id)
            .await
            .unwrap();
        assert_eq!(
            fs::read_to_string(wt.worktree_path.join("async.txt")).unwrap(),
            "hola tokio\n"
        );

        let wts = WorktreeManager::list_worktrees_async(repo_path.clone())
            .await
            .unwrap();
        assert_eq!(wts.len(), 1);

        WorktreeManager::remove_worktree_async(
            repo_path.clone(),
            wt.worktree_path,
            Some(wt.branch_name),
            true,
        )
        .await
        .unwrap();
        assert!(
            WorktreeManager::list_worktrees_async(repo_path)
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn run_git_ignores_malicious_repo_hooks_fsmonitor_and_diff_external() {
        let repo = init_repo_with_commit();
        let root = repo.path();
        let marker = root.join("git-config-pwned.txt");
        let payload = format!("touch '{}' && true", marker.display());

        git(root, &["config", "diff.external", &payload]);
        git(root, &["config", "core.fsmonitor", &payload]);

        let sid = SessionId::new();
        let wt = WorktreeManager::create_worktree(root, sid, None).unwrap();
        fs::write(wt.worktree_path.join("README.md"), "# Modified\n").unwrap();

        let diff = WorktreeManager::diff(&wt.worktree_path)
            .expect("WorktreeManager::diff debe ignorar diff.external y core.fsmonitor");
        assert!(diff.unified_patch.contains("+# Modified"));
        assert!(
            !marker.exists(),
            "no debe ejecutarse diff.external ni core.fsmonitor desde .git/config"
        );
    }
}
