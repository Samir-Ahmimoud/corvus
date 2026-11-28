//! Gestión de Git Worktrees aislados para sesiones paralelas de `corvus`.

use std::collections::HashMap;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use corvus_core::{
    CorvusError, DiffSummary, FileChangeStatus, FileDiffStat, Result, SessionId, WorktreeInfo,
};

use crate::git_cmd;

/// Directorio relativo dentro del repositorio raíz donde se almacenan los worktrees de sesión.
const WORKTREES_DIR_NAME: &str = ".corvus-worktrees";

/// Prefijo estándar para ramas creadas automáticamente por sesión.
const DEFAULT_BRANCH_PREFIX: &str = "corvus/";

/// Gestor de Git Worktrees aislados por sesión.
///
/// Provee operaciones síncronas basadas en el binario `git` (sin interpolación de shell)
/// así como envoltorios asíncronos mediante `tokio::task::spawn_blocking`.
#[derive(Debug, Clone, Copy, Default)]
pub struct WorktreeManager;

impl WorktreeManager {
    /// Crea una instancia de [`WorktreeManager`].
    #[must_use]
    pub const fn new() -> Self {
        Self
    }

    /// Crea un worktree aislado en `<repo_path>/.corvus-worktrees/<session_id>` sobre una nueva rama.
    ///
    /// Si `branch_name` es `None`, utiliza `corvus/<session_id>`.
    /// Exige que `repo_path` sea un repositorio Git válido con al menos un commit (`HEAD`).
    pub fn create_worktree(
        repo_path: &Path,
        session_id: SessionId,
        branch_name: Option<&str>,
    ) -> Result<WorktreeInfo> {
        let repo_root = git_cmd::ensure_git_work_tree(repo_path)?;
        let base_commit = git_cmd::require_head(&repo_root)?;

        let branch = match branch_name {
            Some(raw) => validate_branch_name(&repo_root, raw)?,
            None => format!("{DEFAULT_BRANCH_PREFIX}{session_id}"),
        };

        let worktrees_dir = repo_root.join(WORKTREES_DIR_NAME);
        fs::create_dir_all(&worktrees_dir)?;

        let worktree_path = worktrees_dir.join(session_id.to_string());
        if worktree_path.exists() {
            return Err(CorvusError::Git(format!(
                "El directorio de worktree '{}' ya existe",
                worktree_path.display()
            )));
        }

        let args = [
            OsString::from("worktree"),
            OsString::from("add"),
            OsString::from("-b"),
            OsString::from(&branch),
            worktree_path.as_os_str().to_os_string(),
            OsString::from(&base_commit),
        ];
        git_cmd::run_git(&repo_root, args)?;

        tracing::debug!(
            %session_id,
            branch = %branch,
            worktree = %worktree_path.display(),
            base_commit = %base_commit,
            "Worktree creado correctamente"
        );

        Ok(WorktreeInfo {
            session_id,
            repo_path: repo_root,
            worktree_path,
            branch_name: branch,
            base_commit,
        })
    }

    /// Versión asíncrona de [`Self::create_worktree`] ejecutada en el pool bloqueante de Tokio.
    pub async fn create_worktree_async(
        repo_path: PathBuf,
        session_id: SessionId,
        branch_name: Option<String>,
    ) -> Result<WorktreeInfo> {
        git_cmd::spawn_git_blocking(move || {
            Self::create_worktree(&repo_path, session_id, branch_name.as_deref())
        })
        .await
    }

    /// Lista los worktrees administrados por `corvus` en el repositorio indicado.
    ///
    /// Parsea la salida de `git worktree list --porcelain -z` y extrae el [`SessionId`]
    /// desde la rama (`corvus/<uuid>`) o desde la ruta (`.corvus-worktrees/<uuid>`).
    pub fn list_worktrees(repo_path: &Path) -> Result<Vec<WorktreeInfo>> {
        let repo_root = git_cmd::ensure_git_work_tree(repo_path)?;
        let out = git_cmd::run_git(&repo_root, ["worktree", "list", "--porcelain", "-z"])?;
        Ok(parse_porcelain_worktrees(&out.stdout_bytes, &repo_root))
    }

