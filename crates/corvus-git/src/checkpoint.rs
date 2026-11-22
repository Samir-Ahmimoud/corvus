//! Gestión de Checkpoints Git Sombra (*Time-Travel*) para sesiones de `corvus`.
//!
//! Los checkpoints se almacenan bajo `refs/corvus-checkpoints/<session_id>/` usando un
//! `GIT_INDEX_FILE` temporal aislado, de modo que nunca modifican `HEAD`, el índice
//! normal del usuario ni el `git log` visible de la rama.

use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use corvus_core::{CheckpointId, CheckpointInfo, CorvusError, Result, SessionId};
use uuid::Uuid;

use crate::git_cmd;

/// Prefijo de referencias sombra donde `corvus` guarda los checkpoints por sesión.
const CHECKPOINT_REF_PREFIX: &str = "refs/corvus-checkpoints";

/// Longitud máxima de la etiqueta sanitizada incluida en el nombre de la referencia.
const MAX_SANITIZED_LABEL_LEN: usize = 64;

/// Gestor de checkpoints sombra (*time-travel*) sin mutar el historial visible de la rama.
#[derive(Debug, Clone, Copy, Default)]
pub struct CheckpointManager;

impl CheckpointManager {
    /// Crea una instancia de [`CheckpointManager`].
    #[must_use]
    pub const fn new() -> Self {
        Self
    }

    /// Crea un checkpoint sombra del estado actual del worktree (incluyendo archivos untracked)
    /// sin tocar `HEAD`, el índice normal ni `git log`.
    pub fn create_checkpoint(
        worktree_path: &Path,
        session_id: SessionId,
        label: &str,
    ) -> Result<CheckpointInfo> {
        let wt_root = git_cmd::ensure_git_work_tree(worktree_path)?;
        let existing = Self::list_checkpoints(&wt_root, session_id)?;

        let seq = existing.iter().map(|c| c.seq).max().unwrap_or(0) + 1;
        let parent_commit = existing.last().map(|c| c.commit_hash.as_str());

        let sanitized_label = sanitize_label(label);
        let id_str = format!("{seq:04}-{sanitized_label}");
        let ref_name = format!("{CHECKPOINT_REF_PREFIX}/{session_id}/{id_str}");
        let commit_message = normalize_commit_label(label);

        let temp_idx = TempIndexDir::new()?;
        let index_env = [
            ("GIT_INDEX_FILE", temp_idx.index_path.as_os_str()),
            ("GIT_WORK_TREE", wt_root.as_os_str()),
        ];

        if git_cmd::resolve_head_optional(&wt_root)?.is_some() {
            git_cmd::run_git_env(&wt_root, ["read-tree", "HEAD"], index_env)?;
        }

        git_cmd::run_git_env(&wt_root, ["add", "-A"], index_env)?;

        let tree_out = git_cmd::run_git_env(
            &wt_root,
            ["write-tree"],
            [("GIT_INDEX_FILE", temp_idx.index_path.as_os_str())],
        )?;
        let tree_hash = tree_out.stdout.trim().to_string();

        let mut commit_args = vec![OsString::from("commit-tree"), OsString::from(&tree_hash)];
        if let Some(parent) = parent_commit {
            commit_args.push(OsString::from("-p"));
            commit_args.push(OsString::from(parent));
        }
        commit_args.push(OsString::from("-m"));
        commit_args.push(OsString::from(&commit_message));

        let commit_out = if has_git_identity(&wt_root) {
            git_cmd::run_git(&wt_root, commit_args)?
        } else {
            git_cmd::run_git_env(
                &wt_root,
                commit_args,
                [
                    ("GIT_AUTHOR_NAME", "corvus"),
                    ("GIT_AUTHOR_EMAIL", "corvus@local"),
                    ("GIT_COMMITTER_NAME", "corvus"),
                    ("GIT_COMMITTER_EMAIL", "corvus@local"),
                ],
            )?
        };
        let commit_hash = commit_out.stdout.trim().to_string();

        git_cmd::run_git(&wt_root, ["update-ref", &ref_name, &commit_hash])?;

        let date_out = git_cmd::run_git(&wt_root, ["show", "-s", "--format=%cI", &commit_hash])?;
        let created_at = parse_git_timestamp(date_out.stdout.trim())?;

        tracing::debug!(
            %session_id,
            checkpoint_id = %id_str,
            %tree_hash,
            %commit_hash,
            "Checkpoint sombra creado correctamente"
        );

        Ok(CheckpointInfo {
            id: CheckpointId::new(id_str),
            session_id,
            seq,
            label: commit_message,
            tree_hash,
            commit_hash,
            ref_name,
            created_at,
        })
    }

    /// Versión asíncrona de [`Self::create_checkpoint`] ejecutada en el pool bloqueante de Tokio.
    pub async fn create_checkpoint_async(
        worktree_path: PathBuf,
        session_id: SessionId,
        label: String,
    ) -> Result<CheckpointInfo> {
        git_cmd::spawn_git_blocking(move || {
            Self::create_checkpoint(&worktree_path, session_id, &label)
        })
        .await
    }

