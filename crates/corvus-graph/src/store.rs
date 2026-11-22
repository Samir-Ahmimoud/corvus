//! Almacén SQLite en modo WAL + índice FTS5 para nodos, aristas, Inbox y estado de bóveda Obsidian.

use std::collections::HashSet;
use std::path::Path;
use std::str::FromStr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{DateTime, Utc};
use corvus_core::{
    CorvusError, EdgeRelation, GraphStats, GraphView, InboxProposal, InboxProposalKind,
    InboxProposalStatus, MemoryLayer, MemoryNodeSummary, MemoryScope, MemoryStatus, ProjectId,
    Result, SessionId,
};
use rusqlite::{Connection, OptionalExtension, Row, params};

/// Nodo completo persistido en el Context Graph Temporal.
#[derive(Debug, Clone, PartialEq)]
pub struct GraphNode {
    pub id: String,
    pub scope: MemoryScope,
    pub view: GraphView,
    pub layer: MemoryLayer,
    pub status: MemoryStatus,
    pub title: String,
    pub short_summary: String,
    pub body: String,
    pub tags: Vec<String>,
    pub confidence: f32,
    pub valid_from: DateTime<Utc>,
    pub valid_to: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub source_session_id: Option<SessionId>,
    pub human_edited: bool,
}

impl GraphNode {
    /// Convierte el nodo en un resumen compacto para recuperación y compilación de contexto.
    #[must_use]
    pub fn to_summary(&self, score: f32) -> MemoryNodeSummary {
        MemoryNodeSummary {
            id: self.id.clone(),
            scope: self.scope,
            view: self.view,
            title: self.title.clone(),
            short_summary: self.short_summary.clone(),
            body: Some(self.body.clone()),
            score,
            valid_from: self.valid_from,
            valid_to: self.valid_to,
        }
    }
}

/// Arista dirigida temporal y multi-vista entre dos nodos del grafo.
#[derive(Debug, Clone, PartialEq)]
pub struct GraphEdge {
    pub id: String,
    pub from_node: String,
    pub to_node: String,
    pub relation: EdgeRelation,
    pub view: GraphView,
    pub weight: f32,
    pub valid_from: DateTime<Utc>,
    pub valid_to: Option<DateTime<Utc>>,
    pub reason: String,
    pub created_at: DateTime<Utc>,
}

/// Estado persistido de sincronización de un archivo Markdown en la bóveda Obsidian.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VaultFileState {
    pub file_path: String,
    pub node_id: String,
    pub sha256: String,
    pub updated_at: DateTime<Utc>,
}

/// Almacén SQLite thread-safe del Context Graph Temporal.
#[derive(Debug, Clone)]
pub struct GraphStore {
    conn: Arc<Mutex<Connection>>,
}

impl GraphStore {
    /// Abre o inicializa una base de datos SQLite en disco con WAL, `foreign_keys` y permisos privados (`0o700`/`0o600`).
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
                "No se pudo abrir la base de datos del grafo '{}': {e}",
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

    /// Abre una base de datos SQLite efímera en RAM (útil para tests unitarios e integración).
    pub fn open_in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory().map_err(|e| {
            CorvusError::Storage(format!(
                "No se pudo abrir la base de datos del grafo en memoria: {e}"
            ))
        })?;

