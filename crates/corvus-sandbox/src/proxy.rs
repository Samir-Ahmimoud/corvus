//! Proxy HTTP de salida (*egress*) con lista blanca e inyección *secretless*.
//!
//! Actúa como único punto de salida para el tráfico HTTP/HTTPS permitido desde
//! el sandbox. Valida cada host destino contra la *allowlist* configurada,
//! registra cada intento en un `AuditLog` in-memory y resuelve placeholders de
//! [`SecretVault`] únicamente cuando el host destino está autorizado para ese
//! secreto.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use corvus_core::{CorvusError, Result};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{RwLock, watch};
use tokio::task::JoinHandle;
use zeroize::Zeroizing;

use crate::vault::{SecretVault, host_list_matches, strip_port};

const MAX_HEADER_BYTES: usize = 64 * 1024;
const MAX_BODY_BYTES: usize = 16 * 1024 * 1024;
const IO_TIMEOUT: Duration = Duration::from_secs(30);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const TRANSFER_TIMEOUT: Duration = Duration::from_secs(120);

/// Devuelve `true` si la dirección IP no es globalmente enrutable (loopback, RFC1918,
/// link-local `169.254.0.0/16`, CGNAT `100.64.0.0/10`, `0.0.0.0/8`, multicast/broadcast,
/// ULA/link-local/multicast IPv6 o direcciones IPv4 mapeadas en `::ffff:0:0/96`).
#[must_use]
pub fn is_non_global_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_non_global_ipv4(v4),
        IpAddr::V6(v6) => is_non_global_ipv6(v6),
    }
}

fn is_non_global_ipv4(v4: Ipv4Addr) -> bool {
    let octets = v4.octets();
    v4.is_loopback()
        || v4.is_private()
        || v4.is_link_local()
        || (octets[0] == 100 && (octets[1] & 0b1100_0000) == 64)
        || octets[0] == 0
        || v4.is_multicast()
        || v4.is_broadcast()
        || octets[0] >= 240
        || (octets[0] == 192 && octets[1] == 0 && octets[2] == 0)
        || (octets[0] == 198 && (octets[1] & 0xfe) == 18)
}

fn is_non_global_ipv6(v6: Ipv6Addr) -> bool {
    if let Some(v4) = v6.to_ipv4_mapped() {
        return is_non_global_ipv4(v4);
    }
    let segs = v6.segments();
    if segs[..6] == [0x0064, 0xff9b, 0, 0, 0, 0] {
        let embedded = Ipv4Addr::new(
            (segs[6] >> 8) as u8,
            segs[6] as u8,
            (segs[7] >> 8) as u8,
            segs[7] as u8,
        );
        return is_non_global_ipv4(embedded);
    }
    v6.is_loopback()
        || v6.is_unspecified()
        || segs[..6] == [0, 0, 0, 0, 0, 0]
        || (segs[0] & 0xfe00) == 0xfc00
        || (segs[0] & 0xffc0) == 0xfe80
        || (segs[0] & 0xffc0) == 0xfec0
        || v6.is_multicast()
        || (segs[0] == 0x0064 && segs[1] == 0xff9b && segs[2] == 1)
        || (segs[0] == 0x0100 && segs[1] == 0 && segs[2] == 0 && segs[3] == 0)
}

fn normalize_lookup_host(host: &str) -> &str {
    let trimmed = host.trim();
    if let Some(inner) = trimmed.strip_prefix('[').and_then(|s| s.strip_suffix(']'))
        && inner.parse::<Ipv6Addr>().is_ok()
    {
        return inner;
    }
    trimmed
}

fn is_explicit_loopback_allowed(allowed_hosts: &[String], host: &str) -> bool {
    let target = strip_port(host);
    if !matches!(target.as_str(), "127.0.0.1" | "localhost" | "::1") {
        return false;
    }
    allowed_hosts
        .iter()
        .any(|entry| strip_port(entry) == target)
}

/// Resuelve `host:port` y valida que todas las IPs resueltas sean globalmente enrutables,
/// permitiendo loopback solo si `allow_explicit_loopback` es `true` y `host` es literalmente
/// `"127.0.0.1"`, `"localhost"` o `"::1"`.
pub async fn resolve_and_validate_egress_addr(
    host: &str,
    port: u16,
    allow_explicit_loopback: bool,
) -> std::result::Result<SocketAddr, String> {
    let clean_host = normalize_lookup_host(host);
    if clean_host.is_empty() || port == 0 {
        return Err("Host o puerto de salida inválido".to_string());
    }

    let is_literal_loopback = clean_host == "127.0.0.1"
        || clean_host.eq_ignore_ascii_case("localhost")
        || clean_host == "::1";
    let permit_loopback = allow_explicit_loopback && is_literal_loopback;

    let resolved: Vec<SocketAddr> = tokio::net::lookup_host((clean_host, port))
        .await
        .map_err(|e| format!("No se pudo resolver el host de salida '{host}': {e}"))?
        .collect();

    if resolved.is_empty() {
        return Err(format!(
            "La resolución DNS de '{host}' no devolvió direcciones IP"
        ));
    }

    if permit_loopback {
        for addr in &resolved {
            if !addr.ip().is_loopback() {
                return Err(format!(
                    "Host loopback '{host}' resolvió a IP no loopback '{}'",
                    addr.ip()
                ));
            }
        }
        return Ok(resolved
            .iter()
            .copied()
            .find(SocketAddr::is_ipv4)
            .unwrap_or(resolved[0]));
    }

    for addr in &resolved {
        if is_non_global_ip(addr.ip()) {
            return Err(format!(
                "Acceso SSRF bloqueado: '{host}' resolvió a IP no global '{}'",
                addr.ip()
            ));
        }
    }

    Ok(resolved[0])
}