    /// Lista todos los checkpoints sombra de una sesión ordenados por `seq` ascendente.
    pub fn list_checkpoints(
        worktree_path: &Path,
        session_id: SessionId,
    ) -> Result<Vec<CheckpointInfo>> {
        let wt_root = git_cmd::ensure_git_work_tree(worktree_path)?;
        let prefix = format!("{CHECKPOINT_REF_PREFIX}/{session_id}/");

        let out = git_cmd::run_git(
            &wt_root,
            [
                "for-each-ref",
                "--format=%(refname)%00%(objectname)%00%(tree)%00%(committerdate:iso-strict)%00%(contents:subject)",
                &prefix,
            ],
        )?;

        let mut checkpoints = Vec::new();
        for line in out.stdout.lines() {
            if line.trim().is_empty() {
                continue;
            }
            let parts: Vec<&str> = line.splitn(5, '\0').collect();
            if parts.len() != 5 {
                return Err(CorvusError::Git(format!(
                    "Salida inesperada de git for-each-ref para checkpoint: '{line}'"
                )));
            }

            let ref_name = parts[0].to_string();
            let commit_hash = parts[1].to_string();
            let tree_hash = parts[2].to_string();
            let created_at = parse_git_timestamp(parts[3])?;
            let label = parts[4].to_string();

            let id_str = ref_name
                .strip_prefix(&prefix)
                .ok_or_else(|| {
                    CorvusError::Git(format!(
                        "Referencia '{ref_name}' no coincide con el prefijo '{prefix}'"
                    ))
                })?
                .to_string();

            let seq = parse_seq_from_id(&id_str)?;

            checkpoints.push(CheckpointInfo {
                id: CheckpointId::new(id_str),
                session_id,
                seq,
                label,
                tree_hash,
                commit_hash,
                ref_name,
                created_at,
            });
        }

        checkpoints.sort_by(|a, b| {
            a.seq
                .cmp(&b.seq)
                .then_with(|| a.id.as_str().cmp(b.id.as_str()))
        });
        Ok(checkpoints)
    }

    /// Versión asíncrona de [`Self::list_checkpoints`] ejecutada en el pool bloqueante de Tokio.
    pub async fn list_checkpoints_async(
        worktree_path: PathBuf,
        session_id: SessionId,
    ) -> Result<Vec<CheckpointInfo>> {
        git_cmd::spawn_git_blocking(move || Self::list_checkpoints(&worktree_path, session_id))
            .await
    }

    /// Restaura el contenido exacto del worktree al árbol de un checkpoint (viaje atrás o adelante).
    ///
    /// Limpia archivos untracked (`git clean -fd`), aplica el `tree_hash` mediante
    /// `git read-tree --reset -u <tree_hash>` y re-sincroniza el índice del worktree con
    /// `HEAD` (`git reset --mixed HEAD`) sin alterar los archivos restaurados ni el `git log`.
    /// Las referencias de checkpoints permanecen intactas para poder viajar adelante o atrás.
    pub fn rollback_checkpoint(
        worktree_path: &Path,
        session_id: SessionId,
        checkpoint_id: &CheckpointId,
    ) -> Result<CheckpointInfo> {
        let wt_root = git_cmd::ensure_git_work_tree(worktree_path)?;
        let checkpoints = Self::list_checkpoints(&wt_root, session_id)?;
        let target = find_checkpoint(&checkpoints, session_id, checkpoint_id)?;

        // 1. Elimina archivos y directorios untracked antes de reconstruir el árbol.
        git_cmd::run_git(&wt_root, ["clean", "-fd"])?;

        // 2. Restaura índice y working tree al tree_hash exacto del checkpoint.
        git_cmd::run_git(&wt_root, ["read-tree", "--reset", "-u", &target.tree_hash])?;

        // 3. Sincroniza el índice normal con HEAD sin tocar los archivos restaurados del worktree.
        if git_cmd::resolve_head_optional(&wt_root)?.is_some() {
            git_cmd::run_git(&wt_root, ["reset", "--mixed", "--quiet", "HEAD"])?;
        } else {
            git_cmd::run_git(&wt_root, ["read-tree", "--empty"])?;
        }

        tracing::debug!(
            %session_id,
            checkpoint_id = %target.id,
            tree_hash = %target.tree_hash,
            "Rollback al checkpoint sombra completado"
        );

        Ok(target)
    }

    /// Versión asíncrona de [`Self::rollback_checkpoint`] ejecutada en el pool bloqueante de Tokio.
    pub async fn rollback_checkpoint_async(
        worktree_path: PathBuf,
        session_id: SessionId,
        checkpoint_id: CheckpointId,
    ) -> Result<CheckpointInfo> {
        git_cmd::spawn_git_blocking(move || {
            Self::rollback_checkpoint(&worktree_path, session_id, &checkpoint_id)
        })
        .await
    }
}

