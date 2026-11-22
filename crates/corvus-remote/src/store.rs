//! Almacén SQLite en modo WAL para identidad del servidor, emparejamiento, dispositivos y alertas E2EE.

use std::fmt::Write as _;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use chacha20poly1305::{Nonce, aead::Generate};
use chrono::{DateTime, Utc};
use corvus_core::{
    CorvusError, EncryptedEnvelope, PairedDeviceInfo, RemoteAlert, RemoteAlertSeverity,
    RemoteCommand, RemotePairingTicket, RemoteReply, RemoteStatus, Result,
};
use rusqlite::{Connection, OptionalExtension, Row, TransactionBehavior, params};
use uuid::Uuid;
use zeroize::{Zeroize, Zeroizing};

use crate::crypto::{
    IdentityKeypair, decode_base64, decrypt_envelope, encode_base64, encrypt_envelope,
    parse_pubkey_b64,
};

const MAX_PAIRING_TTL_SECS: u64 = 365 * 24 * 3600;

/// Gestor persistente del subsistema remoto E2EE (`X25519` + SQLite WAL).
#[derive(Debug, Clone)]
pub struct RemoteManager {
    conn: Arc<Mutex<Connection>>,
    identity: IdentityKeypair,
}

impl RemoteManager {
    /// Abre o inicializa la base de datos SQLite en disco aplicando permisos `0o600` en Unix.
    pub fn open(db_path: &Path) -> Result<Self> {
        if let Some(parent) = db_path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }

