//! Descargador seguro de skills por HTTPS con pinning obligatorio por SHA-256.

use std::path::Path;
use std::time::Duration;

use corvus_core::{CorvusError, Result, SkillExecutionMode, SkillManifest};
use serde::{Deserialize, Serialize};
use tracing::debug;

use crate::manifest::{
    INSTRUCTIONS_FILE, LoadedSkillPackage, MANIFEST_FILE, load_skill_package, sha256_hex,
    validate_entrypoint_relpath, validate_skill_name, validate_skill_version,
};
use crate::scanner::host_matches_allowlist;

/// Límite máximo de descarga en memoria para un paquete JSON de skill (16 MiB).
const MAX_DOWNLOAD_BYTES: usize = 16 * 1024 * 1024;

/// Política de orígenes confiables permitidos para descargar skills externas.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SkillSourcePolicy {
    pub allowed_hosts: Vec<String>,
    pub allow_loopback_http: bool,
}

/// Formato JSON esperado al descargar un paquete de skill fijado por SHA-256.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DownloadedSkillBundle {
    pub skill_toml: String,
    pub skill_md: String,
    #[serde(default)]
    pub wasm_hex: Option<String>,
    #[serde(default)]
    pub wasm_base64: Option<String>,
}

/// Descarga una skill desde `url` exigiendo coincidencia exacta con `expected_sha256` antes de tocar disco.
pub async fn download_skill_pinned(
    url: &str,
    expected_sha256: &str,
    policy: &SkillSourcePolicy,
    staging_dir: &Path,
) -> Result<LoadedSkillPackage> {
    let expected_hex = validate_sha256_hex(expected_sha256)?;
    let parsed_url = validate_download_url(url, policy)?;

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|e| CorvusError::Ipc(format!("Error construyendo cliente HTTP: {e}")))?;

    debug!(url = %parsed_url, "descargando paquete de skill fijado por SHA-256");

    let mut response = client
        .get(parsed_url.clone())
        .send()
        .await
        .map_err(|e| CorvusError::Ipc(format!("Error descargando skill desde '{url}': {e}")))?;

    if !response.status().is_success() {
        return Err(CorvusError::Ipc(format!(
            "Descarga de skill fallida desde '{url}': HTTP {}",
            response.status()
        )));
    }

    if let Some(len) = response.content_length()
        && len > MAX_DOWNLOAD_BYTES as u64
    {
        return Err(CorvusError::PolicyDenied(format!(
            "Paquete de skill excede tamaño máximo permitido ({len} > {MAX_DOWNLOAD_BYTES} bytes)"
        )));
    }

    let initial_cap = response
        .content_length()
        .and_then(|len| usize::try_from(len).ok())
        .unwrap_or(0)
        .min(MAX_DOWNLOAD_BYTES);
    let mut raw_bytes = Vec::with_capacity(initial_cap);
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|e| CorvusError::Ipc(format!("Error leyendo respuesta HTTP de '{url}': {e}")))?
    {
        let next_len = raw_bytes.len().saturating_add(chunk.len());
        if next_len > MAX_DOWNLOAD_BYTES {
            return Err(CorvusError::PolicyDenied(format!(
                "Paquete de skill excede tamaño máximo permitido ({next_len} > {MAX_DOWNLOAD_BYTES} bytes)"
            )));
        }
        raw_bytes.extend_from_slice(&chunk);
    }

    // Verificación criptográfica estricta ANTES de parsear JSON o escribir archivos en disco.
    let actual_sha = sha256_hex(&raw_bytes);
    if actual_sha != expected_hex {
        return Err(CorvusError::PolicyDenied(format!(
            "SHA-256 no coincide para '{url}': esperado {expected_hex}, obtenido {actual_sha}"
        )));
    }

    let bundle: DownloadedSkillBundle = serde_json::from_slice(&raw_bytes).map_err(|e| {
        CorvusError::Config(format!(
            "El paquete descargado no es un JSON DownloadedSkillBundle válido: {e}"
        ))
    })?;

    let manifest: SkillManifest = toml::from_str(&bundle.skill_toml)
        .map_err(|e| CorvusError::Config(format!("skill.toml inválido dentro del bundle: {e}")))?;
    validate_skill_name(&manifest.name)?;
    validate_skill_version(&manifest.version)?;

    let wasm_bytes = decode_optional_wasm(&bundle)?;

    std::fs::create_dir_all(staging_dir)?;
    std::fs::write(
        staging_dir.join(MANIFEST_FILE),
        bundle.skill_toml.as_bytes(),
    )?;
    std::fs::write(
        staging_dir.join(INSTRUCTIONS_FILE),
        bundle.skill_md.as_bytes(),
    )?;

    if let Some(bytes) = wasm_bytes {
        if manifest.execution_mode != SkillExecutionMode::Wasm {
            return Err(CorvusError::Config(
                "El bundle incluye binario WASM pero execution_mode no es 'wasm'".to_string(),
            ));
        }
        let entrypoint = manifest.entrypoint.as_deref().ok_or_else(|| {
            CorvusError::Config("El bundle incluye WASM pero falta 'entrypoint'".to_string())
        })?;
        let rel = validate_entrypoint_relpath(entrypoint)?;
        let wasm_dest = staging_dir.join(&rel);
        if let Some(parent) = wasm_dest.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&wasm_dest, bytes)?;
    }

    load_skill_package(staging_dir)
}