/// Registro de auditoría de una petición procesada por [`EgressProxy`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProxyAuditEntry {
    pub timestamp: DateTime<Utc>,
    pub host: String,
    pub method: String,
    pub allowed: bool,
    pub reason: String,
}

type AuditLog = Arc<RwLock<Vec<ProxyAuditEntry>>>;

/// Manejador de ciclo de vida y auditoría de un [`EgressProxy`] activo.
///
/// Garantiza apagado limpio mediante [`ProxyHandle::shutdown`] o al ejecutarse `Drop`.
#[derive(Debug)]
pub struct ProxyHandle {
    addr: SocketAddr,
    audit_log: AuditLog,
    shutdown_tx: Option<watch::Sender<bool>>,
    accept_task: Option<JoinHandle<()>>,
}

impl ProxyHandle {
    /// Dirección local (`127.0.0.1:<puerto>`) en la que escucha el proxy.
    #[must_use]
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// URL HTTP completa lista para exportar en `HTTP_PROXY` / `HTTPS_PROXY`.
    #[must_use]
    pub fn proxy_url(&self) -> String {
        format!("http://{}", self.addr)
    }

    /// Devuelve una instantánea cronológica de las entradas de auditoría registradas.
    pub async fn audit_log(&self) -> Vec<ProxyAuditEntry> {
        self.audit_log.read().await.clone()
    }

    /// Detiene el listener del proxy de forma explícita y espera el cierre de su tarea.
    pub async fn shutdown(mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(true);
        }
        if let Some(task) = self.accept_task.take() {
            let _ = task.await;
        }
    }
}

impl Drop for ProxyHandle {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(true);
        }
        if let Some(task) = self.accept_task.take() {
            task.abort();
        }
    }
}

/// Proxy HTTP/CONNECT local en `127.0.0.1:0` con *allowlist* e inyección *secretless*.
pub struct EgressProxy;

impl EgressProxy {
    /// Inicia el proxy en `127.0.0.1:0` aplicando `allowed_hosts` y resolviendo
    /// placeholders desde `vault`.
    pub async fn start(
        allowed_hosts: Vec<String>,
        vault: Arc<RwLock<SecretVault>>,
    ) -> Result<ProxyHandle> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let allowed_hosts = Arc::new(
            allowed_hosts
                .into_iter()
                .map(|h| h.trim().to_string())
                .filter(|h| !h.is_empty())
                .collect::<Vec<_>>(),
        );
        let audit_log: AuditLog = Arc::new(RwLock::new(Vec::new()));
        let (shutdown_tx, mut shutdown_rx) = watch::channel(false);

