//! Persistencia SQLite en modo WAL para sesiones, eventos, checkpoints e historial de mensajes.

use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{DateTime, Utc};
use corvus_core::{
    AgentEvent, AgentEventEnvelope, CapabilityProfile, ChatHistorySummary, ChatMessage, ChatRole,
    CheckpointId, CheckpointInfo, CorvusError, DiffAnnotation, NetworkPolicy, Result, SessionId,
    SessionStatus, SessionSummary,
};
use rusqlite::{Connection, OptionalExtension, params};
use uuid::Uuid;

/// Almacén persistente sobre SQLite para el estado y la bitácora inmutable de eventos de `corvusd`.
///
/// Envuelve la conexión en `Arc<Mutex<Connection>>` para compartirse con seguridad entre
/// tareas Tokio (habitualmente mediante `tokio::task::spawn_blocking`), con `WAL` y
/// `foreign_keys` habilitados.
#[derive(Debug, Clone)]
pub struct EventStore {
    conn: Arc<Mutex<Connection>>,
}

impl EventStore {
    /// Abre o crea la base de datos SQLite en `db_path`, creando los directorios padres con permisos `0o700` y la BD con `0o600`.
    pub fn open(db_path: &Path) -> Result<Self> {
        if let Some(parent) = db_path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700))?;
            }
        }

        let conn = Connection::open(db_path).map_err(|e| {
            CorvusError::Storage(format!(
                "No se pudo abrir la base de datos SQLite '{}': {e}",
                db_path.display()
            ))
        })?;

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(db_path, std::fs::Permissions::from_mode(0o600))?;
        }

        Self::from_connection(conn)
    }

    /// Abre una base de datos SQLite efímera en memoria RAM (útil para pruebas).
    #[allow(dead_code)]
    pub fn open_in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory().map_err(|e| {
            CorvusError::Storage(format!("No se pudo abrir SQLite en memoria: {e}"))
        })?;

        Self::from_connection(conn)
    }

    fn from_connection(conn: Connection) -> Result<Self> {
        conn.busy_timeout(Duration::from_secs(5)).map_err(|e| {
            CorvusError::Storage(format!("Error configurando busy_timeout en SQLite: {e}"))
        })?;

        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA foreign_keys = ON;

             CREATE TABLE IF NOT EXISTS sessions (
                 session_id TEXT PRIMARY KEY,
                 repo_path TEXT NOT NULL,
                 worktree_path TEXT NOT NULL,
                 branch_name TEXT NOT NULL,
                 model TEXT NOT NULL,
                 profile TEXT NOT NULL,
                 network_policy_json TEXT NOT NULL,
                 status TEXT NOT NULL,
                 created_at TEXT NOT NULL
             );

             CREATE TABLE IF NOT EXISTS events (
                 seq INTEGER PRIMARY KEY AUTOINCREMENT,
                 id TEXT NOT NULL UNIQUE,
                 session_id TEXT NOT NULL,
                 timestamp TEXT NOT NULL,
                 event_json TEXT NOT NULL
             );
             CREATE INDEX IF NOT EXISTS idx_events_session_seq
                 ON events(session_id, seq);

             CREATE TABLE IF NOT EXISTS checkpoints (
                 id TEXT NOT NULL,
                 session_id TEXT NOT NULL,
                 seq INTEGER NOT NULL,
                 label TEXT NOT NULL,
                 tree_hash TEXT NOT NULL,
                 commit_hash TEXT NOT NULL,
                 ref_name TEXT NOT NULL,
                 created_at TEXT NOT NULL,
                 PRIMARY KEY (session_id, id)
             );
             CREATE INDEX IF NOT EXISTS idx_checkpoints_session_seq
                 ON checkpoints(session_id, seq);

             CREATE TABLE IF NOT EXISTS messages (
                 seq INTEGER PRIMARY KEY AUTOINCREMENT,
                 session_id TEXT NOT NULL,
                 message_json TEXT NOT NULL
             );
             CREATE INDEX IF NOT EXISTS idx_messages_session_seq
                 ON messages(session_id, seq);

             CREATE TABLE IF NOT EXISTS diff_annotations (
                 id TEXT PRIMARY KEY,
                 session_id TEXT NOT NULL,
                 file_path TEXT NOT NULL,
                 line INTEGER NOT NULL,
                 comment TEXT NOT NULL,
                 resolved INTEGER NOT NULL DEFAULT 0,
                 created_at TEXT NOT NULL
             );
             CREATE INDEX IF NOT EXISTS idx_diff_annotations_session_resolved
                 ON diff_annotations(session_id, resolved, created_at);",
        )
        .map_err(|e| CorvusError::Storage(format!("Error inicializando esquema SQLite: {e}")))?;

        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
        })
    }

    fn with_conn<F, T>(&self, f: F) -> Result<T>
    where
        F: FnOnce(&mut Connection) -> Result<T>,
    {
        let mut guard = self.conn.lock().map_err(|e| {
            CorvusError::Storage(format!("Lock de conexión SQLite envenenado: {e}"))
        })?;
        f(&mut guard)
    }

    /// Inserta o actualiza los metadatos de una sesión.
    pub fn upsert_session(&self, summary: &SessionSummary) -> Result<()> {
        let session_id = summary.session_id.to_string();
        let repo_path = path_to_string(&summary.repo_path)?;
        let worktree_path = path_to_string(&summary.worktree_path)?;
        let profile = summary.profile.to_string();
        let network_policy_json = serde_json::to_string(&summary.network_policy)
            .map_err(|e| CorvusError::Storage(format!("Error serializando network_policy: {e}")))?;
        let status = session_status_to_str(summary.status);
        let created_at = summary.created_at.to_rfc3339();

        self.with_conn(|conn| {
            conn.execute(
                "INSERT INTO sessions (
                     session_id, repo_path, worktree_path, branch_name, model,
                     profile, network_policy_json, status, created_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
                 ON CONFLICT(session_id) DO UPDATE SET
                     repo_path = excluded.repo_path,
                     worktree_path = excluded.worktree_path,
                     branch_name = excluded.branch_name,
                     model = excluded.model,
                     profile = excluded.profile,
                     network_policy_json = excluded.network_policy_json,
                     status = excluded.status,
                     created_at = excluded.created_at",
                params![
                    session_id,
                    repo_path,
                    worktree_path,
                    summary.branch_name,
                    summary.model,
                    profile,
                    network_policy_json,
                    status,
                    created_at,
                ],
            )
            .map_err(|e| {
                CorvusError::Storage(format!("Error guardando sesión {session_id}: {e}"))
            })?;
            Ok(())
        })
    }

    /// Actualiza únicamente el estado de una sesión existente.
    pub fn update_session_status(
        &self,
        session_id: SessionId,
        status: SessionStatus,
    ) -> Result<()> {
        let sid_str = session_id.to_string();
        let status_str = session_status_to_str(status);

        self.with_conn(|conn| {
            let changed = conn
                .execute(
                    "UPDATE sessions SET status = ?1 WHERE session_id = ?2",
                    params![status_str, sid_str],
                )
                .map_err(|e| {
                    CorvusError::Storage(format!(
                        "Error actualizando estado de sesión {session_id}: {e}"
                    ))
                })?;

            if changed == 0 {
                return Err(CorvusError::NotFound(format!(
                    "Sesión no encontrada: {session_id}"
                )));
            }
            Ok(())
        })
    }

    /// Valida de forma atómica que la sesión existe y puede pasar a estado [`SessionStatus::Busy`].
    pub fn try_mark_session_busy(&self, session_id: SessionId) -> Result<SessionSummary> {
        let sid_str = session_id.to_string();

        self.with_conn(|conn| {
            let tx = conn.transaction().map_err(|e| {
                CorvusError::Storage(format!("Error iniciando transacción SQLite: {e}"))
            })?;

            let mut summary = fetch_session_in_conn(&tx, &sid_str)?.ok_or_else(|| {
                CorvusError::NotFound(format!("Sesión no encontrada: {session_id}"))
            })?;

            match summary.status {
                SessionStatus::Closed => {
                    return Err(CorvusError::PolicyDenied(format!(
                        "La sesión '{session_id}' ya está cerrada"
                    )));
                }
                SessionStatus::Busy => {
                    return Err(CorvusError::PolicyDenied(format!(
                        "La sesión '{session_id}' está ocupada ejecutando otro prompt"
                    )));
                }
                SessionStatus::Active | SessionStatus::Error => {}
            }

            tx.execute(
                "UPDATE sessions SET status = ?1 WHERE session_id = ?2",
                params![session_status_to_str(SessionStatus::Busy), sid_str],
            )
            .map_err(|e| {
                CorvusError::Storage(format!(
                    "Error marcando sesión {session_id} como ocupada: {e}"
                ))
            })?;

            tx.commit().map_err(|e| {
                CorvusError::Storage(format!("Error confirmando estado busy en SQLite: {e}"))
            })?;

            summary.status = SessionStatus::Busy;
            Ok(summary)
        })
    }

    /// Lista todas las sesiones registradas ordenadas por fecha de creación ascendente.
    pub fn list_sessions(&self) -> Result<Vec<SessionSummary>> {
        self.with_conn(|conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT session_id, repo_path, worktree_path, branch_name, model,
                            profile, network_policy_json, status, created_at
                     FROM sessions
                     ORDER BY created_at ASC, rowid ASC",
                )
                .map_err(|e| {
                    CorvusError::Storage(format!("Error preparando list_sessions: {e}"))
                })?;

            let rows = stmt
                .query_map([], read_raw_session_row)
                .map_err(|e| CorvusError::Storage(format!("Error consultando sesiones: {e}")))?;

            let mut raw_rows = Vec::new();
            for row in rows {
                raw_rows.push(
                    row.map_err(|e| CorvusError::Storage(format!("Error leyendo sesión: {e}")))?,
                );
            }

            raw_rows.into_iter().map(parse_session_row).collect()
        })
    }

    /// Cuenta las sesiones cuyo estado no es [`SessionStatus::Closed`].
    pub fn count_active_sessions(&self) -> Result<usize> {
        self.with_conn(|conn| {
            let count: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM sessions WHERE status != 'closed'",
                    [],
                    |row| row.get(0),
                )
                .map_err(|e| {
                    CorvusError::Storage(format!("Error contando sesiones activas: {e}"))
                })?;
            usize::try_from(count).map_err(|e| {
                CorvusError::Storage(format!("Conteo de sesiones fuera de rango: {e}"))
            })
        })
    }

    /// Obtiene los metadatos de una sesión concreta si existe.
    pub fn get_session(&self, session_id: SessionId) -> Result<Option<SessionSummary>> {
        let sid_str = session_id.to_string();
        self.with_conn(|conn| fetch_session_in_conn(conn, &sid_str))
    }

    /// Añade un evento inmutable al Event Log de la sesión.
    pub fn append_event(&self, envelope: &AgentEventEnvelope) -> Result<()> {
        let id = envelope.id.to_string();
        let session_id = envelope.session_id.to_string();
        let timestamp = envelope.timestamp.to_rfc3339();
        let event_json = serde_json::to_string(&envelope.event)
            .map_err(|e| CorvusError::Storage(format!("Error serializando AgentEvent: {e}")))?;

        self.with_conn(|conn| {
            conn.execute(
                "INSERT INTO events (id, session_id, timestamp, event_json)
                 VALUES (?1, ?2, ?3, ?4)",
                params![id, session_id, timestamp, event_json],
            )
            .map_err(|e| CorvusError::Storage(format!("Error insertando evento {id}: {e}")))?;
            Ok(())
        })
    }

    /// Lista eventos de una sesión en orden cronológico ascendente (`seq ASC`).
    ///
    /// Si `limit` es `Some(n)`, devuelve los `n` eventos más recientes en orden cronológico.
    pub fn list_events(
        &self,
        session_id: SessionId,
        limit: Option<usize>,
    ) -> Result<Vec<AgentEventEnvelope>> {
        if matches!(limit, Some(0)) {
            return Ok(Vec::new());
        }

        let sid_str = session_id.to_string();
        self.with_conn(|conn| {
            let raw_rows: Vec<(String, String, String, String)> = match limit {
                Some(n) => {
                    let limit_i64 = i64::try_from(n).unwrap_or(i64::MAX);
                    let mut stmt = conn
                        .prepare(
                            "SELECT id, session_id, timestamp, event_json
                             FROM (
                                 SELECT seq, id, session_id, timestamp, event_json
                                 FROM events
                                 WHERE session_id = ?1
                                 ORDER BY seq DESC
                                 LIMIT ?2
                             )
                             ORDER BY seq ASC",
                        )
                        .map_err(|e| {
                            CorvusError::Storage(format!("Error preparando list_events: {e}"))
                        })?;
                    let mapped = stmt
                        .query_map(params![sid_str, limit_i64], |row| {
                            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
                        })
                        .map_err(|e| {
                            CorvusError::Storage(format!("Error consultando eventos: {e}"))
                        })?;
                    mapped
                        .collect::<std::result::Result<Vec<_>, _>>()
                        .map_err(|e| {
                            CorvusError::Storage(format!("Error leyendo fila de evento: {e}"))
                        })?
                }
                None => {
                    let mut stmt = conn
                        .prepare(
                            "SELECT id, session_id, timestamp, event_json
                             FROM events
                             WHERE session_id = ?1
                             ORDER BY seq ASC",
                        )
                        .map_err(|e| {
                            CorvusError::Storage(format!("Error preparando list_events: {e}"))
                        })?;
                    let mapped = stmt
                        .query_map(params![sid_str], |row| {
                            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
                        })
                        .map_err(|e| {
                            CorvusError::Storage(format!("Error consultando eventos: {e}"))
                        })?;
                    mapped
                        .collect::<std::result::Result<Vec<_>, _>>()
                        .map_err(|e| {
                            CorvusError::Storage(format!("Error leyendo fila de evento: {e}"))
                        })?
                }
            };

            raw_rows
                .into_iter()
                .map(|(id_str, sid, ts_str, event_json)| {
                    let id = Uuid::parse_str(&id_str).map_err(|e| {
                        CorvusError::Storage(format!("UUID de evento inválido '{id_str}': {e}"))
                    })?;
                    let parsed_sid = SessionId::from_str(&sid).map_err(|e| {
                        CorvusError::Storage(format!("SessionId inválido en evento '{sid}': {e}"))
                    })?;
                    let timestamp = parse_rfc3339(&ts_str)?;
                    let event: AgentEvent = serde_json::from_str(&event_json).map_err(|e| {
                        CorvusError::Storage(format!("JSON de AgentEvent inválido: {e}"))
                    })?;

                    Ok(AgentEventEnvelope {
                        id,
                        session_id: parsed_sid,
                        timestamp,
                        event,
                    })
                })
                .collect()
        })
    }

    /// Guarda o actualiza los metadatos de un checkpoint sombra en SQLite.
    pub fn save_checkpoint(&self, cp: &CheckpointInfo) -> Result<()> {
        let id = cp.id.as_str().to_string();
        let session_id = cp.session_id.to_string();
        let seq = i64::try_from(cp.seq).map_err(|e| {
            CorvusError::Storage(format!("Número de secuencia de checkpoint inválido: {e}"))
        })?;
        let created_at = cp.created_at.to_rfc3339();

        self.with_conn(|conn| {
            conn.execute(
                "INSERT INTO checkpoints (
                     id, session_id, seq, label, tree_hash, commit_hash, ref_name, created_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                 ON CONFLICT(session_id, id) DO UPDATE SET
                     seq = excluded.seq,
                     label = excluded.label,
                     tree_hash = excluded.tree_hash,
                     commit_hash = excluded.commit_hash,
                     ref_name = excluded.ref_name,
                     created_at = excluded.created_at",
                params![
                    id,
                    session_id,
                    seq,
                    cp.label,
                    cp.tree_hash,
                    cp.commit_hash,
                    cp.ref_name,
                    created_at,
                ],
            )
            .map_err(|e| {
                CorvusError::Storage(format!("Error guardando checkpoint '{}': {e}", cp.id))
            })?;
            Ok(())
        })
    }

    /// Lista los checkpoints guardados para una sesión ordenados por `seq` ascendente.
    pub fn list_checkpoints(&self, session_id: SessionId) -> Result<Vec<CheckpointInfo>> {
        let sid_str = session_id.to_string();
        self.with_conn(|conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT id, session_id, seq, label, tree_hash, commit_hash, ref_name, created_at
                     FROM checkpoints
                     WHERE session_id = ?1
                     ORDER BY seq ASC, id ASC",
                )
                .map_err(|e| {
                    CorvusError::Storage(format!("Error preparando list_checkpoints: {e}"))
                })?;

            let mapped = stmt
                .query_map(params![sid_str], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, i64>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, String>(4)?,
                        row.get::<_, String>(5)?,
                        row.get::<_, String>(6)?,
                        row.get::<_, String>(7)?,
                    ))
                })
                .map_err(|e| CorvusError::Storage(format!("Error consultando checkpoints: {e}")))?;

            let raw = mapped
                .collect::<std::result::Result<Vec<_>, _>>()
                .map_err(|e| {
                    CorvusError::Storage(format!("Error leyendo fila de checkpoint: {e}"))
                })?;

            raw.into_iter()
                .map(
                    |(
                        id_str,
                        sid,
                        seq_i64,
                        label,
                        tree_hash,
                        commit_hash,
                        ref_name,
                        created_at_str,
                    )| {
                        let parsed_sid = SessionId::from_str(&sid).map_err(|e| {
                            CorvusError::Storage(format!(
                                "SessionId inválido en checkpoint '{sid}': {e}"
                            ))
                        })?;
                        let seq = u64::try_from(seq_i64).map_err(|e| {
                            CorvusError::Storage(format!(
                                "Secuencia negativa de checkpoint '{seq_i64}': {e}"
                            ))
                        })?;
                        let created_at = parse_rfc3339(&created_at_str)?;

                        Ok(CheckpointInfo {
                            id: CheckpointId::new(id_str),
                            session_id: parsed_sid,
                            seq,
                            label,
                            tree_hash,
                            commit_hash,
                            ref_name,
                            created_at,
                        })
                    },
                )
                .collect()
        })
    }

    /// Registra un turno completo usuario/asistente para conservar contexto entre prompts.
    pub fn save_conversation_turn(
        &self,
        session_id: SessionId,
        user_prompt: &str,
        assistant_response: &str,
    ) -> Result<()> {
        let sid_str = session_id.to_string();
        let mut to_insert = Vec::with_capacity(2);

        if !user_prompt.trim().is_empty() {
            let user_msg = ChatMessage {
                role: ChatRole::User,
                content: user_prompt.to_string(),
                images: Vec::new(),
                tool_call_id: None,
                tool_name: None,
            };
            to_insert.push(serde_json::to_string(&user_msg).map_err(|e| {
                CorvusError::Storage(format!("Error serializando mensaje de usuario: {e}"))
            })?);
        }

        if !assistant_response.trim().is_empty() {
            let assistant_msg = ChatMessage {
                role: ChatRole::Assistant,
                content: assistant_response.to_string(),
                images: Vec::new(),
                tool_call_id: None,
                tool_name: None,
            };
            to_insert.push(serde_json::to_string(&assistant_msg).map_err(|e| {
                CorvusError::Storage(format!("Error serializando mensaje de asistente: {e}"))
            })?);
        }

        if to_insert.is_empty() {
            return Ok(());
        }

        self.with_conn(|conn| {
            let tx = conn.transaction().map_err(|e| {
                CorvusError::Storage(format!("Error iniciando transacción de mensajes: {e}"))
            })?;
            for msg_json in to_insert {
                tx.execute(
                    "INSERT INTO messages (session_id, message_json) VALUES (?1, ?2)",
                    params![sid_str, msg_json],
                )
                .map_err(|e| {
                    CorvusError::Storage(format!(
                        "Error guardando turno de conversación en sesión {session_id}: {e}"
                    ))
                })?;
            }
            tx.commit().map_err(|e| {
                CorvusError::Storage(format!("Error confirmando turno en SQLite: {e}"))
            })?;
            Ok(())
        })
    }

    /// Recupera el historial de mensajes guardado para la sesión en orden cronológico.
    pub fn list_messages(&self, session_id: SessionId) -> Result<Vec<ChatMessage>> {
        let sid_str = session_id.to_string();
        self.with_conn(|conn| {
            let mut stmt = conn
                .prepare("SELECT message_json FROM messages WHERE session_id = ?1 ORDER BY seq ASC")
                .map_err(|e| {
                    CorvusError::Storage(format!("Error preparando list_messages: {e}"))
                })?;

            let mapped = stmt
                .query_map(params![sid_str], |row| row.get::<_, String>(0))
                .map_err(|e| {
                    CorvusError::Storage(format!("Error consultando historial de mensajes: {e}"))
                })?;

            let raw_msgs = mapped
                .collect::<std::result::Result<Vec<_>, _>>()
                .map_err(|e| CorvusError::Storage(format!("Error leyendo mensaje: {e}")))?;

            raw_msgs
                .into_iter()
                .map(|json_str| {
                    serde_json::from_str::<ChatMessage>(&json_str).map_err(|e| {
                        CorvusError::Storage(format!("JSON de ChatMessage inválido: {e}"))
                    })
                })
                .collect()
        })
    }

    /// Inserta una anotación humana asociada al diff de una sesión.
    pub fn insert_diff_annotation(&self, ann: &DiffAnnotation) -> Result<()> {
        let sid_str = ann.session_id.to_string();
        let line = i64::from(ann.line);
        let resolved = i64::from(ann.resolved);
        let created_at = ann.created_at.to_rfc3339();

        self.with_conn(|conn| {
            conn.execute(
                "INSERT INTO diff_annotations (
                     id, session_id, file_path, line, comment, resolved, created_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    ann.id,
                    sid_str,
                    ann.file_path,
                    line,
                    ann.comment,
                    resolved,
                    created_at,
                ],
            )
            .map_err(|e| {
                CorvusError::Storage(format!(
                    "Error insertando anotación de diff '{}': {e}",
                    ann.id
                ))
            })?;
            Ok(())
        })
    }

    /// Lista las anotaciones de diff de una sesión (todas o solo las pendientes si `unresolved_only`).
    pub fn list_diff_annotations(
        &self,
        session_id: SessionId,
        unresolved_only: bool,
    ) -> Result<Vec<DiffAnnotation>> {
        let sid_str = session_id.to_string();
        self.with_conn(|conn| {
            let mut sql = String::from(
                "SELECT id, session_id, file_path, line, comment, resolved, created_at
                 FROM diff_annotations
                 WHERE session_id = ?1",
            );
            if unresolved_only {
                sql.push_str(" AND resolved = 0");
            }
            sql.push_str(" ORDER BY created_at ASC, id ASC");

            let mut stmt = conn.prepare(&sql).map_err(|e| {
                CorvusError::Storage(format!("Error preparando list_diff_annotations: {e}"))
            })?;

            let mapped = stmt
                .query_map(params![sid_str], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, i64>(3)?,
                        row.get::<_, String>(4)?,
                        row.get::<_, i64>(5)?,
                        row.get::<_, String>(6)?,
                    ))
                })
                .map_err(|e| {
                    CorvusError::Storage(format!("Error consultando diff_annotations: {e}"))
                })?;

            let raw = mapped
                .collect::<std::result::Result<Vec<_>, _>>()
                .map_err(|e| {
                    CorvusError::Storage(format!("Error leyendo fila de diff_annotations: {e}"))
                })?;

            raw.into_iter()
                .map(
                    |(id, sid, file_path, line_i64, comment, resolved_i64, created_at_str)| {
                        let parsed_sid = SessionId::from_str(&sid).map_err(|e| {
                            CorvusError::Storage(format!(
                                "SessionId inválido en diff_annotations '{sid}': {e}"
                            ))
                        })?;
                        let line = u32::try_from(line_i64).map_err(|e| {
                            CorvusError::Storage(format!(
                                "Número de línea inválido en diff_annotations '{line_i64}': {e}"
                            ))
                        })?;
                        let created_at = parse_rfc3339(&created_at_str)?;

                        Ok(DiffAnnotation {
                            id,
                            session_id: parsed_sid,
                            file_path,
                            line,
                            comment,
                            resolved: resolved_i64 != 0,
                            created_at,
                        })
                    },
                )
                .collect()
        })
    }

    /// Marca como resueltas las anotaciones indicadas en `ids` pertenecientes a `session_id`.
    pub fn mark_diff_annotations_resolved(
        &self,
        session_id: SessionId,
        ids: &[String],
    ) -> Result<usize> {
        if ids.is_empty() {
            return Ok(0);
        }

        let sid_str = session_id.to_string();
        self.with_conn(|conn| {
            let tx = conn.transaction().map_err(|e| {
                CorvusError::Storage(format!(
                    "Error iniciando transacción de diff_annotations: {e}"
                ))
            })?;

            let mut resolved_count = 0usize;
            for id in ids {
                let changed = tx
                    .execute(
                        "UPDATE diff_annotations
                         SET resolved = 1
                         WHERE session_id = ?1 AND id = ?2 AND resolved = 0",
                        params![sid_str, id],
                    )
                    .map_err(|e| {
                        CorvusError::Storage(format!(
                            "Error marcando anotación '{id}' como resuelta: {e}"
                        ))
                    })?;
                resolved_count += changed;
            }

            tx.commit().map_err(|e| {
                CorvusError::Storage(format!(
                    "Error confirmando actualización de diff_annotations: {e}"
                ))
            })?;
            Ok(resolved_count)
        })
    }

    /// Lista el historial completo de chats/sesiones (más recientes primero) con resumen y conteos.
    pub fn list_chat_history(&self) -> Result<Vec<ChatHistorySummary>> {
        self.with_conn(|conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT session_id, repo_path, worktree_path, branch_name, model,
                            profile, network_policy_json, status, created_at
                     FROM sessions
                     ORDER BY created_at DESC, rowid DESC",
                )
                .map_err(|e| {
                    CorvusError::Storage(format!("Error preparando list_chat_history: {e}"))
                })?;

            let rows = stmt
                .query_map([], read_raw_session_row)
                .map_err(|e| CorvusError::Storage(format!("Error consultando historial: {e}")))?;

            let mut raw_rows = Vec::new();
            for row in rows {
                raw_rows.push(
                    row.map_err(|e| CorvusError::Storage(format!("Error leyendo sesión: {e}")))?,
                );
            }

            let sessions: Vec<SessionSummary> = raw_rows
                .into_iter()
                .map(parse_session_row)
                .collect::<Result<Vec<_>>>()?;

            let mut msg_stmt = conn
                .prepare("SELECT message_json FROM messages WHERE session_id = ?1 ORDER BY seq ASC")
                .map_err(|e| {
                    CorvusError::Storage(format!("Error preparando mensajes de historial: {e}"))
                })?;
            let mut cp_stmt = conn
                .prepare("SELECT COUNT(*) FROM checkpoints WHERE session_id = ?1")
                .map_err(|e| {
                    CorvusError::Storage(format!("Error preparando conteo de checkpoints: {e}"))
                })?;

            let mut history = Vec::with_capacity(sessions.len());
            for s in sessions {
                let sid_str = s.session_id.to_string();
                let raw_msgs = msg_stmt
                    .query_map(params![sid_str], |row| row.get::<_, String>(0))
                    .map_err(|e| {
                        CorvusError::Storage(format!(
                            "Error consultando mensajes en historial: {e}"
                        ))
                    })?
                    .collect::<std::result::Result<Vec<_>, _>>()
                    .map_err(|e| {
                        CorvusError::Storage(format!("Error leyendo mensaje en historial: {e}"))
                    })?;

                let mut parsed_msgs = Vec::with_capacity(raw_msgs.len());
                for json_str in raw_msgs {
                    if let Ok(m) = serde_json::from_str::<ChatMessage>(&json_str) {
                        parsed_msgs.push(m);
                    }
                }

                let first_user = parsed_msgs
                    .iter()
                    .find(|m| m.role == ChatRole::User && !m.content.trim().is_empty())
                    .map(|m| truncate_history_preview(&m.content, 72));
                let repo_leaf = s
                    .repo_path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .map(str::to_owned)
                    .unwrap_or_else(|| s.repo_path.display().to_string());
                let short_id: String = sid_str.chars().take(8).collect();
                let title = first_user.unwrap_or_else(|| format!("{repo_leaf} · {short_id}"));

                let last_message_preview = parsed_msgs
                    .iter()
                    .rev()
                    .find(|m| !m.content.trim().is_empty())
                    .map(|m| truncate_history_preview(&m.content, 110))
                    .unwrap_or_default();

                let cp_i64: i64 = cp_stmt
                    .query_row(params![sid_str], |row| row.get(0))
                    .unwrap_or(0);
                let checkpoint_count = usize::try_from(cp_i64).unwrap_or(0);

                history.push(ChatHistorySummary {
                    session_id: s.session_id,
                    repo_path: s.repo_path,
                    branch_name: s.branch_name,
                    model: s.model,
                    status: s.status,
                    created_at: s.created_at,
                    title,
                    last_message_preview,
                    message_count: parsed_msgs.len(),
                    checkpoint_count,
                });
            }

            Ok(history)
        })
    }
}

