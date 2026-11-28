//! Gateway HTTP E2EE (`POST /v1/e2ee/command`) y despacho autenticado de comandos remotos.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use corvus_core::{
    CorvusError, EncryptedEnvelope, RemoteCommand, RemoteInboxItem, RemoteReply, Result,
};
use serde::Serialize;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, ToSocketAddrs};
use tokio::sync::watch;
use tokio::task::JoinHandle;

use crate::store::RemoteManager;

const COMMAND_PATH: &str = "/v1/e2ee/command";
const MAX_HEADER_BYTES: usize = 16 * 1024;
const MAX_BODY_BYTES: usize = 256 * 1024;
const IO_TIMEOUT: Duration = Duration::from_secs(10);

/// Puerto de integración asíncrono entre el gateway remoto E2EE y el runtime local (Inbox).
#[async_trait]
pub trait RemoteActionHandler: Send + Sync {
    /// Lista propuestas sanitizadas pendientes de aprobación en el Inbox.
    async fn list_pending_inbox(&self) -> Result<Vec<RemoteInboxItem>>;

    /// Aprueba o rechaza una propuesta del Inbox; devuelve `(proposal_id, approved, status_str)`.
    async fn decide_inbox(
        &self,
        device_id: &str,
        proposal_id: String,
        approve: bool,
        note: Option<String>,
    ) -> Result<(String, bool, String)>;
}

/// Verifica, descifra, despacha y vuelve a cifrar un sobre [`EncryptedEnvelope`] E2EE.
pub async fn process_encrypted_envelope(
    manager: &RemoteManager,
    handler: &dyn RemoteActionHandler,
    env: &EncryptedEnvelope,
) -> Result<EncryptedEnvelope> {
    let (device, cmd) = manager.decrypt_and_verify_command(env)?;

    let reply = match cmd {
        RemoteCommand::Ping => RemoteReply::Pong {
            server_version: env!("CARGO_PKG_VERSION").to_string(),
        },
        RemoteCommand::ListPendingInbox => match handler.list_pending_inbox().await {
            Ok(items) => RemoteReply::PendingInbox(items),
            Err(err) => error_to_remote_reply(&err),
        },
        RemoteCommand::DecideInbox {
            proposal_id,
            approve,
            note,
        } => match handler
            .decide_inbox(&device.device_id, proposal_id, approve, note)
            .await
        {
            Ok((proposal_id, approved, status)) => RemoteReply::InboxDecided {
                proposal_id,
                approved,
                status,
            },
            Err(err) => error_to_remote_reply(&err),
        },
        RemoteCommand::ListAlerts => match manager.list_alerts() {
            Ok(alerts) => RemoteReply::Alerts(alerts),
            Err(err) => error_to_remote_reply(&err),
        },
    };

    manager.encrypt_reply(&device, env.seq, &reply)
}

fn error_to_remote_reply(err: &CorvusError) -> RemoteReply {
    let code = match err {
        CorvusError::NotFound(_) => "not_found",
        CorvusError::PolicyDenied(_) => "policy_denied",
        CorvusError::Config(_) => "invalid_request",
        CorvusError::Storage(_) => "storage_error",
        CorvusError::CircuitBreakerTripped(_) => "circuit_breaker_tripped",
        CorvusError::Git(_) => "git_error",
        CorvusError::Sandbox(_) => "sandbox_error",
        CorvusError::Llm(_) => "llm_error",
        CorvusError::Ipc(_) => "ipc_error",
        CorvusError::Io(_) => "io_error",
    };

    RemoteReply::Error {
        code: code.to_string(),
        message: err.to_string(),
    }
}

/// Manejador de ciclo de vida de un [`RemoteGateway`] HTTP E2EE en ejecución.
#[derive(Debug)]
pub struct RemoteGatewayHandle {
    addr: SocketAddr,
    shutdown_tx: Option<watch::Sender<bool>>,
    accept_task: Option<JoinHandle<()>>,
}

impl RemoteGatewayHandle {
    /// Dirección local en la que escucha el gateway HTTP E2EE.
    #[must_use]
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// Detiene el listener del gateway de forma ordenada y espera el fin de su tarea.
    pub async fn shutdown(mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(true);
        }
        if let Some(task) = self.accept_task.take() {
            let _ = task.await;
        }
    }
}

impl Drop for RemoteGatewayHandle {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(true);
        }
        if let Some(task) = self.accept_task.take() {
            task.abort();
        }
    }
}