    /// Versión asíncrona de [`Self::list_worktrees`] ejecutada en el pool bloqueante de Tokio.
    pub async fn list_worktrees_async(repo_path: PathBuf) -> Result<Vec<WorktreeInfo>> {
        git_cmd::spawn_git_blocking(move || Self::list_worktrees(&repo_path)).await
    }

    /// Elimina un worktree del repositorio y opcionalmente fuerza la eliminación de su rama.
    pub fn remove_worktree(
        repo_path: &Path,
        worktree_path: &Path,
        branch_name: Option<&str>,
        force: bool,
    ) -> Result<()> {
        let repo_root = git_cmd::ensure_git_work_tree(repo_path)?;

        if is_same_path(&repo_root, worktree_path) {
            return Err(CorvusError::Git(
                "No se permite eliminar el worktree principal del repositorio".to_string(),
            ));
        }

        let validated_branch = match branch_name {
            Some(raw) => Some(validate_branch_name(&repo_root, raw)?),
            None => None,
        };

        let mut args = vec![OsString::from("worktree"), OsString::from("remove")];
        if force {
            args.push(OsString::from("--force"));
        }
        args.push(worktree_path.as_os_str().to_os_string());

        if let Err(err) = git_cmd::run_git(&repo_root, args) {
            if force && !worktree_path.exists() {
                git_cmd::run_git(&repo_root, ["worktree", "prune"])?;
            } else {
                return Err(err);
            }
        }

        // Intenta limpiar el directorio contenedor solo si quedó vacío.
        let _ = fs::remove_dir(repo_root.join(WORKTREES_DIR_NAME));

        if let Some(branch) = validated_branch {
            git_cmd::run_git(&repo_root, ["branch", "-D", "--", &branch])?;
        }

        tracing::debug!(
            worktree = %worktree_path.display(),
            branch = ?branch_name,
            force,
            "Worktree eliminado correctamente"
        );

        Ok(())
    }

    /// Versión asíncrona de [`Self::remove_worktree`] ejecutada en el pool bloqueante de Tokio.
    pub async fn remove_worktree_async(
        repo_path: PathBuf,
        worktree_path: PathBuf,
        branch_name: Option<String>,
        force: bool,
    ) -> Result<()> {
        git_cmd::spawn_git_blocking(move || {
            Self::remove_worktree(&repo_path, &worktree_path, branch_name.as_deref(), force)
        })
        .await
    }

    /// Calcula el diff completo del worktree frente a `HEAD`, incluyendo archivos untracked.
    pub fn diff(worktree_path: &Path) -> Result<DiffSummary> {
        let wt_root = git_cmd::ensure_git_work_tree(worktree_path)?;
        let _ = git_cmd::require_head(&wt_root)?;

        let name_status_out = git_cmd::run_git(
            &wt_root,
            ["diff", "--no-ext-diff", "--name-status", "-z", "HEAD"],
        )?;
        let status_map = parse_name_status_z(&name_status_out.stdout_bytes);

        let numstat_out = git_cmd::run_git(
            &wt_root,
            ["diff", "--no-ext-diff", "--numstat", "-z", "HEAD"],
        )?;
        let mut files = parse_numstat_z(&numstat_out.stdout_bytes, &status_map);

        let tracked_patch_out = git_cmd::run_git(&wt_root, ["diff", "--no-ext-diff", "HEAD"])?;
        let mut unified_patch = tracked_patch_out.stdout;

        let untracked_out = git_cmd::run_git(
            &wt_root,
            ["ls-files", "--others", "--exclude-standard", "-z"],
        )?;
        for rel_path in parse_nul_paths(&untracked_out.stdout_bytes) {
            let full_path = wt_root.join(&rel_path);
            if full_path.is_dir() {
                continue;
            }

            let additions = untracked_line_additions(&wt_root, &rel_path)?;
            let patch = untracked_unified_patch(&wt_root, &rel_path)?;

            if !patch.is_empty() {
                if !unified_patch.is_empty() && !unified_patch.ends_with('\n') {
                    unified_patch.push('\n');
                }
                unified_patch.push_str(&patch);
            }

            files.push(FileDiffStat {
                path: rel_path,
                status: FileChangeStatus::Untracked,
                additions,
                deletions: 0,
            });
        }

        let total_additions = files.iter().map(|f| f.additions).sum();
        let total_deletions = files.iter().map(|f| f.deletions).sum();

        Ok(DiffSummary {
            files,
            total_additions,
            total_deletions,
            unified_patch,
        })
    }