fn validate_sha256_hex(raw: &str) -> Result<String> {
    let normalized = raw.trim().to_ascii_lowercase();
    if normalized.len() != 64 || !normalized.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(CorvusError::PolicyDenied(format!(
            "Digest esperado '{raw}' rechazado: se exige un SHA-256 exacto de 64 caracteres hexadecimales (no se permiten tags mutables como 'latest')"
        )));
    }
    Ok(normalized)
}

fn validate_download_url(url: &str, policy: &SkillSourcePolicy) -> Result<reqwest::Url> {
    let parsed = reqwest::Url::parse(url)
        .map_err(|e| CorvusError::Config(format!("URL de descarga inválida '{url}': {e}")))?;

    let host = parsed
        .host_str()
        .filter(|h| !h.is_empty())
        .ok_or_else(|| CorvusError::PolicyDenied(format!("URL '{url}' no contiene host")))?;
    let host_lower = host.to_ascii_lowercase();
    let is_loopback = matches!(
        host_lower.as_str(),
        "127.0.0.1" | "localhost" | "[::1]" | "::1"
    );

    match parsed.scheme() {
        "https" => {}
        "http" if policy.allow_loopback_http && is_loopback => {}
        scheme => {
            return Err(CorvusError::PolicyDenied(format!(
                "Esquema '{scheme}' no permitido para descarga de skill en '{url}'"
            )));
        }
    }

    let host_allowed = host_matches_allowlist(&host_lower, &policy.allowed_hosts)
        || (host_lower == "[::1]" && host_matches_allowlist("::1", &policy.allowed_hosts));
    if !host_allowed {
        return Err(CorvusError::PolicyDenied(format!(
            "Host '{host}' no autorizado en SkillSourcePolicy::allowed_hosts"
        )));
    }

    Ok(parsed)
}

fn decode_optional_wasm(bundle: &DownloadedSkillBundle) -> Result<Option<Vec<u8>>> {
    if let Some(hex) = bundle.wasm_hex.as_deref() {
        return decode_hex(hex).map(Some);
    }
    if let Some(b64) = bundle.wasm_base64.as_deref() {
        return decode_base64(b64).map(Some);
    }
    Ok(None)
}

fn decode_hex(raw: &str) -> Result<Vec<u8>> {
    let cleaned: String = raw.chars().filter(|c| !c.is_ascii_whitespace()).collect();
    if !cleaned.len().is_multiple_of(2) {
        return Err(CorvusError::Config(
            "Cadena wasm_hex tiene longitud impar".to_string(),
        ));
    }
    let bytes = cleaned.as_bytes();
    let mut out = Vec::with_capacity(bytes.len() / 2);
    let (pairs, _) = bytes.as_chunks::<2>();
    for pair in pairs {
        let hi = hex_nibble(pair[0])?;
        let lo = hex_nibble(pair[1])?;
        out.push((hi << 4) | lo);
    }
    Ok(out)
}