        let mut conn = Connection::open(db_path).map_err(|e| {
            CorvusError::Storage(format!(
                "No se pudo abrir la base de datos remota '{}': {e}",
                db_path.display()
            ))
        })?;

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let perms = std::fs::Permissions::from_mode(0o600);
            std::fs::set_permissions(db_path, perms)?;
        }

        Self::from_connection(&mut conn).map(|identity| Self {
            conn: Arc::new(Mutex::new(conn)),
            identity,
        })
    }

    /// Abre un gestor remoto efímero sobre SQLite en memoria RAM (ideal para pruebas).
    pub fn open_in_memory() -> Result<Self> {
        let mut conn = Connection::open_in_memory().map_err(|e| {
            CorvusError::Storage(format!(
                "No se pudo abrir la base de datos remota en memoria: {e}"
            ))
        })?;

        Self::from_connection(&mut conn).map(|identity| Self {
            conn: Arc::new(Mutex::new(conn)),
            identity,
        })
    }

    /// Devuelve una referencia al par de claves `X25519` del servidor.
    #[must_use]
    pub fn identity(&self) -> &IdentityKeypair {
        &self.identity
    }

    fn from_connection(conn: &mut Connection) -> Result<IdentityKeypair> {
        conn.busy_timeout(Duration::from_secs(5)).map_err(|e| {
            CorvusError::Storage(format!(
                "Error configurando busy_timeout en RemoteManager: {e}"
            ))
        })?;

        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA foreign_keys = ON;

             CREATE TABLE IF NOT EXISTS server_identity (
                 id INTEGER PRIMARY KEY CHECK (id = 1),
                 secret_b64 TEXT NOT NULL,
                 created_at TEXT NOT NULL
             );

             CREATE TABLE IF NOT EXISTS pairing_codes (
                 code TEXT PRIMARY KEY,
                 expires_at TEXT NOT NULL,
                 used INTEGER NOT NULL DEFAULT 0
             );

             CREATE TABLE IF NOT EXISTS paired_devices (
                 device_id TEXT PRIMARY KEY,
                 name TEXT NOT NULL,
                 public_key_b64 TEXT NOT NULL,
                 paired_at TEXT NOT NULL,
                 last_seq INTEGER NOT NULL DEFAULT 0,
                 revoked INTEGER NOT NULL DEFAULT 0
             );

             CREATE TABLE IF NOT EXISTS remote_alerts (
                 id TEXT PRIMARY KEY,
                 severity TEXT NOT NULL,
                 title TEXT NOT NULL,
                 summary TEXT NOT NULL,
                 proposal_id TEXT,
                 created_at TEXT NOT NULL
             );",
        )
        .map_err(|e| {
            CorvusError::Storage(format!(
                "Error inicializando esquema SQLite de RemoteManager: {e}"
            ))
        })?;

        load_or_create_server_identity(conn)
    }

    fn lock_conn(&self) -> Result<MutexGuard<'_, Connection>> {
        self.conn
            .lock()
            .map_err(|_| CorvusError::Storage("Mutex de RemoteManager envenenado".to_string()))
    }

    /// Devuelve el estado agregado del subsistema remoto E2EE y el gateway opcional.
    pub fn status(&self, gateway_bind: Option<String>) -> Result<RemoteStatus> {
        let conn = self.lock_conn()?;
        let paired_devices = query_count(&conn, "SELECT COUNT(*) FROM paired_devices")?;
        let active_devices = query_count(
            &conn,
            "SELECT COUNT(*) FROM paired_devices WHERE revoked = 0",
        )?;
        let pending_alerts = query_count(&conn, "SELECT COUNT(*) FROM remote_alerts")?;

        Ok(RemoteStatus {
            server_pubkey_b64: self.identity.public_key_b64(),
            fingerprint_sha256: self.identity.fingerprint_sha256(),
            gateway_bind,
            paired_devices,
            active_devices,
            pending_alerts,
        })
    }

    /// Genera un ticket temporal de emparejamiento de un solo uso con código CSPRNG de 16 caracteres.
    pub fn start_pairing(&self, ttl_secs: u64) -> Result<RemotePairingTicket> {
        let pairing_code = generate_pairing_code();
        let bounded_ttl = i64::try_from(ttl_secs.min(MAX_PAIRING_TTL_SECS))
            .unwrap_or(MAX_PAIRING_TTL_SECS as i64);
        let expires_at = Utc::now() + chrono::Duration::seconds(bounded_ttl);

        let conn = self.lock_conn()?;
        conn.execute(
            "INSERT INTO pairing_codes (code, expires_at, used) VALUES (?1, ?2, 0)",
            params![pairing_code, expires_at.to_rfc3339()],
        )
        .map_err(storage_err)?;

        let server_pubkey_b64 = self.identity.public_key_b64();
        let fingerprint_sha256 = self.identity.fingerprint_sha256();
        let pairing_uri = format!(
            "corvus-pair://v1?code={pairing_code}&pub={server_pubkey_b64}&fp={fingerprint_sha256}"
        );

        Ok(RemotePairingTicket {
            pairing_code,
            server_pubkey_b64,
            fingerprint_sha256,
            pairing_uri,
            expires_at,
        })
    }

    /// Valida un código de emparejamiento vigente de un solo uso y registra el dispositivo móvil.
    pub fn complete_pairing(
        &self,
        pairing_code: &str,
        device_name: &str,
        device_pubkey_b64: &str,
    ) -> Result<PairedDeviceInfo> {
        let code = pairing_code.trim();
        if code.is_empty() {
            return Err(CorvusError::PolicyDenied(
                "código de emparejamiento vacío".to_string(),
            ));
        }

        let name = device_name.trim();
        if name.is_empty() {
            return Err(CorvusError::Config(
                "el nombre del dispositivo remoto no puede estar vacío".to_string(),
            ));
        }

        let pubkey_bytes = parse_pubkey_b64(device_pubkey_b64.trim())?;
        let canonical_pubkey_b64 = encode_base64(&pubkey_bytes);

        let mut conn = self.lock_conn()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(storage_err)?;

        let row: Option<(String, i64)> = tx
            .query_row(
                "SELECT expires_at, used FROM pairing_codes WHERE code = ?1",
                params![code],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(storage_err)?;

        let Some((expires_at_raw, used)) = row else {
            return Err(CorvusError::PolicyDenied(
                "código de emparejamiento inválido o desconocido".to_string(),
            ));
        };

        if used != 0 {
            return Err(CorvusError::PolicyDenied(
                "código de emparejamiento ya utilizado".to_string(),
            ));
        }

        let expires_at = parse_rfc3339(&expires_at_raw)?;
        if expires_at <= Utc::now() {
            return Err(CorvusError::PolicyDenied(
                "código de emparejamiento expirado".to_string(),
            ));
        }

        let updated = tx
            .execute(
                "UPDATE pairing_codes SET used = 1 WHERE code = ?1 AND used = 0",
                params![code],
            )
            .map_err(storage_err)?;
        if updated != 1 {
            return Err(CorvusError::PolicyDenied(
                "código de emparejamiento ya consumido".to_string(),
            ));
        }

        let device_id = format!("dev-{}", Uuid::new_v4().simple());
        let paired_at = Utc::now();
        tx.execute(
            "INSERT INTO paired_devices (device_id, name, public_key_b64, paired_at, last_seq, revoked)
             VALUES (?1, ?2, ?3, ?4, 0, 0)",
            params![
                device_id,
                name,
                canonical_pubkey_b64,
                paired_at.to_rfc3339()
            ],
        )
        .map_err(storage_err)?;

        tx.commit().map_err(storage_err)?;

        Ok(PairedDeviceInfo {
            device_id,
            name: name.to_string(),
            public_key_b64: canonical_pubkey_b64,
            paired_at,
            last_seq: 0,
            revoked: false,
        })
    }

    /// Lista todos los dispositivos emparejados ordenados cronológicamente.
    pub fn list_devices(&self) -> Result<Vec<PairedDeviceInfo>> {
        let conn = self.lock_conn()?;
        let mut stmt = conn
            .prepare(
                "SELECT device_id, name, public_key_b64, paired_at, last_seq, revoked
                 FROM paired_devices
                 ORDER BY paired_at ASC, device_id ASC",
            )
            .map_err(storage_err)?;
        let rows = stmt
            .query_map([], map_paired_device_row)
            .map_err(storage_err)?;
        let mut devices = Vec::new();
        for row in rows {
            devices.push(row.map_err(storage_err)?);
        }
        Ok(devices)
    }

    /// Obtiene un dispositivo emparejado por su identificador, si existe.
    pub fn get_device(&self, device_id: &str) -> Result<Option<PairedDeviceInfo>> {
        let conn = self.lock_conn()?;
        query_device_by_id(&conn, device_id)
    }

    /// Revoca un dispositivo remoto existente; devuelve `NotFound` si no existe.
    pub fn revoke_device(&self, device_id: &str) -> Result<()> {
        let conn = self.lock_conn()?;
        let updated = conn
            .execute(
                "UPDATE paired_devices SET revoked = 1 WHERE device_id = ?1",
                params![device_id],
            )
            .map_err(storage_err)?;
        if updated == 0 {
            return Err(CorvusError::NotFound(format!(
                "dispositivo remoto '{device_id}' no encontrado"
            )));
        }
        Ok(())
    }

    /// Registra una alerta sanitizada para consulta cifrada desde dispositivos móviles emparejados.
    pub fn record_alert(
        &self,
        severity: RemoteAlertSeverity,
        title: String,
        summary: String,
        proposal_id: Option<String>,
    ) -> Result<RemoteAlert> {
        let id = format!("alert-{}", Uuid::new_v4().simple());
        let created_at = Utc::now();

        let conn = self.lock_conn()?;
        conn.execute(
            "INSERT INTO remote_alerts (id, severity, title, summary, proposal_id, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                id,
                severity.to_string(),
                title,
                summary,
                proposal_id,
                created_at.to_rfc3339(),
            ],
        )
        .map_err(storage_err)?;

        Ok(RemoteAlert {
            id,
            severity,
            title,
            summary,
            proposal_id,
            created_at,
        })
    }

    /// Lista las alertas sanitizadas registradas, de la más reciente a la más antigua.
    pub fn list_alerts(&self) -> Result<Vec<RemoteAlert>> {
        let conn = self.lock_conn()?;
        let mut stmt = conn
            .prepare(
                "SELECT id, severity, title, summary, proposal_id, created_at
                 FROM remote_alerts
                 ORDER BY created_at DESC, rowid DESC",
            )
            .map_err(storage_err)?;
        let rows = stmt.query_map([], map_alert_row).map_err(storage_err)?;
        let mut alerts = Vec::new();
        for row in rows {
            alerts.push(row.map_err(storage_err)?);
        }
        Ok(alerts)
    }

    /// Autentica el dispositivo, aplica control anti-replay (`seq > last_seq`), descifra y deserializa el comando.
    pub fn decrypt_and_verify_command(
        &self,
        env: &EncryptedEnvelope,
    ) -> Result<(PairedDeviceInfo, RemoteCommand)> {
        let conn = self.lock_conn()?;
        let mut device = query_device_by_id(&conn, &env.device_id)?.ok_or_else(|| {
            CorvusError::PolicyDenied(format!(
                "dispositivo remoto '{}' no emparejado",
                env.device_id
            ))
        })?;

        if device.revoked {
            return Err(CorvusError::PolicyDenied(format!(
                "dispositivo remoto '{}' revocado",
                device.device_id
            )));
        }

        if env.seq == 0 || env.seq <= device.last_seq {
            return Err(CorvusError::PolicyDenied(
                "Secuencia inválida o repetida (anti-replay)".to_string(),
            ));
        }

        let seq_i64 = i64::try_from(env.seq).map_err(|_| {
            CorvusError::PolicyDenied("Número de secuencia fuera de rango permitido".to_string())
        })?;

        let plaintext = decrypt_envelope(&self.identity, &device.public_key_b64, env)?;
        let cmd: RemoteCommand = serde_json::from_slice(&plaintext)
            .map_err(|e| CorvusError::Config(format!("comando remoto JSON inválido: {e}")))?;

        conn.execute(
            "UPDATE paired_devices SET last_seq = ?1 WHERE device_id = ?2",
            params![seq_i64, device.device_id],
        )
        .map_err(storage_err)?;
        device.last_seq = env.seq;

        Ok((device, cmd))
    }

    /// Serializa y cifra una respuesta [`RemoteReply`] dirigida al dispositivo autenticado.
    pub fn encrypt_reply(
        &self,
        device: &PairedDeviceInfo,
        seq: u64,
        reply: &RemoteReply,
    ) -> Result<EncryptedEnvelope> {
        let payload = serde_json::to_vec(reply)
            .map_err(|e| CorvusError::Config(format!("error serializando RemoteReply: {e}")))?;
        encrypt_envelope(
            &self.identity,
            &device.public_key_b64,
            &device.device_id,
            seq,
            &payload,
        )
    }
}