/// Servidor HTTP/1.1 minimalista para aceptar comandos cifrados E2EE en `POST /v1/e2ee/command`.
pub struct RemoteGateway;

impl RemoteGateway {
    /// Inicia el gateway HTTP en `bind_addr` despachando sobres E2EE sobre `manager` y `handler`.
    pub async fn start(
        bind_addr: impl ToSocketAddrs,
        manager: Arc<RemoteManager>,
        handler: Arc<dyn RemoteActionHandler>,
    ) -> Result<RemoteGatewayHandle> {
        let listener = TcpListener::bind(bind_addr).await?;
        let addr = listener.local_addr()?;
        let (shutdown_tx, mut shutdown_rx) = watch::channel(false);

        let accept_task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    changed = shutdown_rx.changed() => {
                        if changed.is_err() || *shutdown_rx.borrow() {
                            break;
                        }
                    }
                    accepted = listener.accept() => {
                        match accepted {
                            Ok((stream, _peer)) => {
                                let manager = Arc::clone(&manager);
                                let handler = Arc::clone(&handler);
                                tokio::spawn(async move {
                                    if let Err(err) = handle_connection(stream, &manager, handler.as_ref()).await {
                                        tracing::debug!(error = %err, "conexión del RemoteGateway finalizada con error");
                                    }
                                });
                            }
                            Err(err) => {
                                tracing::warn!(error = %err, "error aceptando conexión en RemoteGateway");
                            }
                        }
                    }
                }
            }
        });

        Ok(RemoteGatewayHandle {
            addr,
            shutdown_tx: Some(shutdown_tx),
            accept_task: Some(accept_task),
        })
    }
}

#[derive(Debug, Serialize)]
struct HttpErrorBody<'a> {
    error: &'a str,
    message: String,
}

enum HttpReject {
    ClosedEmpty,
    BadRequest(String),
    NotFound,
    MethodNotAllowed,
    PayloadTooLarge,
    HeaderTooLarge,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Framing {
    ContentLength(usize),
    Chunked,
    Empty,
}

async fn handle_connection(
    mut stream: TcpStream,
    manager: &RemoteManager,
    handler: &dyn RemoteActionHandler,
) -> Result<()> {
    let body = match read_e2ee_request(&mut stream).await {
        Ok(body) => body,
        Err(HttpReject::ClosedEmpty) => return Ok(()),
        Err(HttpReject::NotFound) => {
            return send_error_json(
                &mut stream,
                404,
                "Not Found",
                None,
                "not_found",
                "Ruta no encontrada",
            )
            .await;
        }
        Err(HttpReject::MethodNotAllowed) => {
            return send_error_json(
                &mut stream,
                405,
                "Method Not Allowed",
                Some("Allow: POST\r\n"),
                "method_not_allowed",
                "Solo se admite POST /v1/e2ee/command",
            )
            .await;
        }
        Err(HttpReject::PayloadTooLarge) => {
            return send_error_json(
                &mut stream,
                413,
                "Payload Too Large",
                None,
                "payload_too_large",
                "El cuerpo supera el límite de 256 KiB",
            )
            .await;
        }
        Err(HttpReject::HeaderTooLarge) => {
            return send_error_json(
                &mut stream,
                431,
                "Request Header Fields Too Large",
                None,
                "headers_too_large",
                "Las cabeceras HTTP superan el límite permitido",
            )
            .await;
        }
        Err(HttpReject::BadRequest(msg)) => {
            return send_error_json(&mut stream, 400, "Bad Request", None, "bad_request", &msg)
                .await;
        }
    };

    let env: EncryptedEnvelope = match serde_json::from_slice(&body) {
        Ok(env) => env,
        Err(err) => {
            return send_error_json(
                &mut stream,
                400,
                "Bad Request",
                None,
                "invalid_json",
                &format!("Sobre JSON inválido: {err}"),
            )
            .await;
        }
    };

    match process_encrypted_envelope(manager, handler, &env).await {
        Ok(reply_env) => {
            let json = serde_json::to_vec(&reply_env)
                .map_err(|e| CorvusError::Config(format!("error serializando respuesta: {e}")))?;
            send_http_response(&mut stream, 200, "OK", None, &json).await
        }
        Err(CorvusError::PolicyDenied(msg)) => {
            send_error_json(&mut stream, 403, "Forbidden", None, "forbidden", &msg).await
        }
        Err(CorvusError::Config(msg)) => {
            send_error_json(&mut stream, 400, "Bad Request", None, "bad_request", &msg).await
        }
        Err(err) => {
            tracing::warn!(error = %err, "Error interno en RemoteGateway");
            send_error_json(
                &mut stream,
                500,
                "Internal Server Error",
                None,
                "internal_error",
                "Error interno del servidor",
            )
            .await
        }
    }
}

async fn read_e2ee_request(stream: &mut TcpStream) -> std::result::Result<Vec<u8>, HttpReject> {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];