        let audit_clone = Arc::clone(&audit_log);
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
                                let hosts = Arc::clone(&allowed_hosts);
                                let vault = Arc::clone(&vault);
                                let audit = Arc::clone(&audit_clone);
                                tokio::spawn(async move {
                                    if let Err(err) = handle_connection(stream, &hosts, &vault, &audit).await {
                                        tracing::debug!(error = %err, "conexión del proxy finalizada con error");
                                    }
                                });
                            }
                            Err(err) => {
                                tracing::warn!(error = %err, "error aceptando conexión en EgressProxy");
                            }
                        }
                    }
                }
            }
        });

        Ok(ProxyHandle {
            addr,
            audit_log,
            shutdown_tx: Some(shutdown_tx),
            accept_task: Some(accept_task),
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BodyFraming {
    None,
    ContentLength(usize),
    Chunked,
}

async fn handle_connection(
    mut client: TcpStream,
    allowed_hosts: &[String],
    vault: &Arc<RwLock<SecretVault>>,
    audit_log: &AuditLog,
) -> Result<()> {
    let Some((head_bytes, trailing)) = read_http_head(&mut client).await? else {
        return Ok(());
    };

    let head_str = match std::str::from_utf8(&head_bytes) {
        Ok(s) => s,
        Err(_) => {
            send_error_response(&mut client, "400 Bad Request", "Invalid UTF-8 HTTP headers")
                .await?;
            return Ok(());
        }
    };

    let mut lines = head_str.split("\r\n");
    let Some(request_line) = lines.next() else {
        send_error_response(&mut client, "400 Bad Request", "Empty HTTP request").await?;
        return Ok(());
    };

    let Ok((method, target, version)) = parse_request_line(request_line) else {
        send_error_response(
            &mut client,
            "400 Bad Request",
            "Malformed HTTP request line",
        )
        .await?;
        return Ok(());
    };

    let header_lines: Vec<&str> = lines.collect();
    let Ok(headers) = parse_headers(&header_lines) else {
        send_error_response(&mut client, "400 Bad Request", "Malformed HTTP headers").await?;
        return Ok(());
    };

    if method.eq_ignore_ascii_case("CONNECT") {
        return handle_connect(
            client,
            method,
            target,
            &headers,
            trailing,
            allowed_hosts,
            vault,
            audit_log,
        )
        .await;
    }

    handle_standard_http(
        client,
        method,
        target,
        version,
        &headers,
        trailing,
        allowed_hosts,
        vault,
        audit_log,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn handle_connect(
    mut client: TcpStream,
    method: &str,
    target: &str,
    headers: &[(String, String)],
    trailing: Vec<u8>,
    allowed_hosts: &[String],
    vault: &Arc<RwLock<SecretVault>>,
    audit_log: &AuditLog,
) -> Result<()> {
    let Ok((host, port)) = parse_authority(target, Some(443)) else {
        record_audit(
            audit_log,
            target,
            method,
            false,
            "Invalid CONNECT authority",
        )
        .await;
        send_error_response(&mut client, "400 Bad Request", "Invalid CONNECT target").await?;
        return Ok(());
    };

    if !host_list_matches(allowed_hosts, &host) {
        record_audit(
            audit_log,
            &host,
            method,
            false,
            "Blocked by corvus egress allowlist",
        )
        .await;
        send_error_response(
            &mut client,
            "403 Forbidden",
            "Blocked by corvus egress allowlist",
        )
        .await?;
        return Ok(());
    }

    // Aunque el tráfico TLS posterior es cifrado, validamos las cabeceras CONNECT
    // por si intentaran transportar un placeholder sin autorización para este host.
    let secret_check = {
        let vault_guard = vault.read().await;
        let mut combined = String::from(target);
        for (name, val) in headers {
            combined.push('\n');
            combined.push_str(name);
            combined.push(':');
            combined.push_str(val);
        }
        vault_guard.resolve_for_host(&combined, &host)
    };
    if let Err(CorvusError::PolicyDenied(reason)) = secret_check {
        record_audit(
            audit_log,
            &host,
            method,
            false,
            format!("Secret exfiltration blocked: {reason}"),
        )
        .await;
        send_error_response(&mut client, "403 Forbidden", "Secret exfiltration blocked").await?;
        return Ok(());
    }

    let Some(mut upstream) =
        connect_validated_upstream(&mut client, &host, port, method, allowed_hosts, audit_log)
            .await?
    else {
        return Ok(());
    };

    record_audit(audit_log, &host, method, true, "CONNECT tunnel established").await;

    client
        .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
        .await?;
    client.flush().await?;

    if !trailing.is_empty() {
        upstream.write_all(&trailing).await?;
        upstream.flush().await?;
    }

    let _ = tokio::time::timeout(
        TRANSFER_TIMEOUT,
        tokio::io::copy_bidirectional(&mut client, &mut upstream),
    )
    .await;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn handle_standard_http(
    mut client: TcpStream,
    method: &str,
    target: &str,
    version: &str,
    headers: &[(String, String)],
    trailing: Vec<u8>,
    allowed_hosts: &[String],
    vault: &Arc<RwLock<SecretVault>>,
    audit_log: &AuditLog,
) -> Result<()> {
    let (host, port, origin_target) = match extract_http_target(target, headers) {
        Ok(parsed) => parsed,
        Err(err_msg) => {
            record_audit(audit_log, target, method, false, err_msg).await;
            let status = if err_msg.contains("Host mismatch") {
                "403 Forbidden"
            } else {
                "400 Bad Request"
            };
            send_error_response(&mut client, status, err_msg).await?;
            return Ok(());
        }
    };

    if !host_list_matches(allowed_hosts, &host) {
        record_audit(
            audit_log,
            &host,
            method,
            false,
            "Blocked by corvus egress allowlist",
        )
        .await;
        send_error_response(
            &mut client,
            "403 Forbidden",
            "Blocked by corvus egress allowlist",
        )
        .await?;
        return Ok(());
    }

    let Ok(framing) = determine_body_framing(headers) else {
        record_audit(
            audit_log,
            &host,
            method,
            false,
            "Ambiguous or invalid body framing",
        )
        .await;
        send_error_response(&mut client, "400 Bad Request", "Invalid Content-Length").await?;
        return Ok(());
    };

    let body = match read_request_body(&mut client, trailing, framing).await {
        Ok(body) => body,
        Err(msg) => {
            record_audit(audit_log, &host, method, false, msg).await;
            send_error_response(&mut client, "400 Bad Request", msg).await?;
            return Ok(());
        }
    };

    // Resolvemos placeholders en línea de petición, cabeceras y cuerpo completo antes de
    // abrir la conexión hacia el servidor destino.
    let resolved_request = {
        let vault_guard = vault.read().await;
        build_resolved_upstream_request(
            &vault_guard,
            &host,
            method,
            &origin_target,
            version,
            headers,
            &body,
            framing != BodyFraming::None,
        )
    };

    let upstream_payload = match resolved_request {
        Ok(bytes) => bytes,
        Err(CorvusError::PolicyDenied(reason)) => {
            record_audit(
                audit_log,
                &host,
                method,
                false,
                format!("Secret exfiltration blocked: {reason}"),
            )
            .await;
            send_error_response(&mut client, "403 Forbidden", "Secret exfiltration blocked")
                .await?;
            return Ok(());
        }
        Err(err) => {
            record_audit(
                audit_log,
                &host,
                method,
                false,
                format!("Request blocked: {err}"),
            )
            .await;
            send_error_response(&mut client, "400 Bad Request", "Invalid resolved request").await?;
            return Ok(());
        }
    };

    let Some(mut upstream) =
        connect_validated_upstream(&mut client, &host, port, method, allowed_hosts, audit_log)
            .await?
    else {
        return Ok(());
    };

    record_audit(
        audit_log,
        &host,
        method,
        true,
        "Allowed by egress allowlist",
    )
    .await;

    upstream.write_all(&upstream_payload).await?;
    upstream.flush().await?;

    let _ = tokio::time::timeout(
        TRANSFER_TIMEOUT,
        tokio::io::copy(&mut upstream, &mut client),
    )
    .await;
    let _ = client.shutdown().await;
    Ok(())
}

async fn connect_validated_upstream(
    client: &mut TcpStream,
    host: &str,
    port: u16,
    method: &str,
    allowed_hosts: &[String],
    audit_log: &AuditLog,
) -> Result<Option<TcpStream>> {
    let allow_loopback = is_explicit_loopback_allowed(allowed_hosts, host);
    let validated_addr = match resolve_and_validate_egress_addr(host, port, allow_loopback).await {
        Ok(addr) => addr,
        Err(reason) => {
            record_audit(audit_log, host, method, false, reason).await;
            send_error_response(
                client,
                "403 Forbidden",
                "Blocked by corvus egress SSRF policy",
            )
            .await?;
            return Ok(None);
        }
    };

    match tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect(validated_addr)).await {
        Ok(Ok(stream)) => Ok(Some(stream)),
        Ok(Err(err)) => {
            record_audit(
                audit_log,
                host,
                method,
                true,
                format!("Allowed by policy; upstream connect failed: {err}"),
            )
            .await;
            send_error_response(client, "502 Bad Gateway", "Upstream connection failed").await?;
            Ok(None)
        }
        Err(_) => {
            record_audit(
                audit_log,
                host,
                method,
                true,
                "Allowed by policy; upstream connect timed out",
            )
            .await;
            send_error_response(client, "504 Gateway Timeout", "Upstream connect timeout").await?;
            Ok(None)
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn build_resolved_upstream_request(
    vault: &SecretVault,
    host: &str,
    method: &str,
    origin_target: &str,
    version: &str,
    headers: &[(String, String)],
    body: &[u8],
    had_body_framing: bool,
) -> Result<Zeroizing<Vec<u8>>> {
    let resolved_target = Zeroizing::new(vault.resolve_for_host(origin_target, host)?);
    if resolved_target.contains('\r') || resolved_target.contains('\n') {
        return Err(CorvusError::PolicyDenied(
            "el valor resuelto en la ruta contiene saltos de línea".to_string(),
        ));
    }

    let mut resolved_headers = Vec::with_capacity(headers.len());
    for (name, value) in headers {
        let lower = name.to_ascii_lowercase();
        if lower == "proxy-connection"
            || lower == "connection"
            || lower == "content-length"
            || lower == "transfer-encoding"
        {
            continue;
        }
        let resolved_name = Zeroizing::new(vault.resolve_for_host(name, host)?);
        let resolved_value = Zeroizing::new(vault.resolve_for_host(value, host)?);
        if resolved_name.contains('\r')
            || resolved_name.contains('\n')
            || resolved_value.contains('\r')
            || resolved_value.contains('\n')
        {
            return Err(CorvusError::PolicyDenied(
                "el valor resuelto en cabeceras contiene CRLF".to_string(),
            ));
        }
        resolved_headers.push((resolved_name, resolved_value));
    }

    let resolved_body: Zeroizing<Vec<u8>> = if body.is_empty() {
        Zeroizing::new(Vec::new())
    } else if let Ok(body_str) = std::str::from_utf8(body) {
        Zeroizing::new(vault.resolve_for_host(body_str, host)?.into_bytes())
    } else {
        let lossy = String::from_utf8_lossy(body);
        if vault.contains_any_placeholder(&lossy) {
            return Err(CorvusError::PolicyDenied(
                "placeholder detectado en cuerpo binario no UTF-8".to_string(),
            ));
        }
        Zeroizing::new(body.to_vec())
    };

    let mut raw = Zeroizing::new(Vec::with_capacity(256 + resolved_body.len()));
    raw.extend_from_slice(method.as_bytes());
    raw.push(b' ');
    raw.extend_from_slice(resolved_target.as_bytes());
    raw.push(b' ');
    raw.extend_from_slice(version.as_bytes());
    raw.extend_from_slice(b"\r\n");

    for (name, value) in &resolved_headers {
        raw.extend_from_slice(name.as_bytes());
        raw.extend_from_slice(b": ");
        raw.extend_from_slice(value.as_bytes());
        raw.extend_from_slice(b"\r\n");
    }

    raw.extend_from_slice(b"Connection: close\r\n");
    if had_body_framing || !resolved_body.is_empty() {
        let cl = format!("Content-Length: {}\r\n", resolved_body.len());
        raw.extend_from_slice(cl.as_bytes());
    }
    raw.extend_from_slice(b"\r\n");
    raw.extend_from_slice(&resolved_body);

    Ok(raw)
}

async fn read_http_head(stream: &mut TcpStream) -> Result<Option<(Vec<u8>, Vec<u8>)>> {
    let mut buf = Vec::with_capacity(2048);
    let mut tmp = [0u8; 2048];

    loop {
        if let Some(end_pos) = find_header_end(&buf) {
            let head = buf[..end_pos].to_vec();
            let trailing = buf[end_pos + 4..].to_vec();
            return Ok(Some((head, trailing)));
        }

        if buf.len() >= MAX_HEADER_BYTES {
            return Err(CorvusError::Sandbox(
                "cabeceras HTTP exceden el límite máximo permitido".to_string(),
            ));
        }

        let n = tokio::time::timeout(IO_TIMEOUT, stream.read(&mut tmp))
            .await
            .map_err(|_| CorvusError::Sandbox("timeout leyendo cabeceras HTTP".to_string()))??;

        if n == 0 {
            if buf.is_empty() {
                return Ok(None);
            }
            return Err(CorvusError::Sandbox(
                "conexión cerrada antes de completar cabeceras HTTP".to_string(),
            ));
        }
        buf.extend_from_slice(&tmp[..n]);
    }
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

fn parse_request_line(line: &str) -> std::result::Result<(&str, &str, &str), &'static str> {
    let mut parts = line.split_whitespace();
    let method = parts.next().ok_or("Missing HTTP method")?;
    let target = parts.next().ok_or("Missing HTTP target")?;
    let version = parts.next().ok_or("Missing HTTP version")?;
    if parts.next().is_some() || !version.starts_with("HTTP/1.") {
        return Err("Invalid HTTP request line");
    }
    Ok((method, target, version))
}

fn parse_headers(lines: &[&str]) -> std::result::Result<Vec<(String, String)>, &'static str> {
    let mut headers = Vec::with_capacity(lines.len());
    for line in lines {
        if line.is_empty() {
            continue;
        }
        let (name, value) = line.split_once(':').ok_or("Malformed header line")?;
        let trimmed_name = name.trim();
        if trimmed_name.is_empty() || trimmed_name.chars().any(char::is_whitespace) {
            return Err("Invalid header name");
        }
        headers.push((trimmed_name.to_string(), value.trim().to_string()));
    }
    Ok(headers)
}

fn extract_http_target(
    target: &str,
    headers: &[(String, String)],
) -> std::result::Result<(String, u16, String), &'static str> {
    let host_headers: Vec<&str> = headers
        .iter()
        .filter(|(k, _)| k.eq_ignore_ascii_case("host"))
        .map(|(_, v)| v.as_str())
        .collect();

    if host_headers.len() > 1 {
        return Err("Duplicate Host headers");
    }

    if let Some(after_scheme) = strip_http_scheme(target) {
        let split_pos = after_scheme.find(['/', '?']).unwrap_or(after_scheme.len());
        let authority = &after_scheme[..split_pos];
        let suffix = &after_scheme[split_pos..];
        let origin_path = if suffix.is_empty() {
            "/".to_string()
        } else if suffix.starts_with('?') {
            format!("/{suffix}")
        } else {
            suffix.to_string()
        };

        let (host, port, explicit_port) = parse_authority_with_explicit(authority, 80)?;

        // Evita contrabando de cabeceras (domain fronting) si `Host:` no coincide con la URL.
        if let Some(hdr_val) = host_headers.first() {
            let (hdr_host, hdr_port, hdr_explicit) = parse_authority_with_explicit(hdr_val, 80)?;
            if !strip_port(&hdr_host).eq_ignore_ascii_case(&strip_port(&host)) {
                return Err("Host mismatch between request URI and Host header");
            }
            if explicit_port && hdr_explicit && hdr_port != port {
                return Err("Host mismatch between request URI port and Host header port");
            }
        }

        return Ok((host, port, origin_path));
    }

    if target.starts_with('/') {
        let Some(hdr_val) = host_headers.first() else {
            return Err("Missing Host header for origin-form request");
        };
        let (host, port) = parse_authority(hdr_val, Some(80))?;
        return Ok((host, port, target.to_string()));
    }

    Err("Unsupported request URI scheme")
}

fn strip_http_scheme(target: &str) -> Option<&str> {
    if target.len() >= 7 && target[..7].eq_ignore_ascii_case("http://") {
        Some(&target[7..])
    } else {
        None
    }
}

fn parse_authority(
    authority: &str,
    default_port: Option<u16>,
) -> std::result::Result<(String, u16), &'static str> {
    let fallback = default_port.unwrap_or(0);
    let (host, port, explicit) = parse_authority_with_explicit(authority, fallback)?;
    if default_port.is_none() && !explicit {
        return Err("Missing port in authority");
    }
    Ok((host, port))
}

fn parse_authority_with_explicit(
    authority: &str,
    default_port: u16,
) -> std::result::Result<(String, u16, bool), &'static str> {
    let trimmed = authority.trim();
    if trimmed.is_empty()
        || trimmed.contains('@')
        || trimmed.contains('/')
        || trimmed.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return Err("Invalid authority");
    }

    if let Some(after_bracket) = trimmed.strip_prefix('[') {
        let end = after_bracket.find(']').ok_or("Invalid IPv6 authority")?;
        let host = &after_bracket[..end];
        if host.is_empty() {
            return Err("Empty IPv6 host");
        }
        let rest = &after_bracket[end + 1..];
        if rest.is_empty() {
            return Ok((host.to_string(), default_port, false));
        }
        let port_str = rest.strip_prefix(':').ok_or("Invalid port delimiter")?;
        let port = parse_valid_port(port_str)?;
        return Ok((host.to_string(), port, true));
    }

    if let Some((host, port_str)) = trimmed.split_once(':') {
        if host.is_empty() || port_str.contains(':') {
            return Err("Invalid host:port authority");
        }
        let port = parse_valid_port(port_str)?;
        return Ok((host.to_string(), port, true));
    }

    Ok((trimmed.to_string(), default_port, false))
}

fn parse_valid_port(port_str: &str) -> std::result::Result<u16, &'static str> {
    let port: u16 = port_str.parse().map_err(|_| "Invalid port number")?;
    if port == 0 {
        return Err("Port 0 is invalid");
    }
    Ok(port)
}

fn determine_body_framing(
    headers: &[(String, String)],
) -> std::result::Result<BodyFraming, &'static str> {
    let mut content_length: Option<usize> = None;
    let mut is_chunked = false;

    for (name, value) in headers {
        if name.eq_ignore_ascii_case("content-length") {
            let parsed: usize = value.trim().parse().map_err(|_| "Invalid Content-Length")?;
            if let Some(prev) = content_length
                && prev != parsed
            {
                return Err("Conflicting Content-Length headers");
            }
            content_length = Some(parsed);
        } else if name.eq_ignore_ascii_case("transfer-encoding")
            && value.to_ascii_lowercase().contains("chunked")
        {
            is_chunked = true;
        }
    }

    if is_chunked && content_length.is_some() {
        return Err("Both Transfer-Encoding and Content-Length present");
    }

    if is_chunked {
        Ok(BodyFraming::Chunked)
    } else if let Some(len) = content_length {
        Ok(BodyFraming::ContentLength(len))
    } else {
        Ok(BodyFraming::None)
    }
}