        Self::from_connection(conn)
    }

    fn from_connection(conn: Connection) -> Result<Self> {
        conn.busy_timeout(Duration::from_secs(5)).map_err(|e| {
            CorvusError::Storage(format!(
                "Error configurando busy_timeout en GraphStore: {e}"
            ))
        })?;

        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA foreign_keys = ON;

             CREATE TABLE IF NOT EXISTS nodes (
                 id TEXT PRIMARY KEY,
                 scope_kind TEXT NOT NULL,
                 project_id TEXT,
                 view TEXT NOT NULL,
                 layer TEXT NOT NULL,
                 status TEXT NOT NULL,
                 title TEXT NOT NULL,
                 short_summary TEXT NOT NULL,
                 body TEXT NOT NULL,
                 tags_json TEXT NOT NULL,
                 confidence REAL NOT NULL,
                 valid_from TEXT NOT NULL,
                 valid_to TEXT,
                 created_at TEXT NOT NULL,
                 updated_at TEXT NOT NULL,
                 source_session_id TEXT,
                 human_edited INTEGER NOT NULL DEFAULT 0
             );
             CREATE INDEX IF NOT EXISTS idx_nodes_scope_status
                 ON nodes(scope_kind, project_id, status);

             CREATE VIRTUAL TABLE IF NOT EXISTS nodes_fts
                 USING fts5(node_id UNINDEXED, title, short_summary, body, tags);

             CREATE TABLE IF NOT EXISTS edges (
                 id TEXT PRIMARY KEY,
                 from_node TEXT NOT NULL REFERENCES nodes(id) ON DELETE CASCADE,
                 to_node TEXT NOT NULL REFERENCES nodes(id) ON DELETE CASCADE,
                 relation TEXT NOT NULL,
                 view TEXT NOT NULL,
                 weight REAL NOT NULL,
                 valid_from TEXT NOT NULL,
                 valid_to TEXT,
                 reason TEXT NOT NULL,
                 created_at TEXT NOT NULL
             );
             CREATE INDEX IF NOT EXISTS idx_edges_from ON edges(from_node);
             CREATE INDEX IF NOT EXISTS idx_edges_to ON edges(to_node);

             CREATE TABLE IF NOT EXISTS inbox_proposals (
                 id TEXT PRIMARY KEY,
                 kind TEXT NOT NULL,
                 project_id TEXT,
                 source_node_id TEXT,
                 title TEXT NOT NULL,
                 sanitized_summary TEXT NOT NULL,
                 sanitized_body TEXT NOT NULL,
                 rationale TEXT NOT NULL,
                 recommended_action TEXT NOT NULL,
                 confidence REAL NOT NULL,
                 status TEXT NOT NULL,
                 created_at TEXT NOT NULL,
                 decided_at TEXT
             );
             CREATE INDEX IF NOT EXISTS idx_inbox_status_created
                 ON inbox_proposals(status, created_at);

             CREATE TABLE IF NOT EXISTS vault_file_state (
                 file_path TEXT PRIMARY KEY,
                 node_id TEXT NOT NULL,
                 sha256 TEXT NOT NULL,
                 updated_at TEXT NOT NULL
             );
             CREATE INDEX IF NOT EXISTS idx_vault_node_id ON vault_file_state(node_id);",
        )
        .map_err(|e| {
            CorvusError::Storage(format!("Error inicializando esquema de GraphStore: {e}"))
        })?;

        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
        })
    }

    fn with_conn<F, T>(&self, f: F) -> Result<T>
    where
        F: FnOnce(&mut Connection) -> Result<T>,
    {
        let mut guard = self.conn.lock().map_err(|e| {
            CorvusError::Storage(format!("Lock de conexión GraphStore envenenado: {e}"))
        })?;
        f(&mut guard)
    }

    /// Inserta un nuevo nodo y actualiza el índice FTS5 dentro de la misma transacción.
    pub fn insert_node(&self, node: &GraphNode) -> Result<()> {
        let (scope_kind, project_id) = scope_to_columns(node.scope);
        let view = node.view.to_string();
        let layer = node.layer.to_string();
        let status = node.status.to_string();
        let tags_json = serde_json::to_string(&node.tags)
            .map_err(|e| CorvusError::Storage(format!("Error serializando tags: {e}")))?;
        let tags_fts = node.tags.join(" ");
        let valid_from = node.valid_from.to_rfc3339();
        let valid_to = node.valid_to.map(|dt| dt.to_rfc3339());
        let created_at = node.created_at.to_rfc3339();
        let updated_at = node.updated_at.to_rfc3339();
        let source_session_id = node.source_session_id.map(|s| s.to_string());
        let human_edited = i64::from(node.human_edited);

        self.with_conn(|conn| {
            let tx = conn.transaction().map_err(storage_err)?;
            tx.execute(
                "INSERT INTO nodes (
                     id, scope_kind, project_id, view, layer, status,
                     title, short_summary, body, tags_json, confidence,
                     valid_from, valid_to, created_at, updated_at,
                     source_session_id, human_edited
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17)",
                params![
                    node.id,
                    scope_kind,
                    project_id,
                    view,
                    layer,
                    status,
                    node.title,
                    node.short_summary,
                    node.body,
                    tags_json,
                    f64::from(node.confidence),
                    valid_from,
                    valid_to,
                    created_at,
                    updated_at,
                    source_session_id,
                    human_edited,
                ],
            )
            .map_err(storage_err)?;

            tx.execute(
                "INSERT INTO nodes_fts (node_id, title, short_summary, body, tags)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    node.id,
                    node.title,
                    node.short_summary,
                    node.body,
                    tags_fts,
                ],
            )
            .map_err(storage_err)?;

            tx.commit().map_err(storage_err)?;
            Ok(())
        })
    }

    /// Actualiza un nodo existente y reindexa su entrada en FTS5.
    pub fn update_node(&self, node: &GraphNode) -> Result<()> {
        let (scope_kind, project_id) = scope_to_columns(node.scope);
        let view = node.view.to_string();
        let layer = node.layer.to_string();
        let status = node.status.to_string();
        let tags_json = serde_json::to_string(&node.tags)
            .map_err(|e| CorvusError::Storage(format!("Error serializando tags: {e}")))?;
        let tags_fts = node.tags.join(" ");
        let valid_from = node.valid_from.to_rfc3339();
        let valid_to = node.valid_to.map(|dt| dt.to_rfc3339());
        let created_at = node.created_at.to_rfc3339();
        let updated_at = node.updated_at.to_rfc3339();
        let source_session_id = node.source_session_id.map(|s| s.to_string());
        let human_edited = i64::from(node.human_edited);

        self.with_conn(|conn| {
            let tx = conn.transaction().map_err(storage_err)?;
            let affected = tx
                .execute(
                    "UPDATE nodes SET
                         scope_kind = ?2, project_id = ?3, view = ?4, layer = ?5, status = ?6,
                         title = ?7, short_summary = ?8, body = ?9, tags_json = ?10, confidence = ?11,
                         valid_from = ?12, valid_to = ?13, created_at = ?14, updated_at = ?15,
                         source_session_id = ?16, human_edited = ?17
                     WHERE id = ?1",
                    params![
                        node.id,
                        scope_kind,
                        project_id,
                        view,
                        layer,
                        status,
                        node.title,
                        node.short_summary,
                        node.body,
                        tags_json,
                        f64::from(node.confidence),
                        valid_from,
                        valid_to,
                        created_at,
                        updated_at,
                        source_session_id,
                        human_edited,
                    ],
                )
                .map_err(storage_err)?;

            if affected == 0 {
                return Err(CorvusError::NotFound(format!(
                    "Nodo '{}' no encontrado para actualizar",
                    node.id
                )));
            }

            tx.execute("DELETE FROM nodes_fts WHERE node_id = ?1", params![node.id])
                .map_err(storage_err)?;
            tx.execute(
                "INSERT INTO nodes_fts (node_id, title, short_summary, body, tags)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    node.id,
                    node.title,
                    node.short_summary,
                    node.body,
                    tags_fts,
                ],
            )
            .map_err(storage_err)?;

            tx.commit().map_err(storage_err)?;
            Ok(())
        })
    }

    /// Recupera un nodo por su identificador exacto.
    pub fn get_node(&self, id: &str) -> Result<Option<GraphNode>> {
        self.with_conn(|conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT id, scope_kind, project_id, view, layer, status,
                            title, short_summary, body, tags_json, confidence,
                            valid_from, valid_to, created_at, updated_at,
                            source_session_id, human_edited
                     FROM nodes
                     WHERE id = ?1",
                )
                .map_err(storage_err)?;

            stmt.query_row(params![id], |row| Ok(row_to_node(row)))
                .optional()
                .map_err(storage_err)?
                .transpose()
        })
    }

    /// Lista nodos filtrando opcionalmente por `MemoryScope` y vigencia activa.
    pub fn list_nodes(
        &self,
        scope_filter: Option<MemoryScope>,
        only_active: bool,
    ) -> Result<Vec<GraphNode>> {
        self.with_conn(|conn| {
            let mut sql = String::from(
                "SELECT id, scope_kind, project_id, view, layer, status,
                        title, short_summary, body, tags_json, confidence,
                        valid_from, valid_to, created_at, updated_at,
                        source_session_id, human_edited
                 FROM nodes WHERE 1 = 1",
            );

            let mut pid_owned: Option<String> = None;
            match scope_filter {
                Some(MemoryScope::Global) => {
                    sql.push_str(" AND scope_kind = 'global'");
                }
                Some(MemoryScope::Project(pid)) => {
                    pid_owned = Some(pid.to_string());
                    sql.push_str(" AND scope_kind = 'project' AND project_id = ?1");
                }
                None => {}
            }
            if only_active {
                sql.push_str(" AND status = 'active' AND valid_to IS NULL");
            }
            sql.push_str(" ORDER BY created_at ASC, id ASC");

            let mut stmt = conn.prepare(&sql).map_err(storage_err)?;
            let mut rows = match pid_owned {
                Some(pid) => stmt.query(params![pid]).map_err(storage_err)?,
                None => stmt.query([]).map_err(storage_err)?,
            };

            let mut nodes = Vec::new();
            while let Some(row) = rows.next().map_err(storage_err)? {
                nodes.push(row_to_node(row)?);
            }
            Ok(nodes)
        })
    }

    /// Lista nodos visibles para `project_id` (y opcionalmente `Global`), aislando otros proyectos.
    pub fn list_nodes_visible_to(
        &self,
        project_id: ProjectId,
        include_global: bool,
        only_active: bool,
    ) -> Result<Vec<GraphNode>> {
        let pid_str = project_id.to_string();
        let include_global_flag = i64::from(include_global);

        self.with_conn(|conn| {
            let mut sql = String::from(
                "SELECT id, scope_kind, project_id, view, layer, status,
                        title, short_summary, body, tags_json, confidence,
                        valid_from, valid_to, created_at, updated_at,
                        source_session_id, human_edited
                 FROM nodes
                 WHERE ((scope_kind = 'project' AND project_id = ?1)
                        OR (?2 = 1 AND scope_kind = 'global'))",
            );
            if only_active {
                sql.push_str(" AND status = 'active' AND valid_to IS NULL");
            }
            sql.push_str(" ORDER BY created_at ASC, id ASC");

            let mut stmt = conn.prepare(&sql).map_err(storage_err)?;
            let mut rows = stmt
                .query(params![pid_str, include_global_flag])
                .map_err(storage_err)?;

            let mut nodes = Vec::new();
            while let Some(row) = rows.next().map_err(storage_err)? {
                nodes.push(row_to_node(row)?);
            }
            Ok(nodes)
        })
    }

    /// Cierra la ventana temporal `valid_to` de un nodo y actualiza su estado (p. ej. `Superseded`).
    pub fn invalidate_node(
        &self,
        id: &str,
        valid_to: DateTime<Utc>,
        new_status: MemoryStatus,
    ) -> Result<()> {
        let valid_to_str = valid_to.to_rfc3339();
        let status_str = new_status.to_string();

        self.with_conn(|conn| {
            let affected = conn
                .execute(
                    "UPDATE nodes
                     SET valid_to = ?1, status = ?2, updated_at = ?1
                     WHERE id = ?3",
                    params![valid_to_str, status_str, id],
                )
                .map_err(storage_err)?;
            if affected == 0 {
                return Err(CorvusError::NotFound(format!(
                    "Nodo '{}' no encontrado para invalidar",
                    id
                )));
            }
            Ok(())
        })
    }

    /// Inserta una arista dirigida entre dos nodos existentes.
    pub fn insert_edge(&self, edge: &GraphEdge) -> Result<()> {
        let relation = edge.relation.to_string();
        let view = edge.view.to_string();
        let valid_from = edge.valid_from.to_rfc3339();
        let valid_to = edge.valid_to.map(|dt| dt.to_rfc3339());
        let created_at = edge.created_at.to_rfc3339();

        self.with_conn(|conn| {
            conn.execute(
                "INSERT INTO edges (
                     id, from_node, to_node, relation, view, weight,
                     valid_from, valid_to, reason, created_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                params![
                    edge.id,
                    edge.from_node,
                    edge.to_node,
                    relation,
                    view,
                    f64::from(edge.weight),
                    valid_from,
                    valid_to,
                    edge.reason,
                    created_at,
                ],
            )
            .map_err(storage_err)?;
            Ok(())
        })
    }

    /// Invalida todas las aristas vigentes salientes de `node_id`.
    pub fn invalidate_edges_from(&self, node_id: &str, valid_to: DateTime<Utc>) -> Result<usize> {
        let valid_to_str = valid_to.to_rfc3339();
        self.with_conn(|conn| {
            let affected = conn
                .execute(
                    "UPDATE edges SET valid_to = ?1 WHERE from_node = ?2 AND valid_to IS NULL",
                    params![valid_to_str, node_id],
                )
                .map_err(storage_err)?;
            Ok(affected)
        })
    }

    /// Lista aristas del grafo, opcionalmente solo las vigentes (`valid_to IS NULL`).
    pub fn list_edges(&self, only_active: bool) -> Result<Vec<GraphEdge>> {
        self.with_conn(|conn| {
            let sql = if only_active {
                "SELECT id, from_node, to_node, relation, view, weight,
                        valid_from, valid_to, reason, created_at
                 FROM edges
                 WHERE valid_to IS NULL
                 ORDER BY created_at ASC, id ASC"
            } else {
                "SELECT id, from_node, to_node, relation, view, weight,
                        valid_from, valid_to, reason, created_at
                 FROM edges
                 ORDER BY created_at ASC, id ASC"
            };

            let mut stmt = conn.prepare(sql).map_err(storage_err)?;
            let mut rows = stmt.query([]).map_err(storage_err)?;
            let mut edges = Vec::new();
            while let Some(row) = rows.next().map_err(storage_err)? {
                edges.push(row_to_edge(row)?);
            }
            Ok(edges)
        })
    }

    /// Lista todas las aristas entrantes o salientes de un nodo concreto.
    pub fn list_edges_for_node(&self, node_id: &str) -> Result<Vec<GraphEdge>> {
        self.with_conn(|conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT id, from_node, to_node, relation, view, weight,
                            valid_from, valid_to, reason, created_at
                     FROM edges
                     WHERE from_node = ?1 OR to_node = ?1
                     ORDER BY created_at ASC, id ASC",
                )
                .map_err(storage_err)?;
            let mut rows = stmt.query(params![node_id]).map_err(storage_err)?;
            let mut edges = Vec::new();
            while let Some(row) = rows.next().map_err(storage_err)? {
                edges.push(row_to_edge(row)?);
            }
            Ok(edges)
        })
    }

    /// Busca nodos activos visibles mediante FTS5 con sanitización segura de tokens.
    pub fn search_fts(
        &self,
        query: &str,
        project_id: ProjectId,
        include_global: bool,
        limit: usize,
    ) -> Result<Vec<(String, f32)>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let Some(fts_expr) = build_fts5_query(query) else {
            return Ok(Vec::new());
        };

        let pid_str = project_id.to_string();
        let include_global_flag = i64::from(include_global);
        let limit_i64 = i64::try_from(limit).unwrap_or(i64::MAX);

        self.with_conn(|conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT n.id, bm25(nodes_fts) AS rank_score
                     FROM nodes_fts
                     JOIN nodes n ON n.id = nodes_fts.node_id
                     WHERE nodes_fts MATCH ?1
                       AND n.status = 'active'
                       AND n.valid_to IS NULL
                       AND ((n.scope_kind = 'project' AND n.project_id = ?2)
                            OR (?3 = 1 AND n.scope_kind = 'global'))
                     ORDER BY rank_score ASC, n.updated_at DESC
                     LIMIT ?4",
                )
                .map_err(storage_err)?;

            let mut rows = stmt
                .query(params![fts_expr, pid_str, include_global_flag, limit_i64])
                .map_err(storage_err)?;

            let mut results = Vec::new();
            while let Some(row) = rows.next().map_err(storage_err)? {
                let id: String = row.get(0).map_err(storage_err)?;
                let raw_bm25: f64 = row.get(1).map_err(storage_err)?;
                // En FTS5 `bm25()` devuelve valores negativos (más negativo = mejor relevancia).
                // Con pocos documentos `bm25()` puede acercarse a 0; garantizamos un mínimo positivo.
                let score = ((-raw_bm25) as f32).max(0.05);
                results.push((id, score));
            }
            Ok(results)
        })
    }

    /// Busca nodos activos dentro de un único `MemoryScope` exacto (para evolución A-MEM aislada).
    pub fn search_fts_in_scope(
        &self,
        query: &str,
        scope: MemoryScope,
        limit: usize,
    ) -> Result<Vec<(String, f32)>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let Some(fts_expr) = build_fts5_query(query) else {
            return Ok(Vec::new());
        };

        let (scope_kind, pid_opt) = scope_to_columns(scope);
        let limit_i64 = i64::try_from(limit).unwrap_or(i64::MAX);

        self.with_conn(|conn| {
            let sql = match scope_kind {
                "global" => {
                    "SELECT n.id, bm25(nodes_fts) AS rank_score
                     FROM nodes_fts
                     JOIN nodes n ON n.id = nodes_fts.node_id
                     WHERE nodes_fts MATCH ?1
                       AND n.status = 'active'
                       AND n.valid_to IS NULL
                       AND n.scope_kind = 'global'
                     ORDER BY rank_score ASC, n.updated_at DESC
                     LIMIT ?2"
                }
                _ => {
                    "SELECT n.id, bm25(nodes_fts) AS rank_score
                     FROM nodes_fts
                     JOIN nodes n ON n.id = nodes_fts.node_id
                     WHERE nodes_fts MATCH ?1
                       AND n.status = 'active'
                       AND n.valid_to IS NULL
                       AND n.scope_kind = 'project'
                       AND n.project_id = ?2
                     ORDER BY rank_score ASC, n.updated_at DESC
                     LIMIT ?3"
                }
            };

            let mut stmt = conn.prepare(sql).map_err(storage_err)?;
            let mut rows = match pid_opt {
                Some(pid) => stmt
                    .query(params![fts_expr, pid, limit_i64])
                    .map_err(storage_err)?,
                None => stmt
                    .query(params![fts_expr, limit_i64])
                    .map_err(storage_err)?,
            };

            let mut results = Vec::new();
            while let Some(row) = rows.next().map_err(storage_err)? {
                let id: String = row.get(0).map_err(storage_err)?;
                let raw_bm25: f64 = row.get(1).map_err(storage_err)?;
                let score = ((-raw_bm25) as f32).max(0.05);
                results.push((id, score));
            }
            Ok(results)
        })
    }

    /// Inserta una propuesta sanitizada en la bandeja `inbox_proposals`.
    pub fn insert_proposal(&self, proposal: &InboxProposal) -> Result<()> {
        let kind = proposal.kind.to_string();
        let project_id = proposal.project_id.map(|p| p.to_string());
        let status = proposal.status.to_string();
        let created_at = proposal.created_at.to_rfc3339();
        let decided_at = proposal.decided_at.map(|dt| dt.to_rfc3339());

        self.with_conn(|conn| {
            conn.execute(
                "INSERT INTO inbox_proposals (
                     id, kind, project_id, source_node_id, title,
                     sanitized_summary, sanitized_body, rationale,
                     recommended_action, confidence, status, created_at, decided_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
                params![
                    proposal.id,
                    kind,
                    project_id,
                    proposal.source_node_id,
                    proposal.title,
                    proposal.sanitized_summary,
                    proposal.sanitized_body,
                    proposal.rationale,
                    proposal.recommended_action,
                    f64::from(proposal.confidence),
                    status,
                    created_at,
                    decided_at,
                ],
            )
            .map_err(storage_err)?;
            Ok(())
        })
    }

    /// Lista propuestas del Inbox filtradas opcionalmente por estado.
    pub fn list_proposals(
        &self,
        status: Option<InboxProposalStatus>,
    ) -> Result<Vec<InboxProposal>> {
        self.with_conn(|conn| {
            let mut sql = String::from(
                "SELECT id, kind, project_id, source_node_id, title,
                        sanitized_summary, sanitized_body, rationale,
                        recommended_action, confidence, status, created_at, decided_at
                 FROM inbox_proposals",
            );
            let status_str = status.map(|s| s.to_string());
            if status_str.is_some() {
                sql.push_str(" WHERE status = ?1");
            }
            sql.push_str(" ORDER BY created_at DESC, id ASC");

            let mut stmt = conn.prepare(&sql).map_err(storage_err)?;
            let mut rows = match status_str {
                Some(st) => stmt.query(params![st]).map_err(storage_err)?,
                None => stmt.query([]).map_err(storage_err)?,
            };

            let mut proposals = Vec::new();
            while let Some(row) = rows.next().map_err(storage_err)? {
                proposals.push(row_to_proposal(row)?);
            }
            Ok(proposals)
        })
    }

    /// Obtiene una propuesta concreta del Inbox por identificador.
    pub fn get_proposal(&self, id: &str) -> Result<Option<InboxProposal>> {
        self.with_conn(|conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT id, kind, project_id, source_node_id, title,
                            sanitized_summary, sanitized_body, rationale,
                            recommended_action, confidence, status, created_at, decided_at
                     FROM inbox_proposals
                     WHERE id = ?1",
                )
                .map_err(storage_err)?;

            stmt.query_row(params![id], |row| Ok(row_to_proposal(row)))
                .optional()
                .map_err(storage_err)?
                .transpose()
        })
    }

    /// Actualiza el estado y la fecha de decisión de una propuesta del Inbox.
    pub fn update_proposal_status(
        &self,
        id: &str,
        status: InboxProposalStatus,
        decided_at: Option<DateTime<Utc>>,
        note: Option<&str>,
    ) -> Result<()> {
        let status_str = status.to_string();
        let decided_at_str = decided_at.map(|dt| dt.to_rfc3339());
        let cleaned_note = note.map(str::trim).filter(|n| !n.is_empty());

        self.with_conn(|conn| {
            let existing: Option<String> = conn
                .query_row(
                    "SELECT rationale FROM inbox_proposals WHERE id = ?1",
                    params![id],
                    |r| r.get(0),
                )
                .optional()
                .map_err(storage_err)?;

            let Some(mut rationale) = existing else {
                return Err(CorvusError::NotFound(format!(
                    "Propuesta de Inbox '{}' no encontrada",
                    id
                )));
            };

            if let Some(note_text) = cleaned_note {
                if !rationale.is_empty() {
                    rationale.push('\n');
                }
                rationale.push_str("Nota de decisión: ");
                rationale.push_str(note_text);
            }

            conn.execute(
                "UPDATE inbox_proposals
                 SET status = ?1, decided_at = ?2, rationale = ?3
                 WHERE id = ?4",
                params![status_str, decided_at_str, rationale, id],
            )
            .map_err(storage_err)?;

            Ok(())
        })
    }

    /// Actualiza la acción recomendada y confianza calibrada (p. ej. tras pasar System-One).
    pub fn update_proposal_triage(
        &self,
        id: &str,
        recommended_action: &str,
        confidence: f32,
    ) -> Result<()> {
        let clamped_conf = confidence.clamp(0.0, 1.0);
        self.with_conn(|conn| {
            let affected = conn
                .execute(
                    "UPDATE inbox_proposals
                     SET recommended_action = ?1, confidence = ?2
                     WHERE id = ?3",
                    params![recommended_action, f64::from(clamped_conf), id],
                )
                .map_err(storage_err)?;
            if affected == 0 {
                return Err(CorvusError::NotFound(format!(
                    "Propuesta de Inbox '{}' no encontrada para triaje",
                    id
                )));
            }
            Ok(())
        })
    }

    /// Consulta el estado de sincronización de un archivo Markdown en `vault_file_state`.
    pub fn get_vault_state(&self, file_path: &str) -> Result<Option<VaultFileState>> {
        self.with_conn(|conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT file_path, node_id, sha256, updated_at
                     FROM vault_file_state
                     WHERE file_path = ?1",
                )
                .map_err(storage_err)?;

            stmt.query_row(params![file_path], |row| Ok(row_to_vault_state(row)))
                .optional()
                .map_err(storage_err)?
                .transpose()
        })
    }

    /// Inserta o actualiza el hash SHA-256 de un archivo de bóveda Obsidian.
    pub fn upsert_vault_state(
        &self,
        file_path: &str,
        node_id: &str,
        sha256: &str,
        updated_at: DateTime<Utc>,
    ) -> Result<()> {
        let updated_str = updated_at.to_rfc3339();
        self.with_conn(|conn| {
            conn.execute(
                "INSERT INTO vault_file_state (file_path, node_id, sha256, updated_at)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(file_path) DO UPDATE SET
                     node_id = excluded.node_id,
                     sha256 = excluded.sha256,
                     updated_at = excluded.updated_at",
                params![file_path, node_id, sha256, updated_str],
            )
            .map_err(storage_err)?;
            Ok(())
        })
    }

    /// Lista todos los registros de `vault_file_state`.
    pub fn list_vault_states(&self) -> Result<Vec<VaultFileState>> {
        self.with_conn(|conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT file_path, node_id, sha256, updated_at
                     FROM vault_file_state
                     ORDER BY file_path ASC",
                )
                .map_err(storage_err)?;
            let mut rows = stmt.query([]).map_err(storage_err)?;
            let mut items = Vec::new();
            while let Some(row) = rows.next().map_err(storage_err)? {
                items.push(row_to_vault_state(row)?);
            }
            Ok(items)
        })
    }

    /// Elimina una entrada obsoleta de `vault_file_state`.
    pub fn delete_vault_state(&self, file_path: &str) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                "DELETE FROM vault_file_state WHERE file_path = ?1",
                params![file_path],
            )
            .map_err(storage_err)?;
            Ok(())
        })
    }

    /// Calcula estadísticas del grafo respetando el aislamiento cuando se filtra por proyecto.
    pub fn stats(&self, project_id: Option<ProjectId>, vault_path: &Path) -> Result<GraphStats> {
        self.with_conn(|conn| match project_id {
            Some(pid) => {
                let pid_str = pid.to_string();
                let project_nodes = count_query(
                    conn,
                    "SELECT COUNT(*) FROM nodes WHERE scope_kind = 'project' AND project_id = ?1",
                    params![pid_str],
                )?;
                let global_nodes = count_query(
                    conn,
                    "SELECT COUNT(*) FROM nodes WHERE scope_kind = 'global'",
                    [],
                )?;
                let total_nodes = project_nodes + global_nodes;
                let active_nodes = count_query(
                    conn,
                    "SELECT COUNT(*) FROM nodes
                     WHERE status = 'active' AND valid_to IS NULL
                       AND ((scope_kind = 'project' AND project_id = ?1) OR scope_kind = 'global')",
                    params![pid_str],
                )?;
                let superseded_nodes = count_query(
                    conn,
                    "SELECT COUNT(*) FROM nodes
                     WHERE status = 'superseded'
                       AND ((scope_kind = 'project' AND project_id = ?1) OR scope_kind = 'global')",
                    params![pid_str],
                )?;
                let total_edges = count_query(
                    conn,
                    "SELECT COUNT(*) FROM edges e
                     JOIN nodes nf ON nf.id = e.from_node
                     JOIN nodes nt ON nt.id = e.to_node
                     WHERE ((nf.scope_kind = 'project' AND nf.project_id = ?1) OR nf.scope_kind = 'global')
                       AND ((nt.scope_kind = 'project' AND nt.project_id = ?1) OR nt.scope_kind = 'global')",
                    params![pid_str],
                )?;
                let pending_inbox = count_query(
                    conn,
                    "SELECT COUNT(*) FROM inbox_proposals
                     WHERE status = 'pending' AND (project_id IS NULL OR project_id = ?1)",
                    params![pid_str],
                )?;

                Ok(GraphStats {
                    total_nodes,
                    active_nodes,
                    superseded_nodes,
                    total_edges,
                    project_nodes,
                    global_nodes,
                    pending_inbox,
                    vault_path: vault_path.to_path_buf(),
                })
            }
            None => {
                let total_nodes = count_query(conn, "SELECT COUNT(*) FROM nodes", [])?;
                let active_nodes = count_query(
                    conn,
                    "SELECT COUNT(*) FROM nodes WHERE status = 'active' AND valid_to IS NULL",
                    [],
                )?;
                let superseded_nodes = count_query(
                    conn,
                    "SELECT COUNT(*) FROM nodes WHERE status = 'superseded'",
                    [],
                )?;
                let total_edges = count_query(conn, "SELECT COUNT(*) FROM edges", [])?;
                let project_nodes = count_query(
                    conn,
                    "SELECT COUNT(*) FROM nodes WHERE scope_kind = 'project'",
                    [],
                )?;
                let global_nodes = count_query(
                    conn,
                    "SELECT COUNT(*) FROM nodes WHERE scope_kind = 'global'",
                    [],
                )?;
                let pending_inbox = count_query(
                    conn,
                    "SELECT COUNT(*) FROM inbox_proposals WHERE status = 'pending'",
                    [],
                )?;

                Ok(GraphStats {
                    total_nodes,
                    active_nodes,
                    superseded_nodes,
                    total_edges,
                    project_nodes,
                    global_nodes,
                    pending_inbox,
                    vault_path: vault_path.to_path_buf(),
                })
            }
        })
    }
}