    let header_end = loop {
        if let Some(pos) = find_header_end(&buf) {
            break pos;
        }
        if buf.len() >= MAX_HEADER_BYTES {
            return Err(HttpReject::HeaderTooLarge);
        }

        let n = read_with_timeout(stream, &mut tmp).await?;
        if n == 0 {
            if buf.is_empty() {
                return Err(HttpReject::ClosedEmpty);
            }
            return Err(HttpReject::BadRequest(
                "Conexión cerrada antes de completar las cabeceras HTTP".to_string(),
            ));
        }
        buf.extend_from_slice(&tmp[..n]);
        if buf.len() > MAX_HEADER_BYTES && find_header_end(&buf).is_none() {
            return Err(HttpReject::HeaderTooLarge);
        }
    };

    let head_str = std::str::from_utf8(&buf[..header_end])
        .map_err(|_| HttpReject::BadRequest("Cabeceras HTTP no válidas en UTF-8".to_string()))?;

    let mut lines = head_str.split("\r\n");
    let request_line = lines
        .next()
        .ok_or_else(|| HttpReject::BadRequest("Petición HTTP vacía".to_string()))?;

    let mut req_parts = request_line.split_whitespace();
    let method = req_parts
        .next()
        .ok_or_else(|| HttpReject::BadRequest("Falta el método HTTP".to_string()))?;
    let target = req_parts
        .next()
        .ok_or_else(|| HttpReject::BadRequest("Falta la ruta HTTP".to_string()))?;
    let version = req_parts
        .next()
        .ok_or_else(|| HttpReject::BadRequest("Falta la versión HTTP".to_string()))?;
    if req_parts.next().is_some() || !version.starts_with("HTTP/1.") {
        return Err(HttpReject::BadRequest(
            "Línea de petición HTTP/1.x malformada".to_string(),
        ));
    }

    let path = target.split('?').next().unwrap_or(target);
    if path != COMMAND_PATH {
        return Err(HttpReject::NotFound);
    }
    if method != "POST" {
        return Err(HttpReject::MethodNotAllowed);
    }

    let (framing, expect_continue) = parse_headers(lines)?;
    if expect_continue {
        let _ = tokio::time::timeout(
            IO_TIMEOUT,
            stream.write_all(b"HTTP/1.1 100 Continue\r\n\r\n"),
        )
        .await;
    }

    let remaining = buf.split_off(header_end + 4);
    match framing {
        Framing::Empty => Ok(remaining),
        Framing::ContentLength(expected_len) => {
            if expected_len > MAX_BODY_BYTES {
                return Err(HttpReject::PayloadTooLarge);
            }
            read_exact_body(stream, remaining, expected_len).await
        }
        Framing::Chunked => read_chunked_body(stream, remaining).await,
    }
}

fn parse_headers<'a>(
    lines: impl Iterator<Item = &'a str>,
) -> std::result::Result<(Framing, bool), HttpReject> {
    let mut content_length: Option<usize> = None;
    let mut has_transfer_encoding = false;
    let mut is_chunked = false;
    let mut expect_continue = false;

    for line in lines {
        if line.is_empty() {
            continue;
        }
        let Some((name, value)) = line.split_once(':') else {
            return Err(HttpReject::BadRequest(
                "Cabecera HTTP sin separador ':'".to_string(),
            ));
        };
        let lower_name = name.trim().to_ascii_lowercase();
        let trimmed_value = value.trim();

        match lower_name.as_str() {
            "content-length" => {
                let parsed: usize = trimmed_value.parse().map_err(|_| {
                    HttpReject::BadRequest("Cabecera Content-Length inválida".to_string())
                })?;
                if let Some(prev) = content_length
                    && prev != parsed
                {
                    return Err(HttpReject::BadRequest(
                        "Cabeceras Content-Length contradictorias".to_string(),
                    ));
                }
                content_length = Some(parsed);
            }
            "transfer-encoding" => {
                has_transfer_encoding = true;
                if trimmed_value.to_ascii_lowercase().contains("chunked") {
                    is_chunked = true;
                }
            }
            "expect" if trimmed_value.eq_ignore_ascii_case("100-continue") => {
                expect_continue = true;
            }
            _ => {}
        }
    }

    if has_transfer_encoding && content_length.is_some() {
        return Err(HttpReject::BadRequest(
            "No se permiten simultáneamente Content-Length y Transfer-Encoding".to_string(),
        ));
    }

    if has_transfer_encoding && !is_chunked {
        return Err(HttpReject::BadRequest(
            "Codificación Transfer-Encoding no soportada".to_string(),
        ));
    }

    if is_chunked {
        Ok((Framing::Chunked, expect_continue))
    } else if let Some(len) = content_length {
        Ok((Framing::ContentLength(len), expect_continue))
    } else {
        Ok((Framing::Empty, expect_continue))
    }
}