async fn read_request_body(
    stream: &mut TcpStream,
    mut buffer: Vec<u8>,
    framing: BodyFraming,
) -> std::result::Result<Vec<u8>, &'static str> {
    match framing {
        BodyFraming::None => Ok(Vec::new()),
        BodyFraming::ContentLength(len) => {
            if len > MAX_BODY_BYTES {
                return Err("Request body exceeds maximum size");
            }
            let mut tmp = [0u8; 4096];
            while buffer.len() < len {
                let n = tokio::time::timeout(IO_TIMEOUT, stream.read(&mut tmp))
                    .await
                    .map_err(|_| "Timeout reading HTTP body")?
                    .map_err(|_| "IO error reading HTTP body")?;
                if n == 0 {
                    return Err("Unexpected EOF while reading HTTP body");
                }
                buffer.extend_from_slice(&tmp[..n]);
            }
            buffer.truncate(len);
            Ok(buffer)
        }
        BodyFraming::Chunked => read_chunked_body(stream, buffer).await,
    }
}

async fn read_chunked_body(
    stream: &mut TcpStream,
    mut raw: Vec<u8>,
) -> std::result::Result<Vec<u8>, &'static str> {
    let mut decoded = Vec::new();
    let mut cursor = 0usize;
    let mut tmp = [0u8; 4096];

    loop {
        let line_end = loop {
            if let Some(pos) = raw[cursor..].windows(2).position(|w| w == b"\r\n") {
                break cursor + pos;
            }
            if raw.len() - cursor > 1024 {
                return Err("Chunk size line too long");
            }
            let n = tokio::time::timeout(IO_TIMEOUT, stream.read(&mut tmp))
                .await
                .map_err(|_| "Timeout reading chunked body")?
                .map_err(|_| "IO error reading chunked body")?;
            if n == 0 {
                return Err("Unexpected EOF in chunked body");
            }
            raw.extend_from_slice(&tmp[..n]);
        };

        let size_line = std::str::from_utf8(&raw[cursor..line_end])
            .map_err(|_| "Invalid UTF-8 in chunk size")?;
        let hex_size = size_line.split(';').next().unwrap_or("").trim();
        let chunk_len =
            usize::from_str_radix(hex_size, 16).map_err(|_| "Invalid hex chunk size")?;
        cursor = line_end + 2;

        if chunk_len == 0 {
            // Consumimos `\r\n` de cierre (o trailers simples hasta `\r\n\r\n`).
            return Ok(decoded);
        }

        if decoded.len().saturating_add(chunk_len) > MAX_BODY_BYTES {
            return Err("Chunked request body exceeds maximum size");
        }

        let needed_end = cursor + chunk_len + 2;
        while raw.len() < needed_end {
            let n = tokio::time::timeout(IO_TIMEOUT, stream.read(&mut tmp))
                .await
                .map_err(|_| "Timeout reading chunk data")?
                .map_err(|_| "IO error reading chunk data")?;
            if n == 0 {
                return Err("Unexpected EOF in chunk data");
            }
            raw.extend_from_slice(&tmp[..n]);
        }

        decoded.extend_from_slice(&raw[cursor..cursor + chunk_len]);
        if &raw[cursor + chunk_len..cursor + chunk_len + 2] != b"\r\n" {
            return Err("Malformed chunk terminator");
        }
        cursor = needed_end;
    }
}

