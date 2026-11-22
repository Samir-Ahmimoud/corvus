//! Registro local Zero-Trust de skills sobre SQLite (WAL) con cuarentena, auditoría y ejecución confinada.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use corvus_core::{
    CorvusError, InboxProposal, InboxProposalKind, InboxProposalStatus, NetworkPolicy, ProjectId,
    ResourceLimits, Result, SandboxExecRequest, SandboxProvider, SkillDescriptor, SkillExecOutput,
    SkillExecutionMode, SkillManifest, SkillRecord, SkillRegistry, SkillScanFinding,
    SkillScanReport, SkillScanSeverity, SkillScanVerdict, SkillStatus,
};
use corvus_graph::{ContextGraph, sanitize_for_global};
use corvus_system1::LocalSystemOne;
use rusqlite::{Connection, OptionalExtension, Row, params};
use tracing::{info, warn};
use uuid::Uuid;

use crate::downloader::{SkillSourcePolicy, download_skill_pinned};
use crate::generator::draft_skill_from_graph;
use crate::manifest::{
    INSTRUCTIONS_FILE, MANIFEST_FILE, load_skill_package, validate_entrypoint_relpath,
};
use crate::scanner::scan_skill_package;
use crate::wasm_runner::WasmSkillRunner;

/// Almacén persistente Zero-Trust de skills con flujo obligatorio `Quarantined` -> `Active`/`Rejected`.
#[derive(Debug, Clone)]
pub struct LocalSkillRegistry {
    conn: Arc<Mutex<Connection>>,
    skills_root: PathBuf,
}

impl LocalSkillRegistry {
    /// Abre o inicializa el registro de skills en `db_path` y su directorio aislado `skills_dir` (`0o700`/`0o600`).
    pub fn open(db_path: &Path, skills_dir: &Path) -> Result<Self> {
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
        std::fs::create_dir_all(skills_dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(skills_dir, std::fs::Permissions::from_mode(0o700))?;
        }

        let conn = Connection::open(db_path).map_err(|e| {
            CorvusError::Storage(format!(
                "No se pudo abrir la base de datos de skills '{}': {e}",
                db_path.display()
            ))
        })?;

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(db_path, std::fs::Permissions::from_mode(0o600))?;
        }