async fn read_exact_body(
    stream: &mut TcpStream,
    mut body: Vec<u8>,
    expected_len: usize,
) -> std::result::Result<Vec<u8>, HttpReject> {
    if body.len() > MAX_BODY_BYTES {
        return Err(HttpReject::PayloadTooLarge);
    }

    let mut tmp = [0u8; 4096];
    while body.len() < expected_len {
        let n = read_with_timeout(stream, &mut tmp).await?;
        if n == 0 {
            return Err(HttpReject::BadRequest(
                "Cuerpo HTTP truncado antes de alcanzar Content-Length".to_string(),
            ));
        }
        body.extend_from_slice(&tmp[..n]);
        if body.len() > MAX_BODY_BYTES {
            return Err(HttpReject::PayloadTooLarge);
        }
    }
    body.truncate(expected_len);
    Ok(body)
}

async fn read_chunked_body(
    stream: &mut TcpStream,
    mut raw: Vec<u8>,
) -> std::result::Result<Vec<u8>, HttpReject> {
    let mut decoded = Vec::new();
    let mut tmp = [0u8; 4096];
    let mut cursor = 0usize;

    loop {
        let line_end = loop {
            if let Some(rel) = raw[cursor..].windows(2).position(|w| w == b"\r\n") {
                break cursor + rel;
            }
            if raw.len() - cursor > 1024 {
                return Err(HttpReject::BadRequest(
                    "Línea de tamaño chunked demasiado larga".to_string(),
                ));
            }
            let n = read_with_timeout(stream, &mut tmp).await?;
            if n == 0 {
                return Err(HttpReject::BadRequest(
                    "Cuerpo chunked truncado".to_string(),
                ));
            }
            raw.extend_from_slice(&tmp[..n]);
        };

        let size_line = std::str::from_utf8(&raw[cursor..line_end])
            .map_err(|_| HttpReject::BadRequest("Tamaño chunked no válido".to_string()))?;
        let hex_part = size_line.split(';').next().unwrap_or("").trim();
        let chunk_len = usize::from_str_radix(hex_part, 16).map_err(|_| {
            HttpReject::BadRequest("Tamaño chunked hexadecimal inválido".to_string())
        })?;
        cursor = line_end + 2;

        if chunk_len == 0 {
            break;
        }

        if decoded.len().saturating_add(chunk_len) > MAX_BODY_BYTES {
            return Err(HttpReject::PayloadTooLarge);
        }

        while raw.len() < cursor + chunk_len + 2 {
            let n = read_with_timeout(stream, &mut tmp).await?;
            if n == 0 {
                return Err(HttpReject::BadRequest(
                    "Datos chunked truncados".to_string(),
                ));
            }
            raw.extend_from_slice(&tmp[..n]);
        }

        decoded.extend_from_slice(&raw[cursor..cursor + chunk_len]);
        if &raw[cursor + chunk_len..cursor + chunk_len + 2] != b"\r\n" {
            return Err(HttpReject::BadRequest(
                "Delimitador CRLF ausente tras bloque chunked".to_string(),
            ));
        }
        cursor += chunk_len + 2;
    }

    Ok(decoded)
}

async fn read_with_timeout(
    stream: &mut TcpStream,
    buf: &mut [u8],
) -> std::result::Result<usize, HttpReject> {
    tokio::time::timeout(IO_TIMEOUT, stream.read(buf))
        .await
        .map_err(|_| HttpReject::BadRequest("Timeout leyendo petición HTTP".to_string()))?
        .map_err(|e| HttpReject::BadRequest(format!("Error leyendo socket HTTP: {e}")))
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|window| window == b"\r\n\r\n")
}