fn truncate_history_preview(raw: &str, max_chars: usize) -> String {
    let collapsed = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    for (count, (idx, _)) in collapsed.char_indices().enumerate() {
        if count == max_chars {
            return format!("{}…", collapsed[..idx].trim_end());
        }
    }
    collapsed
}

struct RawSessionRow {
    session_id: String,
    repo_path: String,
    worktree_path: String,
    branch_name: String,
    model: String,
    profile: String,
    network_policy_json: String,
    status: String,
    created_at: String,
}

fn read_raw_session_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<RawSessionRow> {
    Ok(RawSessionRow {
        session_id: row.get(0)?,
        repo_path: row.get(1)?,
        worktree_path: row.get(2)?,
        branch_name: row.get(3)?,
        model: row.get(4)?,
        profile: row.get(5)?,
        network_policy_json: row.get(6)?,
        status: row.get(7)?,
        created_at: row.get(8)?,
    })
}

fn parse_session_row(raw: RawSessionRow) -> Result<SessionSummary> {
    let session_id = SessionId::from_str(&raw.session_id).map_err(|e| {
        CorvusError::Storage(format!("SessionId inválido '{}': {e}", raw.session_id))
    })?;
    let profile = CapabilityProfile::from_str(&raw.profile).map_err(|e| {
        CorvusError::Storage(format!("CapabilityProfile inválido '{}': {e}", raw.profile))
    })?;
    let network_policy: NetworkPolicy =
        serde_json::from_str(&raw.network_policy_json).map_err(|e| {
            CorvusError::Storage(format!(
                "network_policy_json inválido '{}': {e}",
                raw.network_policy_json
            ))
        })?;
    let status = str_to_session_status(&raw.status)?;
    let created_at = parse_rfc3339(&raw.created_at)?;

    Ok(SessionSummary {
        session_id,
        repo_path: PathBuf::from(raw.repo_path),
        worktree_path: PathBuf::from(raw.worktree_path),
        branch_name: raw.branch_name,
        model: raw.model,
        profile,
        network_policy,
        status,
        created_at,
    })
}