async fn send_error_response(stream: &mut TcpStream, status: &str, body: &str) -> Result<()> {
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(response.as_bytes()).await?;
    stream.flush().await?;
    let _ = stream.shutdown().await;
    Ok(())
}

async fn record_audit(
    audit_log: &AuditLog,
    host: &str,
    method: &str,
    allowed: bool,
    reason: impl Into<String>,
) {
    let entry = ProxyAuditEntry {
        timestamp: Utc::now(),
        host: strip_port(host),
        method: method.to_ascii_uppercase(),
        allowed,
        reason: reason.into(),
    };
    audit_log.write().await.push(entry);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_http_target_rejects_userinfo_and_host_mismatch() {
        let headers = vec![("Host".to_string(), "allowed.com".to_string())];
        assert!(extract_http_target("http://allowed.com@evil.com/steal", &headers).is_err());
        assert!(extract_http_target("http://evil.com/steal", &headers).is_err());

        let parsed = extract_http_target("http://allowed.com:8080/api?v=1", &headers)
            .expect("host coincidente debe pasar");
        assert_eq!(
            parsed,
            ("allowed.com".to_string(), 8080, "/api?v=1".to_string())
        );
    }

    #[test]
    fn extract_http_target_supports_origin_form_with_host_header() {
        let headers = vec![("Host".to_string(), "127.0.0.1:9000".to_string())];
        let parsed = extract_http_target("/health", &headers).expect("origin-form con Host válido");
        assert_eq!(
            parsed,
            ("127.0.0.1".to_string(), 9000, "/health".to_string())
        );
    }

    #[test]
    fn build_resolved_recomputes_content_length_and_strips_proxy_connection() {
        let mut vault = SecretVault::new();
        let placeholder = vault.insert("TOKEN", "abc", vec!["127.0.0.1".to_string()]);
        let headers = vec![
            ("Host".to_string(), "127.0.0.1:8080".to_string()),
            ("Proxy-Connection".to_string(), "Keep-Alive".to_string()),
            ("Authorization".to_string(), format!("Bearer {placeholder}")),
            ("Content-Length".to_string(), "50".to_string()),
        ];
        let body = format!("{{\"k\":\"{placeholder}\"}}");

        let rendered = build_resolved_upstream_request(
            &vault,
            "127.0.0.1",
            "POST",
            "/submit",
            "HTTP/1.1",
            &headers,
            body.as_bytes(),
            true,
        )
        .expect("debe resolver placeholder autorizado");

        let text = String::from_utf8(rendered.to_vec()).unwrap();
        assert!(text.starts_with("POST /submit HTTP/1.1\r\n"));
        assert!(!text.contains("Proxy-Connection"));
        assert!(text.contains("Authorization: Bearer abc\r\n"));
        assert!(text.contains("Connection: close\r\n"));
        assert!(text.contains("Content-Length: 11\r\n"));
        assert!(text.ends_with("\r\n\r\n{\"k\":\"abc\"}"));
    }

    #[test]
    fn is_non_global_ip_blocks_private_loopback_link_local_cgnat_and_mapped_ipv6() {
        for blocked in [
            "127.0.0.1",
            "127.255.255.254",
            "10.0.0.1",
            "172.16.0.1",
            "172.31.255.254",
            "192.168.1.10",
            "169.254.169.254",
            "100.64.0.1",
            "100.127.255.254",
            "0.0.0.0",
            "0.10.20.30",
            "224.0.0.1",
            "255.255.255.255",
            "::1",
            "::",
            "fc00::1",
            "fd12:3456:789a::1",
            "fe80::1",
            "ff02::1",
            "::ffff:127.0.0.1",
            "::ffff:10.0.0.1",
            "::ffff:169.254.169.254",
            "::ffff:192.168.0.1",
            "::ffff:100.64.0.1",
            "::ffff:0.0.0.0",
        ] {
            let ip: IpAddr = blocked.parse().unwrap();
            assert!(is_non_global_ip(ip), "debe bloquear IP no global {blocked}");
        }

        for global in [
            "8.8.8.8",
            "1.1.1.1",
            "93.184.216.34",
            "172.32.0.1",
            "100.128.0.1",
            "2606:4700:4700::1111",
            "::ffff:8.8.8.8",
        ] {
            let ip: IpAddr = global.parse().unwrap();
            assert!(!is_non_global_ip(ip), "debe permitir IP global {global}");
        }
    }

    #[tokio::test]
    async fn resolve_and_validate_egress_addr_enforces_loopback_and_ssrf_rules() {
        assert!(
            resolve_and_validate_egress_addr("127.0.0.1", 8080, false)
                .await
                .is_err()
        );
        assert!(
            resolve_and_validate_egress_addr("localhost", 8080, false)
                .await
                .is_err()
        );
        assert!(
            resolve_and_validate_egress_addr("::1", 8080, false)
                .await
                .is_err()
        );
        assert!(
            resolve_and_validate_egress_addr("169.254.169.254", 80, true)
                .await
                .is_err()
        );
        assert!(
            resolve_and_validate_egress_addr("10.0.0.1", 443, true)
                .await
                .is_err()
        );
        assert!(
            resolve_and_validate_egress_addr("127.0.0.2", 8080, true)
                .await
                .is_err()
        );
        assert!(
            resolve_and_validate_egress_addr("::ffff:127.0.0.1", 8080, true)
                .await
                .is_err()
        );

        let v4 = resolve_and_validate_egress_addr("127.0.0.1", 8080, true)
            .await
            .expect("loopback explícito 127.0.0.1 permitido");
        assert_eq!(v4, "127.0.0.1:8080".parse::<SocketAddr>().unwrap());

        let local = resolve_and_validate_egress_addr("localhost", 8080, true)
            .await
            .expect("loopback explícito localhost permitido");
        assert!(local.ip().is_loopback());

        let v6 = resolve_and_validate_egress_addr("::1", 8080, true)
            .await
            .expect("loopback explícito ::1 permitido");
        assert_eq!(v6, "[::1]:8080".parse::<SocketAddr>().unwrap());

        let pub_ip = resolve_and_validate_egress_addr("8.8.8.8", 443, false)
            .await
            .expect("IP global debe validarse");
        assert_eq!(pub_ip, "8.8.8.8:443".parse::<SocketAddr>().unwrap());
    }

    #[tokio::test]
    async fn egress_proxy_blocks_metadata_and_non_global_ips_even_if_allowlisted() {
        let vault = Arc::new(RwLock::new(SecretVault::new()));
        let proxy = EgressProxy::start(
            vec![
                "169.254.169.254".to_string(),
                "::ffff:127.0.0.1".to_string(),
            ],
            vault,
        )
        .await
        .unwrap();

        let mut client_http = TcpStream::connect(proxy.addr()).await.unwrap();
        client_http
            .write_all(
                b"GET http://169.254.169.254/latest/meta-data HTTP/1.1\r\nHost: 169.254.169.254\r\n\r\n",
            )
            .await
            .unwrap();
        let mut resp_http = String::new();
        client_http.read_to_string(&mut resp_http).await.unwrap();
        assert!(resp_http.starts_with("HTTP/1.1 403 Forbidden"));

        let mut client_connect = TcpStream::connect(proxy.addr()).await.unwrap();
        client_connect
            .write_all(
                b"CONNECT [::ffff:127.0.0.1]:443 HTTP/1.1\r\nHost: [::ffff:127.0.0.1]:443\r\n\r\n",
            )
            .await
            .unwrap();
        let mut resp_connect = String::new();
        client_connect
            .read_to_string(&mut resp_connect)
            .await
            .unwrap();
        assert!(resp_connect.starts_with("HTTP/1.1 403 Forbidden"));

        proxy.shutdown().await;
    }
}