fn load_or_create_server_identity(conn: &mut Connection) -> Result<IdentityKeypair> {
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(storage_err)?;

    let existing: Option<String> = tx
        .query_row(
            "SELECT secret_b64 FROM server_identity WHERE id = 1",
            [],
            |row| row.get(0),
        )
        .optional()
        .map_err(storage_err)?;

    let identity = if let Some(secret_b64) = existing {
        let mut decoded = decode_base64(&secret_b64)?;
        if decoded.len() != 32 {
            let len = decoded.len();
            decoded.zeroize();
            return Err(CorvusError::Storage(format!(
                "Clave privada server_identity corrupta en SQLite (longitud {len})"
            )));
        }
        let mut secret_bytes = [0u8; 32];
        secret_bytes.copy_from_slice(&decoded);
        decoded.zeroize();
        let pair = IdentityKeypair::from_secret_bytes(secret_bytes);
        secret_bytes.zeroize();
        pair
    } else {
        let pair = IdentityKeypair::generate();
        let mut secret_bytes = pair.secret_bytes();
        let secret_b64 = Zeroizing::new(encode_base64(&secret_bytes));
        secret_bytes.zeroize();

        tx.execute(
            "INSERT INTO server_identity (id, secret_b64, created_at) VALUES (1, ?1, ?2)",
            params![secret_b64.as_str(), Utc::now().to_rfc3339()],
        )
        .map_err(storage_err)?;
        pair
    };

    tx.commit().map_err(storage_err)?;
    Ok(identity)
}