/// Directorio temporal RAII para alojar un `GIT_INDEX_FILE` aislado.
///
/// El archivo `index` dentro del directorio no se crea vacío de antemano, permitiendo que
/// `git read-tree` o `git add -A` lo inicialicen limpiamente.
struct TempIndexDir {
    dir: PathBuf,
    index_path: PathBuf,
}

impl TempIndexDir {
    fn new() -> Result<Self> {
        let base = std::env::temp_dir();
        for _ in 0..8 {
            let dir = base.join(format!("corvus-git-index-{}", Uuid::new_v4()));
            match fs::create_dir(&dir) {
                Ok(()) => {
                    let index_path = dir.join("index");
                    return Ok(Self { dir, index_path });
                }
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(err) => return Err(err.into()),
            }
        }
        Err(CorvusError::Git(
            "No se pudo crear un directorio temporal único para GIT_INDEX_FILE".to_string(),
        ))
    }
}

impl Drop for TempIndexDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

/// Comprueba si Git ya tiene identidad de autor/committer configurada en el entorno o repo.
fn has_git_identity(wt_root: &Path) -> bool {
    git_cmd::run_git(wt_root, ["var", "GIT_AUTHOR_IDENT"]).is_ok()
        && git_cmd::run_git(wt_root, ["var", "GIT_COMMITTER_IDENT"]).is_ok()
}

/// Normaliza la etiqueta para almacenarla como mensaje de una línea en el commit sombra.
fn normalize_commit_label(label: &str) -> String {
    let joined = label
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    if joined.is_empty() {
        "checkpoint".to_string()
    } else {
        joined
    }
}

/// Sanitiza una etiqueta arbitraria para formar un componente seguro de referencia Git.
fn sanitize_label(label: &str) -> String {
    let mut out = String::with_capacity(label.len().min(MAX_SANITIZED_LABEL_LEN));
    let mut prev_dash = false;

    for ch in label.chars() {
        if out.len() >= MAX_SANITIZED_LABEL_LEN {
            break;
        }
        if ch.is_ascii_alphanumeric() || ch == '_' {
            out.push(ch);
            prev_dash = false;
        } else if !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
    }

    while out.ends_with('-') {
        out.pop();
    }

    if out.is_empty() {
        "checkpoint".to_string()
    } else {
        out
    }
}

/// Extrae el número secuencial `seq` de un identificador con formato `NNNN-<label>`.
fn parse_seq_from_id(id_str: &str) -> Result<u64> {
    let seq_part = id_str.split('-').next().unwrap_or(id_str);
    seq_part.parse::<u64>().map_err(|e| {
        CorvusError::Git(format!(
            "No se pudo parsear el número secuencial del checkpoint '{id_str}': {e}"
        ))
    })
}

/// Parsea una fecha ISO-8601 estricta emitida por Git a `DateTime<Utc>`.
fn parse_git_timestamp(raw: &str) -> Result<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(raw)
        .map(|dt| dt.with_timezone(&Utc))
        .map_err(|e| CorvusError::Git(format!("Marca temporal Git inválida '{raw}': {e}")))
}

/// Busca un checkpoint por identificador exacto, o por prefijo/sufijo único.
fn find_checkpoint(
    checkpoints: &[CheckpointInfo],
    session_id: SessionId,
    query_id: &CheckpointId,
) -> Result<CheckpointInfo> {
    let query = query_id.as_str().trim();
    if query.is_empty() {
        return Err(CorvusError::NotFound(
            "El identificador de checkpoint no puede estar vacío".to_string(),
        ));
    }

    if let Some(exact) = checkpoints
        .iter()
        .find(|cp| cp.id.as_str() == query || cp.ref_name == query || cp.commit_hash == query)
    {
        return Ok(exact.clone());
    }

    let prefix_matches: Vec<&CheckpointInfo> = checkpoints
        .iter()
        .filter(|cp| cp.id.as_str().starts_with(query) || cp.commit_hash.starts_with(query))
        .collect();
    match prefix_matches.as_slice() {
        [only] => return Ok((*only).clone()),
        [_, _, ..] => {
            return Err(CorvusError::Git(format!(
                "El prefijo de checkpoint '{query}' es ambiguo ({} coincidencias) en la sesión {session_id}",
                prefix_matches.len()
            )));
        }
        [] => {}
    }

    let suffix_matches: Vec<&CheckpointInfo> = checkpoints
        .iter()
        .filter(|cp| {
            cp.id.as_str().ends_with(query)
                || cp
                    .id
                    .as_str()
                    .split_once('-')
                    .is_some_and(|(_, slug)| slug == query)
        })
        .collect();
    match suffix_matches.as_slice() {
        [only] => Ok((*only).clone()),
        [_, _, ..] => Err(CorvusError::Git(format!(
            "El sufijo de checkpoint '{query}' es ambiguo ({} coincidencias) en la sesión {session_id}",
            suffix_matches.len()
        ))),
        [] => Err(CorvusError::NotFound(format!(
            "Checkpoint '{query}' no encontrado para la sesión {session_id}"
        ))),
    }
}
