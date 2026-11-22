//! Almacén SQLite persistente (modo WAL) para decisiones, retroalimentación y snapshots de System-One.

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{DateTime, Utc};
use corvus_core::{CorvusError, Result};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Alias tipado de una fila de snapshot cargada desde SQLite.
pub type SnapshotRecord = (u64, PersistedWeights, f32, f32, usize, DateTime<Utc>);

/// Ejemplo supervisado recuperado de `decision_examples` listo para entrenar el modelo.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LabeledExample {
    pub id: String,
    pub domain: String,
    pub state_summary: String,
    pub question: String,
    pub choices: Vec<String>,
    pub target_index: usize,
    pub reward: f32,
}

/// Pesos y parámetros de calibración serializables del modelo lineal System-One.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PersistedWeights {
    pub weights: Vec<f32>,
    pub overlap_weight: f32,
    pub temperature: f32,
}

/// Almacén SQLite 100% local para ejemplos de decisión y versiones entrenadas de System-One.
///
/// Usa `Arc<Mutex<Connection>>`, modo `WAL` y `busy_timeout(5s)` para tolerar concurrencia
/// segura entre hebras dentro del daemon.
#[derive(Debug, Clone)]
pub struct SystemOneStore {
    conn: Arc<Mutex<Connection>>,
}

impl SystemOneStore {
    /// Abre o crea la base de datos SQLite en `db_path`, aplicando permisos privados (`0o700`/`0o600`).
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
                "No se pudo abrir la base de datos System-One '{}': {e}",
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

    /// Abre una base de datos SQLite efímera en memoria RAM (ideal para pruebas unitarias).
    pub fn open_in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory().map_err(|e| {
            CorvusError::Storage(format!(
                "No se pudo abrir la base de datos System-One en memoria: {e}"
            ))
        })?;