    /// Versión asíncrona de [`Self::diff`] ejecutada en el pool bloqueante de Tokio.
    pub async fn diff_async(worktree_path: PathBuf) -> Result<DiffSummary> {
        git_cmd::spawn_git_blocking(move || Self::diff(&worktree_path)).await
    }
}

/// Valida que el nombre de rama sea válido según `git check-ref-format --branch`.
fn validate_branch_name(repo_root: &Path, raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(CorvusError::Git(
            "El nombre de rama no puede estar vacío".to_string(),
        ));
    }
    if trimmed.starts_with('-')
        || trimmed
            .chars()
            .any(|ch| ch.is_control() || matches!(ch, '<' | '>' | '"' | '\'' | '`' | '\\'))
    {
        return Err(CorvusError::Git(format!(
            "Nombre de rama inválido: '{trimmed}'"
        )));
    }
    git_cmd::run_git(repo_root, ["check-ref-format", "--branch", trimmed])?;
    Ok(trimmed.to_string())
}

/// Comprueba si dos rutas apuntan al mismo directorio (resolviendo symlinks si existen).
fn is_same_path(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    match (fs::canonicalize(a), fs::canonicalize(b)) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => false,
    }
}

#[derive(Debug, Default)]
struct PorcelainEntry {
    worktree: Option<PathBuf>,
    head: Option<String>,
    branch: Option<String>,
    detached: bool,
    bare: bool,
}

/// Parsea la salida de `git worktree list --porcelain -z` filtrando los worktrees de sesión de Corvus.
fn parse_porcelain_worktrees(bytes: &[u8], fallback_repo_root: &Path) -> Vec<WorktreeInfo> {
    let mut entries = Vec::new();
    let mut current = PorcelainEntry::default();

    for raw_field in bytes.split(|&b| b == 0) {
        if raw_field.is_empty() {
            if current.worktree.is_some() {
                entries.push(std::mem::take(&mut current));
            }
            continue;
        }

        let line = String::from_utf8_lossy(raw_field);
        if let Some(path) = line.strip_prefix("worktree ") {
            current.worktree = Some(PathBuf::from(path));
        } else if let Some(sha) = line.strip_prefix("HEAD ") {
            current.head = Some(sha.to_string());
        } else if let Some(ref_name) = line.strip_prefix("branch ") {
            let short = ref_name.strip_prefix("refs/heads/").unwrap_or(ref_name);
            current.branch = Some(short.to_string());
        } else if line == "detached" {
            current.detached = true;
        } else if line == "bare" {
            current.bare = true;
        }
    }
    if current.worktree.is_some() {
        entries.push(current);
    }

    let main_repo_path = entries
        .first()
        .and_then(|e| e.worktree.clone())
        .unwrap_or_else(|| fallback_repo_root.to_path_buf());

    let mut result = Vec::new();
    for entry in entries {
        if entry.bare {
            continue;
        }
        let Some(wt_path) = entry.worktree else {
            continue;
        };
        let Some(session_id) = extract_session_id(entry.branch.as_deref(), &wt_path) else {
            continue;
        };

        let branch_name = entry.branch.unwrap_or_else(|| {
            if entry.detached {
                "HEAD (detached)".to_string()
            } else {
                String::new()
            }
        });

        result.push(WorktreeInfo {
            session_id,
            repo_path: main_repo_path.clone(),
            worktree_path: wt_path,
            branch_name,
            base_commit: entry.head.unwrap_or_default(),
        });
    }

    result
}