fn fetch_session_in_conn(conn: &Connection, sid_str: &str) -> Result<Option<SessionSummary>> {
    let raw = conn
        .query_row(
            "SELECT session_id, repo_path, worktree_path, branch_name, model,
                    profile, network_policy_json, status, created_at
             FROM sessions
             WHERE session_id = ?1",
            params![sid_str],
            read_raw_session_row,
        )
        .optional()
        .map_err(|e| CorvusError::Storage(format!("Error obteniendo sesión '{sid_str}': {e}")))?;

    raw.map(parse_session_row).transpose()
}

fn path_to_string(path: &Path) -> Result<String> {
    path.to_str()
        .map(ToString::to_string)
        .ok_or_else(|| CorvusError::Storage(format!("Ruta no UTF-8 no soportada: {:?}", path)))
}

fn parse_rfc3339(raw: &str) -> Result<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(raw)
        .map(|dt| dt.with_timezone(&Utc))
        .map_err(|e| CorvusError::Storage(format!("Fecha RFC3339 inválida '{raw}': {e}")))
}

const fn session_status_to_str(status: SessionStatus) -> &'static str {
    match status {
        SessionStatus::Active => "active",
        SessionStatus::Busy => "busy",
        SessionStatus::Closed => "closed",
        SessionStatus::Error => "error",
    }
}