        Self::from_connection(conn, skills_dir.to_path_buf())
    }

    /// Crea un registro de skills con SQLite efímero en RAM y almacenamiento en `skills_dir`.
    pub fn open_in_memory(skills_dir: &Path) -> Result<Self> {
        std::fs::create_dir_all(skills_dir)?;
        let conn = Connection::open_in_memory().map_err(|e| {
            CorvusError::Storage(format!(
                "No se pudo abrir la base de datos de skills en memoria: {e}"
            ))
        })?;

        Self::from_connection(conn, skills_dir.to_path_buf())
    }

    fn from_connection(conn: Connection, skills_root: PathBuf) -> Result<Self> {
        conn.busy_timeout(Duration::from_secs(5)).map_err(|e| {
            CorvusError::Storage(format!(
                "Error configurando busy_timeout en LocalSkillRegistry: {e}"
            ))
        })?;

        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;

             CREATE TABLE IF NOT EXISTS skills (
                 name TEXT PRIMARY KEY,
                 version TEXT NOT NULL,
                 sha256 TEXT NOT NULL,
                 status TEXT NOT NULL,
                 manifest_json TEXT NOT NULL,
                 instructions_md TEXT NOT NULL,
                 scan_report_json TEXT NOT NULL,
                 install_dir TEXT NOT NULL,
                 installed_at TEXT NOT NULL,
                 updated_at TEXT NOT NULL
             );
             CREATE INDEX IF NOT EXISTS idx_skills_status ON skills(status, name);",
        )
        .map_err(|e| {
            CorvusError::Storage(format!(
                "Error inicializando esquema de LocalSkillRegistry: {e}"
            ))
        })?;

        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
            skills_root,
        })
    }

    fn with_conn<F, T>(&self, f: F) -> Result<T>
    where
        F: FnOnce(&mut Connection) -> Result<T>,
    {
        let mut guard = self.conn.lock().map_err(|e| {
            CorvusError::Storage(format!(
                "Lock de conexión LocalSkillRegistry envenenado: {e}"
            ))
        })?;
        f(&mut guard)
    }

    /// Instala una skill local copiándola a `skills_dir/<name>/<version>/` siempre en `Quarantined`.
    pub fn install_local(&self, source_dir: &Path) -> Result<SkillRecord> {
        let pkg = load_skill_package(source_dir)?;
        let scan_report = scan_skill_package(&pkg.manifest, &pkg.instructions_md);

        let manifest_raw = std::fs::read(source_dir.join(MANIFEST_FILE))?;
        let instructions_raw = std::fs::read(source_dir.join(INSTRUCTIONS_FILE))?;

        let install_dir = self
            .skills_root
            .join(&pkg.manifest.name)
            .join(&pkg.manifest.version);
        std::fs::create_dir_all(&install_dir)?;

        let same_dir = match (
            std::fs::canonicalize(source_dir),
            std::fs::canonicalize(&install_dir),
        ) {
            (Ok(a), Ok(b)) => a == b,
            _ => false,
        };

        if !same_dir {
            std::fs::write(install_dir.join(MANIFEST_FILE), &manifest_raw)?;
            std::fs::write(install_dir.join(INSTRUCTIONS_FILE), &instructions_raw)?;
            if let Some(wasm_bytes) = pkg.wasm_bytes.as_deref()
                && let Some(ep) = pkg.manifest.entrypoint.as_deref()
            {
                let rel = validate_entrypoint_relpath(ep)?;
                let dest = install_dir.join(&rel);
                if let Some(parent) = dest.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                std::fs::write(&dest, wasm_bytes)?;
            }
        }

        let now = Utc::now();
        let record = SkillRecord {
            manifest: pkg.manifest,
            instructions_md: pkg.instructions_md,
            sha256: pkg.bundle_sha256,
            status: SkillStatus::Quarantined,
            scan_report,
            install_dir,
            installed_at: now,
            updated_at: now,
        };

        self.upsert_record(&record)?;

        if record.scan_report.verdict == SkillScanVerdict::Block {
            warn!(
                skill = %record.manifest.name,
                risk_score = record.scan_report.risk_score,
                "skill instalada en cuarentena con veredicto BLOCK"
            );
        } else {
            info!(
                skill = %record.manifest.name,
                version = %record.manifest.version,
                verdict = %record.scan_report.verdict,
                "skill instalada en cuarentena"
            );
        }

        self.get_record(&record.manifest.name)?
            .ok_or_else(|| CorvusError::Storage("Error recuperando skill recién instalada".into()))
    }

    /// Descarga una skill fijada por SHA-256 en directorio temporal y la registra en `Quarantined`.
    pub async fn download_pinned(
        &self,
        url: &str,
        expected_sha256: &str,
        policy: &SkillSourcePolicy,
    ) -> Result<SkillRecord> {
        let staging = tempfile::tempdir()?;
        let _pkg = download_skill_pinned(url, expected_sha256, policy, staging.path()).await?;
        self.install_local(staging.path())
    }

    /// Genera un borrador sanitizado desde el Context Graph, lo guarda en disco y lo deja en `Quarantined`.
    pub fn draft_from_graph(
        &self,
        graph: &ContextGraph,
        project_id: ProjectId,
        skill_name: &str,
        query: &str,
    ) -> Result<SkillRecord> {
        let (manifest, instructions_md) =
            draft_skill_from_graph(graph, project_id, skill_name, query)?;
        let manifest_toml = toml::to_string_pretty(&manifest).map_err(|e| {
            CorvusError::Config(format!(
                "Error serializando manifiesto de skill auto-generada: {e}"
            ))
        })?;

        let staging = tempfile::tempdir()?;
        std::fs::write(staging.path().join(MANIFEST_FILE), manifest_toml.as_bytes())?;
        std::fs::write(
            staging.path().join(INSTRUCTIONS_FILE),
            instructions_md.as_bytes(),
        )?;

        self.install_local(staging.path())
    }

    /// Re-ejecuta el escáner estático y verifica integridad en disco actualizando `scan_report`.
    pub fn audit_skill(&self, name: &str) -> Result<SkillRecord> {
        let existing = self.get_record(name)?.ok_or_else(|| {
            CorvusError::NotFound(format!("Skill '{name}' no encontrada en el registro"))
        })?;

        let pkg = load_skill_package(&existing.install_dir)?;
        let mut report = scan_skill_package(&pkg.manifest, &pkg.instructions_md);

        if pkg.bundle_sha256 != existing.sha256 {
            report.findings.push(SkillScanFinding {
                code: "INTEGRITY_TAMPERED".to_string(),
                severity: SkillScanSeverity::Critical,
                message: format!(
                    "El hash en disco ({}) difiere del SHA-256 registrado ({})",
                    pkg.bundle_sha256, existing.sha256
                ),
            });
            report.risk_score = 100;
            report.verdict = SkillScanVerdict::Block;
        }

        let manifest_json = serde_json::to_string(&pkg.manifest).map_err(storage_serde_err)?;
        let scan_report_json = serde_json::to_string(&report).map_err(storage_serde_err)?;
        let updated_at = Utc::now().to_rfc3339();

        self.with_conn(|conn| {
            conn.execute(
                "UPDATE skills
                 SET manifest_json = ?1, instructions_md = ?2, scan_report_json = ?3, updated_at = ?4
                 WHERE name = ?5",
                params![
                    manifest_json,
                    pkg.instructions_md,
                    scan_report_json,
                    updated_at,
                    name
                ],
            )
            .map_err(storage_err)?;
            Ok(())
        })?;

        self.get_record(name)?
            .ok_or_else(|| CorvusError::NotFound(format!("Skill '{name}' no encontrada")))
    }

    /// Aprueba (`Active`) o rechaza (`Rejected`) una skill tras comprobar escáner e integridad.
    pub fn decide_skill(&self, name: &str, approve: bool) -> Result<SkillRecord> {
        let existing = self.get_record(name)?.ok_or_else(|| {
            CorvusError::NotFound(format!("Skill '{name}' no encontrada en el registro"))
        })?;

        let new_status = if approve {
            let pkg = load_skill_package(&existing.install_dir)?;
            if pkg.bundle_sha256 != existing.sha256 {
                return Err(CorvusError::PolicyDenied(format!(
                    "Integridad de la skill '{name}' comprometida en disco; ejecuta audit antes de activar"
                )));
            }
            let fresh_scan = scan_skill_package(&pkg.manifest, &pkg.instructions_md);
            if existing.scan_report.verdict == SkillScanVerdict::Block
                || fresh_scan.verdict == SkillScanVerdict::Block
            {
                return Err(CorvusError::PolicyDenied(
                    "Skill bloqueada por el escáner de seguridad anti-prompt-injection; no puede activarse"
                        .to_string(),
                ));
            }
            SkillStatus::Active
        } else {
            SkillStatus::Rejected
        };

        let status_str = new_status.to_string();
        let updated_at = Utc::now().to_rfc3339();

        self.with_conn(|conn| {
            conn.execute(
                "UPDATE skills SET status = ?1, updated_at = ?2 WHERE name = ?3",
                params![status_str, updated_at, name],
            )
            .map_err(storage_err)?;
            Ok(())
        })?;

        self.get_record(name)?
            .ok_or_else(|| CorvusError::NotFound(format!("Skill '{name}' no encontrada")))
    }

    /// Lista los registros de skills almacenados, filtrados opcionalmente por estado.
    pub fn list_records(&self, status: Option<SkillStatus>) -> Result<Vec<SkillRecord>> {
        self.with_conn(|conn| {
            let mut sql = String::from(
                "SELECT manifest_json, instructions_md, sha256, status, scan_report_json,
                        install_dir, installed_at, updated_at
                 FROM skills",
            );
            let status_str = status.map(|s| s.to_string());
            if status_str.is_some() {
                sql.push_str(" WHERE status = ?1");
            }
            sql.push_str(" ORDER BY name ASC");

            let mut stmt = conn.prepare(&sql).map_err(storage_err)?;
            let mut rows = match status_str {
                Some(st) => stmt.query(params![st]).map_err(storage_err)?,
                None => stmt.query([]).map_err(storage_err)?,
            };

            let mut out = Vec::new();
            while let Some(row) = rows.next().map_err(storage_err)? {
                out.push(row_to_record(row)?);
            }
            Ok(out)
        })
    }

    /// Obtiene un registro completo de skill por nombre único.
    pub fn get_record(&self, name: &str) -> Result<Option<SkillRecord>> {
        self.with_conn(|conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT manifest_json, instructions_md, sha256, status, scan_report_json,
                            install_dir, installed_at, updated_at
                     FROM skills
                     WHERE name = ?1",
                )
                .map_err(storage_err)?;

            stmt.query_row(params![name], |row| Ok(row_to_record(row)))
                .optional()
                .map_err(storage_err)?
                .transpose()
        })
    }

    /// Devuelve `(nombre, resumen)` de todas las skills `PromptOnly` activas para el compilador de contexto.
    pub fn active_prompt_skills_summary(&self) -> Result<Vec<(String, String)>> {
        let active = self.list_records(Some(SkillStatus::Active))?;
        let mut summaries = Vec::new();
        for record in active {
            if record.manifest.execution_mode != SkillExecutionMode::PromptOnly {
                continue;
            }
            let summary = if record.instructions_md.trim().is_empty() {
                record.manifest.description.clone()
            } else {
                format!(
                    "{}\n{}",
                    record.manifest.description,
                    truncate_chars(record.instructions_md.trim(), 800)
                )
            };
            summaries.push((record.manifest.name, summary));
        }
        Ok(summaries)
    }

    /// Ejecuta una skill `Active` verificando integridad en disco y confinamiento (`PromptOnly`, `Wasm` o `SandboxCommand`).
    pub async fn execute_skill(
        &self,
        name: &str,
        input: &str,
        worktree_path: Option<&Path>,
        sandbox: Option<&dyn SandboxProvider>,
    ) -> Result<SkillExecOutput> {
        let record = self.get_record(name)?.ok_or_else(|| {
            CorvusError::NotFound(format!("Skill '{name}' no encontrada en el registro"))
        })?;

        if record.status != SkillStatus::Active {
            return Err(CorvusError::PolicyDenied(format!(
                "La skill '{name}' tiene estado '{}' y debe estar 'active' para ejecutarse",
                record.status
            )));
        }

        let pkg = load_skill_package(&record.install_dir)?;
        if pkg.bundle_sha256 != record.sha256 {
            return Err(CorvusError::PolicyDenied(format!(
                "Integridad de la skill '{name}' comprometida en disco; ejecución denegada"
            )));
        }
        if scan_skill_package(&pkg.manifest, &pkg.instructions_md).verdict
            == SkillScanVerdict::Block
        {
            return Err(CorvusError::PolicyDenied(format!(
                "La skill '{name}' falló la verificación de seguridad en tiempo de ejecución"
            )));
        }

        match pkg.manifest.execution_mode {
            SkillExecutionMode::PromptOnly => {
                let started = Instant::now();
                let output = if input.trim().is_empty() {
                    pkg.instructions_md
                } else {
                    format!("{}\n\n## Entrada\n{}", pkg.instructions_md, input)
                };
                let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
                Ok(SkillExecOutput {
                    skill_name: pkg.manifest.name,
                    mode: SkillExecutionMode::PromptOnly,
                    output,
                    exit_code: 0,
                    fuel_consumed: None,
                    duration_ms,
                })
            }
            SkillExecutionMode::Wasm => {
                let wasm_bytes = pkg.wasm_bytes.ok_or_else(|| {
                    CorvusError::Config(format!(
                        "La skill WASM '{name}' no dispone de binario compilado"
                    ))
                })?;
                WasmSkillRunner::execute_async(wasm_bytes, pkg.manifest, input.to_string()).await
            }
            SkillExecutionMode::SandboxCommand => {
                let sb = sandbox.ok_or_else(|| {
                    CorvusError::Sandbox(format!(
                        "La skill '{name}' requiere un SandboxProvider para modo sandbox_command"
                    ))
                })?;
                let wt = worktree_path.ok_or_else(|| {
                    CorvusError::Sandbox(format!(
                        "La skill '{name}' requiere un worktree_path válido para modo sandbox_command"
                    ))
                })?;

                let entrypoint = pkg.manifest.entrypoint.as_deref().ok_or_else(|| {
                    CorvusError::Config(format!(
                        "La skill sandbox_command '{name}' requiere 'entrypoint'"
                    ))
                })?;
                let rel = validate_entrypoint_relpath(entrypoint)?;

                if pkg
                    .manifest
                    .permissions
                    .allow_network_hosts
                    .iter()
                    .any(|h| matches!(h.trim(), "*" | "*.*"))
                {
                    return Err(CorvusError::PolicyDenied(
                        "Comodín de red '*' prohibido al ejecutar sandbox_command".to_string(),
                    ));
                }

                let network = if pkg.manifest.permissions.allow_network_hosts.is_empty() {
                    NetworkPolicy::DenyAll
                } else {
                    NetworkPolicy::Allowlist(pkg.manifest.permissions.allow_network_hosts.clone())
                };
                let limits = ResourceLimits {
                    max_memory_mb: pkg.manifest.permissions.max_memory_mb,
                    ..ResourceLimits::default()
                };
                let args = if input.trim().is_empty() {
                    Vec::new()
                } else {
                    vec![input.to_string()]
                };

                let exec_out = sb
                    .execute(SandboxExecRequest {
                        worktree_path: wt.to_path_buf(),
                        command: rel.to_string_lossy().into_owned(),
                        args,
                        env: HashMap::new(),
                        network,
                        limits,
                    })
                    .await?;

                let output = combine_sandbox_output(&exec_out.stdout, &exec_out.stderr);
                Ok(SkillExecOutput {
                    skill_name: pkg.manifest.name,
                    mode: SkillExecutionMode::SandboxCommand,
                    output,
                    exit_code: exec_out.exit_code,
                    fuel_consumed: None,
                    duration_ms: exec_out.duration_ms,
                })
            }
        }
    }

    /// Crea una propuesta sanitizada en el Inbox del Context Graph con triaje offline vía `LocalSystemOne`.
    pub fn propose_in_graph(
        &self,
        graph: &ContextGraph,
        system1: &LocalSystemOne,
        record: &SkillRecord,
    ) -> Result<Option<String>> {
        let source_tag = format!("skill:{}", record.manifest.name);
        let pending = graph.list_inbox(Some(InboxProposalStatus::Pending))?;
        if pending.iter().any(|p| {
            p.kind == InboxProposalKind::CandidateSkill
                && p.source_node_id.as_deref() == Some(source_tag.as_str())
        }) {
            return Ok(None);
        }

        let title = format!(
            "Skill en cuarentena: {} v{}",
            record.manifest.name, record.manifest.version
        );
        let clean_desc =
            sanitize_for_global(&record.manifest.description, None, &[]).sanitized_text;
        let clean_body =
            sanitize_for_global(&truncate_chars(&record.instructions_md, 1500), None, &[])
                .sanitized_text;

        let sanitized_summary = format!(
            "{clean_desc} [modo={}, veredicto={}, riesgo={}/100]",
            record.manifest.execution_mode,
            record.scan_report.verdict,
            record.scan_report.risk_score
        );

        let (mut recommended_action, confidence, _decision_id) = system1.triage_inbox_proposal(
            InboxProposalKind::CandidateSkill,
            &title,
            &sanitized_summary,
        )?;

        if record.scan_report.verdict == SkillScanVerdict::Block {
            recommended_action = "reject".to_string();
        }

        let proposal = InboxProposal {
            id: Uuid::new_v4().to_string(),
            kind: InboxProposalKind::CandidateSkill,
            project_id: None,
            source_node_id: Some(source_tag),
            title,
            sanitized_summary,
            sanitized_body: clean_body,
            rationale: format!(
                "Auditoría estática inicial: veredicto={}, risk_score={}, hallazgos={}",
                record.scan_report.verdict,
                record.scan_report.risk_score,
                record.scan_report.findings.len()
            ),
            recommended_action,
            confidence,
            status: InboxProposalStatus::Pending,
            created_at: Utc::now(),
            decided_at: None,
        };

        graph.store().insert_proposal(&proposal)?;
        Ok(Some(proposal.id))
    }

    fn upsert_record(&self, record: &SkillRecord) -> Result<()> {
        let manifest_json = serde_json::to_string(&record.manifest).map_err(storage_serde_err)?;
        let scan_report_json =
            serde_json::to_string(&record.scan_report).map_err(storage_serde_err)?;
        let status_str = record.status.to_string();
        let install_dir = record.install_dir.to_string_lossy().into_owned();
        let installed_at = record.installed_at.to_rfc3339();
        let updated_at = record.updated_at.to_rfc3339();

        self.with_conn(|conn| {
            conn.execute(
                "INSERT INTO skills (
                     name, version, sha256, status, manifest_json, instructions_md,
                     scan_report_json, install_dir, installed_at, updated_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
                 ON CONFLICT(name) DO UPDATE SET
                     version = excluded.version,
                     sha256 = excluded.sha256,
                     status = excluded.status,
                     manifest_json = excluded.manifest_json,
                     instructions_md = excluded.instructions_md,
                     scan_report_json = excluded.scan_report_json,
                     install_dir = excluded.install_dir,
                     updated_at = excluded.updated_at",
                params![
                    record.manifest.name,
                    record.manifest.version,
                    record.sha256,
                    status_str,
                    manifest_json,
                    record.instructions_md,
                    scan_report_json,
                    install_dir,
                    installed_at,
                    updated_at,
                ],
            )
            .map_err(storage_err)?;
            Ok(())
        })
    }
}