async fn send_error_json(
    stream: &mut TcpStream,
    status_code: u16,
    reason: &str,
    extra_headers: Option<&str>,
    code: &str,
    message: &str,
) -> Result<()> {
    let body = serde_json::to_vec(&HttpErrorBody {
        error: code,
        message: message.to_string(),
    })
    .map_err(|e| CorvusError::Config(format!("error serializando respuesta HTTP de error: {e}")))?;
    send_http_response(stream, status_code, reason, extra_headers, &body).await
}

async fn send_http_response(
    stream: &mut TcpStream,
    status_code: u16,
    reason: &str,
    extra_headers: Option<&str>,
    body: &[u8],
) -> Result<()> {
    let extra = extra_headers.unwrap_or("");
    let header = format!(
        "HTTP/1.1 {status_code} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n{extra}\r\n",
        body.len()
    );
    stream.write_all(header.as_bytes()).await?;
    stream.write_all(body).await?;
    stream.flush().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::{IdentityKeypair, encrypt_envelope};
    use corvus_core::RemoteCommand;

    struct NoopHandler;

    #[async_trait]
    impl RemoteActionHandler for NoopHandler {
        async fn list_pending_inbox(&self) -> Result<Vec<RemoteInboxItem>> {
            Ok(Vec::new())
        }

        async fn decide_inbox(
            &self,
            _device_id: &str,
            _proposal_id: String,
            _approve: bool,
            _note: Option<String>,
        ) -> Result<(String, bool, String)> {
            Ok((String::new(), false, String::new()))
        }
    }

    #[tokio::test]
    async fn gateway_rejects_conflicting_content_length_and_transfer_encoding() {
        let manager = Arc::new(RemoteManager::open_in_memory().expect("abre en memoria"));
        let gw = RemoteGateway::start("127.0.0.1:0", manager, Arc::new(NoopHandler))
            .await
            .unwrap();
        let addr = gw.addr();

        let mut stream = TcpStream::connect(addr).await.unwrap();
        let raw_req = format!(
            "POST /v1/e2ee/command HTTP/1.1\r\nHost: {addr}\r\nContent-Length: 2\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n2\r\n{{}}\r\n0\r\n\r\n"
        );
        stream.write_all(raw_req.as_bytes()).await.unwrap();
        stream.flush().await.unwrap();

        let mut resp = Vec::new();
        stream.read_to_end(&mut resp).await.unwrap();
        let text = String::from_utf8_lossy(&resp);
        assert!(
            text.starts_with("HTTP/1.1 400 Bad Request"),
            "debe devolver 400 Bad Request, obtuvo: {text}"
        );

        gw.shutdown().await;
    }

    #[tokio::test]
    async fn gateway_sanitizes_internal_500_error_details() {
        // Handler normal y manager en disco cerrado/alterado o sobre con error Storage/Io en decrypt:
        // forzamos un error Storage revocando no, sino pasando un manager cuya tabla SQLite falla al consultar:
        let tmp = tempfile::tempdir().unwrap();
        let db_path = tmp.path().join("remote.db");
        let manager = Arc::new(RemoteManager::open(&db_path).unwrap());
        let ticket = manager.start_pairing(300).unwrap();
        let mobile = IdentityKeypair::generate();
        let device = manager
            .complete_pairing(&ticket.pairing_code, "Phone", &mobile.public_key_b64())
            .unwrap();
        let env = encrypt_envelope(
            &mobile,
            &manager.identity().public_key_b64(),
            &device.device_id,
            1,
            &serde_json::to_vec(&RemoteCommand::Ping).unwrap(),
        )
        .unwrap();

        // Eliminamos la tabla paired_devices para provocar CorvusError::Storage (mapeado a 500).
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute("DROP TABLE paired_devices", []).unwrap();
        drop(conn);

        let gw = RemoteGateway::start("127.0.0.1:0", manager, Arc::new(NoopHandler))
            .await
            .unwrap();
        let addr = gw.addr();
        let body = serde_json::to_vec(&env).unwrap();

        let mut stream = TcpStream::connect(addr).await.unwrap();
        let head = format!(
            "POST /v1/e2ee/command HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        stream.write_all(head.as_bytes()).await.unwrap();
        stream.write_all(&body).await.unwrap();
        stream.flush().await.unwrap();

        let mut resp = Vec::new();
        stream.read_to_end(&mut resp).await.unwrap();
        let text = String::from_utf8_lossy(&resp);
        assert!(
            text.starts_with("HTTP/1.1 500 Internal Server Error"),
            "debe devolver 500, obtuvo: {text}"
        );
        assert!(text.contains("\"internal_error\""));
        assert!(!text.contains("paired_devices"));
        assert!(!text.contains("SQLite"));

        gw.shutdown().await;
    }
}