fn str_to_session_status(raw: &str) -> Result<SessionStatus> {
    match raw {
        "active" => Ok(SessionStatus::Active),
        "busy" => Ok(SessionStatus::Busy),
        "closed" => Ok(SessionStatus::Closed),
        "error" => Ok(SessionStatus::Error),
        other => Err(CorvusError::Storage(format!(
            "Estado de sesión desconocido en SQLite: '{other}'"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration as ChronoDuration;
    use tempfile::TempDir;

    fn sample_session(session_id: SessionId, offset_secs: i64) -> SessionSummary {
        SessionSummary {
            session_id,
            repo_path: PathBuf::from("/tmp/repo"),
            worktree_path: PathBuf::from(format!("/tmp/repo/.corvus-worktrees/{session_id}")),
            branch_name: format!("corvus/{session_id}"),
            model: "gemma4:e4b-it-qat".to_string(),
            profile: CapabilityProfile::LocalCompact,
            network_policy: NetworkPolicy::Allowlist(vec!["crates.io".to_string()]),
            status: SessionStatus::Active,
            created_at: Utc::now() + ChronoDuration::seconds(offset_secs),
        }
    }

    #[test]
    fn open_creates_parent_dirs_and_enables_wal() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("nested/data/corvusd.db");

        let store = EventStore::open(&db_path).expect("debe crear directorios y abrir SQLite");
        assert!(db_path.exists());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let file_mode = std::fs::metadata(&db_path).unwrap().permissions().mode() & 0o777;
            let dir_mode = std::fs::metadata(db_path.parent().unwrap())
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(file_mode, 0o600);
            assert_eq!(dir_mode, 0o700);
        }

        let mode: String = store
            .with_conn(|conn| {
                conn.query_row("PRAGMA journal_mode;", [], |r| r.get(0))
                    .map_err(|e| CorvusError::Storage(e.to_string()))
            })
            .unwrap();
        assert_eq!(mode.to_ascii_lowercase(), "wal");
    }

    #[test]
    fn sessions_crud_status_transitions_and_active_count() {
        let store = EventStore::open_in_memory().unwrap();
        let s1 = SessionId::new();
        let s2 = SessionId::new();

        store.upsert_session(&sample_session(s1, 0)).unwrap();
        store.upsert_session(&sample_session(s2, 1)).unwrap();

        assert_eq!(store.count_active_sessions().unwrap(), 2);
        let listed = store.list_sessions().unwrap();
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[0].session_id, s1);
        assert_eq!(listed[1].session_id, s2);

        let busy = store.try_mark_session_busy(s1).unwrap();
        assert_eq!(busy.status, SessionStatus::Busy);
        assert!(matches!(
            store.try_mark_session_busy(s1),
            Err(CorvusError::PolicyDenied(_))
        ));

        store
            .update_session_status(s1, SessionStatus::Closed)
            .unwrap();
        assert_eq!(store.count_active_sessions().unwrap(), 1);
        assert!(matches!(
            store.try_mark_session_busy(s1),
            Err(CorvusError::PolicyDenied(_))
        ));
        assert!(matches!(
            store.update_session_status(SessionId::new(), SessionStatus::Active),
            Err(CorvusError::NotFound(_))
        ));
    }

    #[test]
    fn events_checkpoints_and_conversation_turns_roundtrip() {
        let store = EventStore::open_in_memory().unwrap();
        let sid = SessionId::new();

        for idx in 0..4 {
            let env = AgentEventEnvelope::new(
                sid,
                AgentEvent::PromptSubmitted {
                    prompt: format!("prompt-{idx}"),
                },
            );
            store.append_event(&env).unwrap();
        }

        let all = store.list_events(sid, None).unwrap();
        assert_eq!(all.len(), 4);
        assert_eq!(store.list_events(sid, Some(0)).unwrap().len(), 0);
        let last_two = store.list_events(sid, Some(2)).unwrap();
        assert_eq!(last_two.len(), 2);
        assert!(matches!(
            &last_two[0].event,
            AgentEvent::PromptSubmitted { prompt } if prompt == "prompt-2"
        ));
        assert!(matches!(
            &last_two[1].event,
            AgentEvent::PromptSubmitted { prompt } if prompt == "prompt-3"
        ));

        let cp = CheckpointInfo {
            id: CheckpointId::new("0001-init"),
            session_id: sid,
            seq: 1,
            label: "init".to_string(),
            tree_hash: "abc123".to_string(),
            commit_hash: "def456".to_string(),
            ref_name: format!("refs/corvus-checkpoints/{sid}/0001-init"),
            created_at: Utc::now(),
        };
        store.save_checkpoint(&cp).unwrap();
        let cps = store.list_checkpoints(sid).unwrap();
        assert_eq!(cps, vec![cp]);

        store
            .save_conversation_turn(sid, "Hola", "Buenos días")
            .unwrap();
        store
            .save_conversation_turn(sid, "Crea foo.rs", "Hecho")
            .unwrap();

        let msgs = store.list_messages(sid).unwrap();
        assert_eq!(msgs.len(), 4);
        assert_eq!(msgs[0].role, ChatRole::User);
        assert_eq!(msgs[0].content, "Hola");
        assert_eq!(msgs[1].role, ChatRole::Assistant);
        assert_eq!(msgs[1].content, "Buenos días");
        assert_eq!(msgs[2].content, "Crea foo.rs");
        assert_eq!(msgs[3].content, "Hecho");
    }

    #[test]
    fn diff_annotations_insert_list_and_resolve_roundtrip() {
        let store = EventStore::open_in_memory().unwrap();
        let sid_a = SessionId::new();
        let sid_b = SessionId::new();
        let now = Utc::now();

        let ann1 = DiffAnnotation {
            id: "ann-1".to_string(),
            session_id: sid_a,
            file_path: "src/lib.rs".to_string(),
            line: 12,
            comment: "Validar entrada".to_string(),
            resolved: false,
            created_at: now,
        };
        let ann2 = DiffAnnotation {
            id: "ann-2".to_string(),
            session_id: sid_a,
            file_path: "src/main.rs".to_string(),
            line: 4,
            comment: "Añadir docstring".to_string(),
            resolved: false,
            created_at: now + ChronoDuration::seconds(1),
        };
        let ann_other = DiffAnnotation {
            id: "ann-other".to_string(),
            session_id: sid_b,
            file_path: "README.md".to_string(),
            line: 1,
            comment: "Otra sesión".to_string(),
            resolved: false,
            created_at: now,
        };

        store.insert_diff_annotation(&ann1).unwrap();
        store.insert_diff_annotation(&ann2).unwrap();
        store.insert_diff_annotation(&ann_other).unwrap();

        let pending = store.list_diff_annotations(sid_a, true).unwrap();
        assert_eq!(pending, vec![ann1.clone(), ann2.clone()]);

        let updated = store
            .mark_diff_annotations_resolved(sid_a, &["ann-1".to_string(), "ann-other".to_string()])
            .unwrap();
        assert_eq!(updated, 1);

        let still_pending = store.list_diff_annotations(sid_a, true).unwrap();
        assert_eq!(still_pending, vec![ann2]);

        let all_a = store.list_diff_annotations(sid_a, false).unwrap();
        assert_eq!(all_a.len(), 2);
        assert!(all_a[0].resolved);
        assert!(!all_a[1].resolved);
        assert_eq!(store.list_diff_annotations(sid_b, true).unwrap().len(), 1);
    }
}