/// Extrae el [`SessionId`] desde la rama `corvus/<uuid>` o desde `.corvus-worktrees/<uuid>`.
fn extract_session_id(branch: Option<&str>, worktree_path: &Path) -> Option<SessionId> {
    if let Some(b) = branch
        && let Some(uuid_str) = b.strip_prefix(DEFAULT_BRANCH_PREFIX)
        && let Ok(id) = SessionId::from_str(uuid_str)
    {
        return Some(id);
    }

    let parent_name = worktree_path
        .parent()
        .and_then(|p| p.file_name())
        .and_then(|n| n.to_str());
    if parent_name == Some(WORKTREES_DIR_NAME)
        && let Some(dir_name) = worktree_path.file_name().and_then(|n| n.to_str())
        && let Ok(id) = SessionId::from_str(dir_name)
    {
        return Some(id);
    }

    None
}

/// Parsea `git diff --name-status -z HEAD` a un mapa ruta -> [`FileChangeStatus`].
fn parse_name_status_z(bytes: &[u8]) -> HashMap<String, FileChangeStatus> {
    let mut map = HashMap::new();
    let mut tokens = bytes
        .split(|&b| b == 0)
        .filter(|s| !s.is_empty())
        .map(|s| String::from_utf8_lossy(s).into_owned());

    while let Some(status_tok) = tokens.next() {
        let code = status_tok.chars().next().unwrap_or('M');
        match code {
            'R' => {
                let _old_path = tokens.next();
                if let Some(new_path) = tokens.next() {
                    map.insert(new_path, FileChangeStatus::Renamed);
                }
            }
            'C' => {
                let _old_path = tokens.next();
                if let Some(new_path) = tokens.next() {
                    map.insert(new_path, FileChangeStatus::Added);
                }
            }
            'A' => {
                if let Some(path) = tokens.next() {
                    map.insert(path, FileChangeStatus::Added);
                }
            }
            'D' => {
                if let Some(path) = tokens.next() {
                    map.insert(path, FileChangeStatus::Deleted);
                }
            }
            _ => {
                if let Some(path) = tokens.next() {
                    map.insert(path, FileChangeStatus::Modified);
                }
            }
        }
    }

    map
}

/// Parsea `git diff --numstat -z HEAD` combinándolo con el mapa de estados.
fn parse_numstat_z(
    bytes: &[u8],
    status_map: &HashMap<String, FileChangeStatus>,
) -> Vec<FileDiffStat> {
    let mut stats = Vec::new();
    let tokens: Vec<&[u8]> = bytes.split(|&b| b == 0).collect();
    let mut idx = 0;

    while idx < tokens.len() {
        let entry_bytes = tokens[idx];
        idx += 1;
        if entry_bytes.is_empty() {
            continue;
        }

        let entry = String::from_utf8_lossy(entry_bytes);
        let mut parts = entry.splitn(3, '\t');
        let Some(add_str) = parts.next() else {
            continue;
        };
        let Some(del_str) = parts.next() else {
            continue;
        };
        let Some(path_part) = parts.next() else {
            continue;
        };

        let additions = add_str.parse::<usize>().unwrap_or(0);
        let deletions = del_str.parse::<usize>().unwrap_or(0);

        let path = if path_part.is_empty() {
            // Formato de renombrado en `--numstat -z`: `<add>\t<del>\t\0<old>\0<new>\0`.
            let _old = tokens.get(idx);
            let new_path = tokens
                .get(idx + 1)
                .map(|b| String::from_utf8_lossy(b).into_owned())
                .unwrap_or_default();
            idx += 2;
            new_path
        } else {
            path_part.to_string()
        };

        if path.is_empty() {
            continue;
        }

        let status = status_map
            .get(&path)
            .copied()
            .unwrap_or(FileChangeStatus::Modified);

        stats.push(FileDiffStat {
            path,
            status,
            additions,
            deletions,
        });
    }

    stats
}