/// Tokeniza y sanitiza una consulta de texto libre para evitar errores de sintaxis en SQLite FTS5.
pub(crate) fn build_fts5_query(raw: &str) -> Option<String> {
    let mut seen = HashSet::new();
    let mut terms = Vec::new();
    let mut current = String::new();

    for ch in raw.chars() {
        if ch.is_alphanumeric() {
            current.push(ch);
        } else if !current.is_empty() {
            let key = current.to_lowercase();
            if seen.insert(key) {
                terms.push(format!("\"{current}\""));
            }
            current.clear();
            if terms.len() >= 24 {
                break;
            }
        }
    }

    if !current.is_empty() && terms.len() < 24 {
        let key = current.to_lowercase();
        if seen.insert(key) {
            terms.push(format!("\"{current}\""));
        }
    }

    if terms.is_empty() {
        None
    } else {
        Some(terms.join(" OR "))
    }
}

fn scope_to_columns(scope: MemoryScope) -> (&'static str, Option<String>) {
    match scope {
        MemoryScope::Project(pid) => ("project", Some(pid.to_string())),
        MemoryScope::Global => ("global", None),
    }
}

fn columns_to_scope(scope_kind: &str, project_id: Option<String>) -> Result<MemoryScope> {
    match scope_kind {
        "global" => Ok(MemoryScope::Global),
        "project" => {
            let pid_str = project_id.ok_or_else(|| {
                CorvusError::Storage("Fila de nodo 'project' sin project_id".to_string())
            })?;
            Ok(MemoryScope::Project(ProjectId::from_str(&pid_str)?))
        }
        other => Err(CorvusError::Storage(format!(
            "scope_kind desconocido en SQLite: '{other}'"
        ))),
    }
}