fn generate_pairing_code() -> String {
    let nonce = Nonce::generate();
    let mut code = String::with_capacity(16);
    for byte in &nonce.as_slice()[..8] {
        let _ = write!(code, "{byte:02X}");
    }
    code
}

fn query_device_by_id(conn: &Connection, device_id: &str) -> Result<Option<PairedDeviceInfo>> {
    conn.query_row(
        "SELECT device_id, name, public_key_b64, paired_at, last_seq, revoked
         FROM paired_devices
         WHERE device_id = ?1",
        params![device_id],
        map_paired_device_row,
    )
    .optional()
    .map_err(storage_err)
}

fn map_paired_device_row(row: &Row<'_>) -> rusqlite::Result<PairedDeviceInfo> {
    let device_id: String = row.get(0)?;
    let name: String = row.get(1)?;
    let public_key_b64: String = row.get(2)?;
    let paired_at_raw: String = row.get(3)?;
    let last_seq_i64: i64 = row.get(4)?;
    let revoked_int: i64 = row.get(5)?;

    let paired_at = DateTime::parse_from_rfc3339(&paired_at_raw)
        .map(|dt| dt.with_timezone(&Utc))
        .map_err(|e| {
            rusqlite::Error::FromSqlConversionFailure(3, rusqlite::types::Type::Text, Box::new(e))
        })?;
    let last_seq = u64::try_from(last_seq_i64).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(4, rusqlite::types::Type::Integer, Box::new(e))
    })?;

    Ok(PairedDeviceInfo {
        device_id,
        name,
        public_key_b64,
        paired_at,
        last_seq,
        revoked: revoked_int != 0,
    })
}