fn hex_nibble(b: u8) -> Result<u8> {
    match b {
        b'0'..=b'9' => Ok(b - b'0'),
        b'a'..=b'f' => Ok(b - b'a' + 10),
        b'A'..=b'F' => Ok(b - b'A' + 10),
        _ => Err(CorvusError::Config(format!(
            "Carácter hexadecimal inválido en wasm_hex: '{}'",
            b as char
        ))),
    }
}

fn decode_base64(raw: &str) -> Result<Vec<u8>> {
    let filtered: Vec<u8> = raw.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    if filtered.is_empty() {
        return Ok(Vec::new());
    }
    if !filtered.len().is_multiple_of(4) {
        return Err(CorvusError::Config(
            "Cadena wasm_base64 inválida: longitud no múltiplo de 4".to_string(),
        ));
    }

    let mut out = Vec::with_capacity((filtered.len() / 4) * 3);
    let total_chunks = filtered.len() / 4;

    let (chunks, _) = filtered.as_chunks::<4>();
    for (idx, chunk) in chunks.iter().enumerate() {
        let is_last = idx + 1 == total_chunks;
        let pad_count = chunk.iter().filter(|&&b| b == b'=').count();
        if pad_count > 0 && (!is_last || pad_count > 2) {
            return Err(CorvusError::Config(
                "Padding '=' mal posicionado en wasm_base64".to_string(),
            ));
        }

        let v0 = b64_val(chunk[0])?;
        let v1 = b64_val(chunk[1])?;
        let v2 = if chunk[2] == b'=' {
            if chunk[3] != b'=' {
                return Err(CorvusError::Config(
                    "Padding inválido en wasm_base64".to_string(),
                ));
            }
            0
        } else {
            b64_val(chunk[2])?
        };
        let v3 = if chunk[3] == b'=' {
            0
        } else {
            b64_val(chunk[3])?
        };

        out.push((v0 << 2) | (v1 >> 4));
        if chunk[2] != b'=' {
            out.push((v1 << 4) | (v2 >> 2));
        }
        if chunk[3] != b'=' {
            out.push((v2 << 6) | v3);
        }
    }

    Ok(out)
}

fn b64_val(b: u8) -> Result<u8> {
    match b {
        b'A'..=b'Z' => Ok(b - b'A'),
        b'a'..=b'z' => Ok(b - b'a' + 26),
        b'0'..=b'9' => Ok(b - b'0' + 52),
        b'+' => Ok(62),
        b'/' => Ok(63),
        _ => Err(CorvusError::Config(format!(
            "Carácter base64 inválido en wasm_base64: '{}'",
            b as char
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn download_skill_pinned_cuts_off_chunked_response_exceeding_max_bytes() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut req_buf = [0u8; 1024];
            let _ = stream.read(&mut req_buf).await;
            let _ = stream
                .write_all(
                    b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
                )
                .await;

            let chunk_data = vec![b'a'; 1024 * 1024];
            let chunk_header = format!("{:x}\r\n", chunk_data.len());
            for _ in 0..17 {
                if stream.write_all(chunk_header.as_bytes()).await.is_err()
                    || stream.write_all(&chunk_data).await.is_err()
                    || stream.write_all(b"\r\n").await.is_err()
                {
                    break;
                }
            }
            let _ = stream.write_all(b"0\r\n\r\n").await;
        });

        let policy = SkillSourcePolicy {
            allowed_hosts: vec!["127.0.0.1".to_string()],
            allow_loopback_http: true,
        };
        let tmp = TempDir::new().unwrap();
        let err = download_skill_pinned(
            &format!("http://{addr}/huge.json"),
            &"a".repeat(64),
            &policy,
            &tmp.path().join("stage"),
        )
        .await
        .expect_err("debe cortar descarga chunked > MAX_DOWNLOAD_BYTES");
        assert!(matches!(err, CorvusError::PolicyDenied(_)));

        let _ = server.await;
    }
}