fn row_to_node(row: &Row<'_>) -> Result<GraphNode> {
    let id: String = row.get(0).map_err(storage_err)?;
    let scope_kind: String = row.get(1).map_err(storage_err)?;
    let project_id_raw: Option<String> = row.get(2).map_err(storage_err)?;
    let view_str: String = row.get(3).map_err(storage_err)?;
    let layer_str: String = row.get(4).map_err(storage_err)?;
    let status_str: String = row.get(5).map_err(storage_err)?;
    let title: String = row.get(6).map_err(storage_err)?;
    let short_summary: String = row.get(7).map_err(storage_err)?;
    let body: String = row.get(8).map_err(storage_err)?;
    let tags_json: String = row.get(9).map_err(storage_err)?;
    let confidence: f64 = row.get(10).map_err(storage_err)?;
    let valid_from_str: String = row.get(11).map_err(storage_err)?;
    let valid_to_str: Option<String> = row.get(12).map_err(storage_err)?;
    let created_at_str: String = row.get(13).map_err(storage_err)?;
    let updated_at_str: String = row.get(14).map_err(storage_err)?;
    let source_session_raw: Option<String> = row.get(15).map_err(storage_err)?;
    let human_edited_int: i64 = row.get(16).map_err(storage_err)?;

    let scope = columns_to_scope(&scope_kind, project_id_raw)?;
    let view = GraphView::from_str(&view_str)?;
    let layer = MemoryLayer::from_str(&layer_str)?;
    let status = MemoryStatus::from_str(&status_str)?;
    let tags: Vec<String> = serde_json::from_str(&tags_json)
        .map_err(|e| CorvusError::Storage(format!("Error parseando tags_json: {e}")))?;
    let valid_from = parse_rfc3339(&valid_from_str)?;
    let valid_to = valid_to_str.as_deref().map(parse_rfc3339).transpose()?;
    let created_at = parse_rfc3339(&created_at_str)?;
    let updated_at = parse_rfc3339(&updated_at_str)?;
    let source_session_id = source_session_raw
        .as_deref()
        .map(SessionId::from_str)
        .transpose()?;

    Ok(GraphNode {
        id,
        scope,
        view,
        layer,
        status,
        title,
        short_summary,
        body,
        tags,
        confidence: confidence as f32,
        valid_from,
        valid_to,
        created_at,
        updated_at,
        source_session_id,
        human_edited: human_edited_int != 0,
    })
}