fn map_alert_row(row: &Row<'_>) -> rusqlite::Result<RemoteAlert> {
    let id: String = row.get(0)?;
    let severity_raw: String = row.get(1)?;
    let title: String = row.get(2)?;
    let summary: String = row.get(3)?;
    let proposal_id: Option<String> = row.get(4)?;
    let created_at_raw: String = row.get(5)?;

    let severity = match severity_raw.as_str() {
        "info" => RemoteAlertSeverity::Info,
        "warning" => RemoteAlertSeverity::Warning,
        "critical" => RemoteAlertSeverity::Critical,
        _ => {
            return Err(rusqlite::Error::FromSqlConversionFailure(
                1,
                rusqlite::types::Type::Text,
                format!("severidad desconocida '{severity_raw}'").into(),
            ));
        }
    };

    let created_at = DateTime::parse_from_rfc3339(&created_at_raw)
        .map(|dt| dt.with_timezone(&Utc))
        .map_err(|e| {
            rusqlite::Error::FromSqlConversionFailure(5, rusqlite::types::Type::Text, Box::new(e))
        })?;

    Ok(RemoteAlert {
        id,
        severity,
        title,
        summary,
        proposal_id,
        created_at,
    })
}

fn query_count(conn: &Connection, sql: &str) -> Result<usize> {
    let count: i64 = conn
        .query_row(sql, [], |row| row.get(0))
        .map_err(storage_err)?;
    Ok(usize::try_from(count).unwrap_or(0))
}

fn parse_rfc3339(raw: &str) -> Result<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(raw)
        .map(|dt| dt.with_timezone(&Utc))
        .map_err(|e| CorvusError::Storage(format!("Marca temporal RFC3339 inválida '{raw}': {e}")))
}

fn storage_err(err: rusqlite::Error) -> CorvusError {
    CorvusError::Storage(format!("Error SQLite en RemoteManager: {err}"))
}