#[async_trait]
impl SkillRegistry for LocalSkillRegistry {
    async fn list_skills(&self) -> Result<Vec<SkillDescriptor>> {
        let records = self.list_records(None)?;
        Ok(records
            .into_iter()
            .map(|r| SkillDescriptor {
                name: r.manifest.name,
                version: r.manifest.version,
                sha256: r.sha256,
                status: r.status,
                source_url: r.manifest.source_url,
            })
            .collect())
    }
}

fn row_to_record(row: &Row<'_>) -> Result<SkillRecord> {
    let manifest_json: String = row.get(0).map_err(storage_err)?;
    let instructions_md: String = row.get(1).map_err(storage_err)?;
    let sha256: String = row.get(2).map_err(storage_err)?;
    let status_raw: String = row.get(3).map_err(storage_err)?;
    let scan_report_json: String = row.get(4).map_err(storage_err)?;
    let install_dir_raw: String = row.get(5).map_err(storage_err)?;
    let installed_at_raw: String = row.get(6).map_err(storage_err)?;
    let updated_at_raw: String = row.get(7).map_err(storage_err)?;

    let manifest: SkillManifest =
        serde_json::from_str(&manifest_json).map_err(storage_serde_err)?;
    let status = SkillStatus::from_str(&status_raw)?;
    let scan_report: SkillScanReport =
        serde_json::from_str(&scan_report_json).map_err(storage_serde_err)?;
    let installed_at = parse_rfc3339(&installed_at_raw)?;
    let updated_at = parse_rfc3339(&updated_at_raw)?;

    Ok(SkillRecord {
        manifest,
        instructions_md,
        sha256,
        status,
        scan_report,
        install_dir: PathBuf::from(install_dir_raw),
        installed_at,
        updated_at,
    })
}

fn parse_rfc3339(raw: &str) -> Result<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(raw)
        .map(|dt| dt.with_timezone(&Utc))
        .map_err(|e| CorvusError::Storage(format!("Fecha RFC3339 inválida '{raw}': {e}")))
}

fn combine_sandbox_output(stdout: &str, stderr: &str) -> String {
    match (stdout.trim().is_empty(), stderr.trim().is_empty()) {
        (false, true) => stdout.to_string(),
        (true, false) => stderr.to_string(),
        (true, true) => String::new(),
        (false, false) => format!("{stdout}\n{stderr}"),
    }
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    let mut out = String::new();
    for (idx, ch) in text.chars().enumerate() {
        if idx >= max_chars {
            out.push_str("...");
            break;
        }
        out.push(ch);
    }
    out
}

fn storage_err(err: rusqlite::Error) -> CorvusError {
    CorvusError::Storage(format!("Error SQLite en LocalSkillRegistry: {err}"))
}

fn storage_serde_err(err: serde_json::Error) -> CorvusError {
    CorvusError::Storage(format!("Error JSON en LocalSkillRegistry: {err}"))
}