fn row_to_edge(row: &Row<'_>) -> Result<GraphEdge> {
    let id: String = row.get(0).map_err(storage_err)?;
    let from_node: String = row.get(1).map_err(storage_err)?;
    let to_node: String = row.get(2).map_err(storage_err)?;
    let relation_str: String = row.get(3).map_err(storage_err)?;
    let view_str: String = row.get(4).map_err(storage_err)?;
    let weight: f64 = row.get(5).map_err(storage_err)?;
    let valid_from_str: String = row.get(6).map_err(storage_err)?;
    let valid_to_str: Option<String> = row.get(7).map_err(storage_err)?;
    let reason: String = row.get(8).map_err(storage_err)?;
    let created_at_str: String = row.get(9).map_err(storage_err)?;

    Ok(GraphEdge {
        id,
        from_node,
        to_node,
        relation: EdgeRelation::from_str(&relation_str)?,
        view: GraphView::from_str(&view_str)?,
        weight: weight as f32,
        valid_from: parse_rfc3339(&valid_from_str)?,
        valid_to: valid_to_str.as_deref().map(parse_rfc3339).transpose()?,
        reason,
        created_at: parse_rfc3339(&created_at_str)?,
    })
}

fn row_to_proposal(row: &Row<'_>) -> Result<InboxProposal> {
    let id: String = row.get(0).map_err(storage_err)?;
    let kind_str: String = row.get(1).map_err(storage_err)?;
    let project_id_raw: Option<String> = row.get(2).map_err(storage_err)?;
    let source_node_id: Option<String> = row.get(3).map_err(storage_err)?;
    let title: String = row.get(4).map_err(storage_err)?;
    let sanitized_summary: String = row.get(5).map_err(storage_err)?;
    let sanitized_body: String = row.get(6).map_err(storage_err)?;
    let rationale: String = row.get(7).map_err(storage_err)?;
    let recommended_action: String = row.get(8).map_err(storage_err)?;
    let confidence: f64 = row.get(9).map_err(storage_err)?;
    let status_str: String = row.get(10).map_err(storage_err)?;
    let created_at_str: String = row.get(11).map_err(storage_err)?;
    let decided_at_str: Option<String> = row.get(12).map_err(storage_err)?;

    Ok(InboxProposal {
        id,
        kind: InboxProposalKind::from_str(&kind_str)?,
        project_id: project_id_raw
            .as_deref()
            .map(ProjectId::from_str)
            .transpose()?,
        source_node_id,
        title,
        sanitized_summary,
        sanitized_body,
        rationale,
        recommended_action,
        confidence: confidence as f32,
        status: InboxProposalStatus::from_str(&status_str)?,
        created_at: parse_rfc3339(&created_at_str)?,
        decided_at: decided_at_str.as_deref().map(parse_rfc3339).transpose()?,
    })
}