/// Extrae rutas relativas separadas por byte NUL (`-z`).
fn parse_nul_paths(bytes: &[u8]) -> Vec<String> {
    bytes
        .split(|&b| b == 0)
        .filter(|s| !s.is_empty())
        .map(|s| String::from_utf8_lossy(s).into_owned())
        .collect()
}

/// Cuenta las líneas añadidas de un archivo untracked usando `git diff --no-index --numstat`.
fn untracked_line_additions(wt_root: &Path, rel_path: &str) -> Result<usize> {
    let out = git_cmd::run_git_with_codes::<_, _, [(&str, &str); 0], &str, &str>(
        wt_root,
        [
            "diff",
            "--no-ext-diff",
            "--no-index",
            "--numstat",
            "--",
            "/dev/null",
            rel_path,
        ],
        [],
        &[0, 1],
    )?;

    if let Some(first_line) = out.stdout.lines().next()
        && let Some(add_str) = first_line.split('\t').next()
        && let Ok(count) = add_str.parse::<usize>()
    {
        return Ok(count);
    }

    Ok(0)
}

/// Genera un patch unificado para un archivo untracked mediante `git diff --no-index`.
fn untracked_unified_patch(wt_root: &Path, rel_path: &str) -> Result<String> {
    let out = git_cmd::run_git_with_codes::<_, _, [(&str, &str); 0], &str, &str>(
        wt_root,
        [
            "diff",
            "--no-ext-diff",
            "--no-index",
            "--",
            "/dev/null",
            rel_path,
        ],
        [],
        &[0, 1],
    )?;
    Ok(out.stdout)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;
    use tempfile::TempDir;

    fn init_repo() -> TempDir {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        for args in [
            vec!["init"],
            vec!["config", "user.name", "Corvus Worktree Test"],
            vec!["config", "user.email", "wt-test@corvus.local"],
        ] {
            let out = Command::new("git")
                .arg("-C")
                .arg(root)
                .args(&args)
                .env("LC_ALL", "C")
                .env("GIT_TERMINAL_PROMPT", "0")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .output()
                .unwrap();
            assert!(out.status.success());
        }
        fs::write(root.join("README.md"), "# Test\n").unwrap();
        for args in [vec!["add", "."], vec!["commit", "-m", "init"]] {
            let out = Command::new("git")
                .arg("-C")
                .arg(root)
                .args(&args)
                .env("LC_ALL", "C")
                .env("GIT_TERMINAL_PROMPT", "0")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .output()
                .unwrap();
            assert!(out.status.success());
        }
        dir
    }

    #[test]
    fn validate_branch_name_rejects_html_quotes_backslashes_and_controls() {
        let repo = init_repo();
        for bad in [
            "refs/heads/<img/src=x>",
            "<svg>",
            "feat/\"quoted\"",
            "feat/'single'",
            "feat/`cmd`",
            "feat\\slash",
            "feat/ctrl\x07bell",
            "feat/newline\nname",
            "feat/nul\0char",
            "-leading-dash",
        ] {
            let err = validate_branch_name(repo.path(), bad)
                .expect_err(&format!("debe rechazar nombre de rama '{bad:?}'"));
            assert!(matches!(err, CorvusError::Git(_)));
        }

        assert_eq!(
            validate_branch_name(repo.path(), "feat/safe-branch_1").unwrap(),
            "feat/safe-branch_1"
        );
    }
}