        Self::from_connection(conn)
    }

    fn from_connection(conn: Connection) -> Result<Self> {
        conn.busy_timeout(Duration::from_secs(5)).map_err(|e| {
            CorvusError::Storage(format!(
                "Error configurando busy_timeout en SQLite System-One: {e}"
            ))
        })?;

        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;

             CREATE TABLE IF NOT EXISTS decision_examples (
                 id TEXT PRIMARY KEY,
                 domain TEXT NOT NULL,
                 state_summary TEXT NOT NULL,
                 question TEXT NOT NULL,
                 choices_json TEXT NOT NULL,
                 chosen_index INTEGER NOT NULL,
                 predicted_confidence REAL NOT NULL,
                 target_index INTEGER,
                 reward REAL,
                 created_at TEXT NOT NULL
             );
             CREATE INDEX IF NOT EXISTS idx_decision_examples_created
                 ON decision_examples(created_at);
             CREATE INDEX IF NOT EXISTS idx_decision_examples_labeled
                 ON decision_examples(target_index) WHERE target_index IS NOT NULL;

             CREATE TABLE IF NOT EXISTS model_snapshots (
                 version INTEGER PRIMARY KEY AUTOINCREMENT,
                 weights_json TEXT NOT NULL,
                 accuracy REAL NOT NULL,
                 brier_score REAL NOT NULL,
                 labeled_count INTEGER NOT NULL,
                 created_at TEXT NOT NULL
             );",
        )
        .map_err(|e| {
            CorvusError::Storage(format!(
                "Error inicializando esquema SQLite de System-One: {e}"
            ))
        })?;

        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
        })
    }

    fn with_conn<F, T>(&self, f: F) -> Result<T>
    where
        F: FnOnce(&mut Connection) -> Result<T>,
    {
        let mut guard = self
            .conn
            .lock()
            .map_err(|e| CorvusError::Storage(format!("Lock SQLite System-One envenenado: {e}")))?;
        f(&mut guard)
    }

    /// Registra una decisión inferida por el modelo (sin etiqueta de feedback todavía).
    #[allow(clippy::too_many_arguments)] // Mantiene la firma explícita del contrato de SystemOneStore.
    pub fn record_decision(
        &self,
        id: &str,
        domain: &str,
        state_summary: &str,
        question: &str,
        choices: &[String],
        chosen_index: usize,
        predicted_confidence: f32,
    ) -> Result<()> {
        validate_choices_and_index(choices, chosen_index, "chosen_index")?;
        if !predicted_confidence.is_finite() {
            return Err(CorvusError::Config(
                "predicted_confidence debe ser un número finito".to_string(),
            ));
        }

        let choices_json = serde_json::to_string(choices).map_err(|e| {
            CorvusError::Storage(format!("Error serializando choices en System-One: {e}"))
        })?;
        let chosen_idx_i64 = usize_to_i64(chosen_index, "chosen_index")?;
        let created_at = Utc::now().to_rfc3339();

        self.with_conn(|conn| {
            conn.execute(
                "INSERT INTO decision_examples (
                     id, domain, state_summary, question, choices_json,
                     chosen_index, predicted_confidence, target_index, reward, created_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, NULL, NULL, ?8)",
                params![
                    id,
                    domain,
                    state_summary,
                    question,
                    choices_json,
                    chosen_idx_i64,
                    f64::from(predicted_confidence),
                    created_at,
                ],
            )
            .map_err(|e| CorvusError::Storage(format!("Error registrando decisión '{id}': {e}")))?;
            Ok(())
        })
    }

    /// Asocia retroalimentación supervisada (`target_index`, `reward`) a una decisión existente.
    ///
    /// Devuelve [`CorvusError::NotFound`] si `decision_id` no existe en `decision_examples`.
    pub fn record_feedback(
        &self,
        decision_id: &str,
        target_index: usize,
        reward: f32,
    ) -> Result<()> {
        if !reward.is_finite() {
            return Err(CorvusError::Config(
                "reward debe ser un número finito".to_string(),
            ));
        }

        self.with_conn(|conn| {
            let choices_json: Option<String> = conn
                .query_row(
                    "SELECT choices_json FROM decision_examples WHERE id = ?1",
                    params![decision_id],
                    |row| row.get(0),
                )
                .optional()
                .map_err(|e| {
                    CorvusError::Storage(format!("Error consultando decisión '{decision_id}': {e}"))
                })?;

            let Some(choices_json) = choices_json else {
                return Err(CorvusError::NotFound(format!(
                    "Decisión System-One no encontrada: {decision_id}"
                )));
            };

            let choices: Vec<String> = serde_json::from_str(&choices_json).map_err(|e| {
                CorvusError::Storage(format!(
                    "Error deserializando choices de '{decision_id}': {e}"
                ))
            })?;
            validate_choices_and_index(&choices, target_index, "target_index")?;
            let target_idx_i64 = usize_to_i64(target_index, "target_index")?;

            let updated = conn
                .execute(
                    "UPDATE decision_examples
                     SET target_index = ?1, reward = ?2
                     WHERE id = ?3",
                    params![target_idx_i64, f64::from(reward), decision_id],
                )
                .map_err(|e| {
                    CorvusError::Storage(format!(
                        "Error actualizando feedback de decisión '{decision_id}': {e}"
                    ))
                })?;

            if updated == 0 {
                return Err(CorvusError::NotFound(format!(
                    "Decisión System-One no encontrada: {decision_id}"
                )));
            }

            Ok(())
        })
    }

    /// Inserta directamente un ejemplo ya etiquetado (p. ej. desde Inbox o rollback) y devuelve su ID.
    pub fn record_direct_example(
        &self,
        domain: &str,
        state_summary: &str,
        question: &str,
        choices: &[String],
        target_index: usize,
        reward: f32,
    ) -> Result<String> {
        validate_choices_and_index(choices, target_index, "target_index")?;
        if !reward.is_finite() {
            return Err(CorvusError::Config(
                "reward debe ser un número finito".to_string(),
            ));
        }

        let id = Uuid::new_v4().to_string();
        let choices_json = serde_json::to_string(choices).map_err(|e| {
            CorvusError::Storage(format!("Error serializando choices en System-One: {e}"))
        })?;
        let target_idx_i64 = usize_to_i64(target_index, "target_index")?;
        let created_at = Utc::now().to_rfc3339();

        self.with_conn(|conn| {
            conn.execute(
                "INSERT INTO decision_examples (
                     id, domain, state_summary, question, choices_json,
                     chosen_index, predicted_confidence, target_index, reward, created_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 1.0, ?6, ?7, ?8)",
                params![
                    id,
                    domain,
                    state_summary,
                    question,
                    choices_json,
                    target_idx_i64,
                    f64::from(reward),
                    created_at,
                ],
            )
            .map_err(|e| {
                CorvusError::Storage(format!("Error insertando ejemplo etiquetado '{id}': {e}"))
            })?;
            Ok(())
        })?;

        Ok(id)
    }

    /// Lista todos los ejemplos que ya cuentan con etiqueta supervisada en orden determinista.
    pub fn list_labeled_examples(&self) -> Result<Vec<LabeledExample>> {
        self.with_conn(|conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT id, domain, state_summary, question, choices_json, target_index, reward
                     FROM decision_examples
                     WHERE target_index IS NOT NULL
                     ORDER BY created_at ASC, rowid ASC",
                )
                .map_err(|e| {
                    CorvusError::Storage(format!(
                        "Error preparando consulta de ejemplos etiquetados: {e}"
                    ))
                })?;

            let rows = stmt
                .query_map([], |row| {
                    let id: String = row.get(0)?;
                    let domain: String = row.get(1)?;
                    let state_summary: String = row.get(2)?;
                    let question: String = row.get(3)?;
                    let choices_json: String = row.get(4)?;
                    let target_index_i64: i64 = row.get(5)?;
                    let reward_opt: Option<f64> = row.get(6)?;
                    Ok((
                        id,
                        domain,
                        state_summary,
                        question,
                        choices_json,
                        target_index_i64,
                        reward_opt,
                    ))
                })
                .map_err(|e| {
                    CorvusError::Storage(format!("Error leyendo ejemplos etiquetados: {e}"))
                })?;

            let mut out = Vec::new();
            for row_res in rows {
                let (id, domain, state_summary, question, choices_json, target_i64, reward_opt) =
                    row_res.map_err(|e| {
                        CorvusError::Storage(format!(
                            "Error deserializando fila de ejemplo etiquetado: {e}"
                        ))
                    })?;

                let choices: Vec<String> = serde_json::from_str(&choices_json).map_err(|e| {
                    CorvusError::Storage(format!(
                        "Error parseando choices_json del ejemplo '{id}': {e}"
                    ))
                })?;
                let target_index = i64_to_usize(target_i64, "target_index")?;
                validate_choices_and_index(&choices, target_index, "target_index")?;
                let reward = reward_opt.unwrap_or(1.0) as f32;

                out.push(LabeledExample {
                    id,
                    domain,
                    state_summary,
                    question,
                    choices,
                    target_index,
                    reward,
                });
            }

            Ok(out)
        })
    }

    /// Devuelve el total de decisiones registradas (etiquetadas y sin etiquetar).
    pub fn count_decisions(&self) -> Result<usize> {
        self.with_conn(|conn| {
            let count: i64 = conn
                .query_row("SELECT COUNT(*) FROM decision_examples", [], |row| {
                    row.get(0)
                })
                .map_err(|e| {
                    CorvusError::Storage(format!("Error contando decisiones en System-One: {e}"))
                })?;
            i64_to_usize(count, "count_decisions")
        })
    }

    /// Devuelve el número de decisiones que ya poseen etiqueta supervisada.
    pub fn count_labeled_examples(&self) -> Result<usize> {
        self.with_conn(|conn| {
            let count: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM decision_examples WHERE target_index IS NOT NULL",
                    [],
                    |row| row.get(0),
                )
                .map_err(|e| {
                    CorvusError::Storage(format!(
                        "Error contando ejemplos etiquetados en System-One: {e}"
                    ))
                })?;
            i64_to_usize(count, "count_labeled_examples")
        })
    }

    /// Persiste un nuevo snapshot de pesos entrenados y devuelve `(version, created_at)`.
    pub fn save_snapshot(
        &self,
        weights: &PersistedWeights,
        accuracy: f32,
        brier_score: f32,
        labeled_count: usize,
    ) -> Result<(u64, DateTime<Utc>)> {
        let weights_json = serde_json::to_string(weights).map_err(|e| {
            CorvusError::Storage(format!("Error serializando pesos de System-One: {e}"))
        })?;
        let labeled_count_i64 = usize_to_i64(labeled_count, "labeled_count")?;
        let now = Utc::now();
        let created_at = now.to_rfc3339();

        let version = self.with_conn(|conn| {
            conn.execute(
                "INSERT INTO model_snapshots (
                     weights_json, accuracy, brier_score, labeled_count, created_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    weights_json,
                    f64::from(accuracy),
                    f64::from(brier_score),
                    labeled_count_i64,
                    created_at,
                ],
            )
            .map_err(|e| {
                CorvusError::Storage(format!("Error guardando snapshot System-One: {e}"))
            })?;

            let rowid = conn.last_insert_rowid();
            u64::try_from(rowid).map_err(|e| {
                CorvusError::Storage(format!("Versión de snapshot inválida ({rowid}): {e}"))
            })
        })?;

        Ok((version, now))
    }

    /// Carga el snapshot más reciente guardado en `model_snapshots`, si existe alguno.
    pub fn load_latest_snapshot(&self) -> Result<Option<SnapshotRecord>> {
        self.with_conn(|conn| {
            let row = conn
                .query_row(
                    "SELECT version, weights_json, accuracy, brier_score, labeled_count, created_at
                     FROM model_snapshots
                     ORDER BY version DESC
                     LIMIT 1",
                    [],
                    |row| {
                        let version_i64: i64 = row.get(0)?;
                        let weights_json: String = row.get(1)?;
                        let accuracy: f64 = row.get(2)?;
                        let brier_score: f64 = row.get(3)?;
                        let labeled_count_i64: i64 = row.get(4)?;
                        let created_at: String = row.get(5)?;
                        Ok((
                            version_i64,
                            weights_json,
                            accuracy,
                            brier_score,
                            labeled_count_i64,
                            created_at,
                        ))
                    },
                )
                .optional()
                .map_err(|e| {
                    CorvusError::Storage(format!(
                        "Error cargando último snapshot de System-One: {e}"
                    ))
                })?;

            let Some((
                version_i64,
                weights_json,
                accuracy,
                brier_score,
                labeled_count_i64,
                created_at_str,
            )) = row
            else {
                return Ok(None);
            };

            let version = u64::try_from(version_i64).map_err(|e| {
                CorvusError::Storage(format!("Versión SQLite inválida ({version_i64}): {e}"))
            })?;
            let weights: PersistedWeights = serde_json::from_str(&weights_json).map_err(|e| {
                CorvusError::Storage(format!("Error deserializando snapshot v{version}: {e}"))
            })?;
            let labeled_count = i64_to_usize(labeled_count_i64, "labeled_count")?;
            let created_at = DateTime::parse_from_rfc3339(&created_at_str)
                .map(|dt| dt.with_timezone(&Utc))
                .map_err(|e| {
                    CorvusError::Storage(format!(
                        "Timestamp inválido en snapshot v{version} ('{created_at_str}'): {e}"
                    ))
                })?;

            Ok(Some((
                version,
                weights,
                accuracy as f32,
                brier_score as f32,
                labeled_count,
                created_at,
            )))
        })
    }
}

fn validate_choices_and_index(choices: &[String], index: usize, field_name: &str) -> Result<()> {
    if choices.is_empty() {
        return Err(CorvusError::Config(
            "La lista de opciones no puede estar vacía".to_string(),
        ));
    }
    if index >= choices.len() {
        return Err(CorvusError::Config(format!(
            "{field_name} ({index}) fuera de rango para {} opciones",
            choices.len()
        )));
    }
    Ok(())
}

fn usize_to_i64(value: usize, field_name: &str) -> Result<i64> {
    i64::try_from(value).map_err(|e| {
        CorvusError::Storage(format!(
            "Valor fuera de rango para '{field_name}' ({value}): {e}"
        ))
    })
}

fn i64_to_usize(value: i64, field_name: &str) -> Result<usize> {
    usize::try_from(value).map_err(|e| {
        CorvusError::Storage(format!(
            "Entero negativo o inválido en '{field_name}' ({value}): {e}"
        ))
    })
}