fn row_to_vault_state(row: &Row<'_>) -> Result<VaultFileState> {
    let file_path: String = row.get(0).map_err(storage_err)?;
    let node_id: String = row.get(1).map_err(storage_err)?;
    let sha256: String = row.get(2).map_err(storage_err)?;
    let updated_at_str: String = row.get(3).map_err(storage_err)?;

    Ok(VaultFileState {
        file_path,
        node_id,
        sha256,
        updated_at: parse_rfc3339(&updated_at_str)?,
    })
}

fn count_query<P: rusqlite::Params>(conn: &Connection, sql: &str, params: P) -> Result<usize> {
    let count: i64 = conn
        .query_row(sql, params, |r| r.get(0))
        .map_err(storage_err)?;
    usize::try_from(count.max(0))
        .map_err(|e| CorvusError::Storage(format!("Desbordamiento contando filas: {e}")))
}

fn parse_rfc3339(raw: &str) -> Result<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(raw)
        .map(|dt| dt.with_timezone(&Utc))
        .map_err(|e| CorvusError::Storage(format!("Timestamp RFC3339 inválido '{raw}': {e}")))
}

fn storage_err(err: rusqlite::Error) -> CorvusError {
    CorvusError::Storage(format!("Error SQLite en GraphStore: {err}"))
}
