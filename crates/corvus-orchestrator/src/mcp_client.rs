//! Cliente MCP (*Model Context Protocol*) JSON-RPC 2.0 sobre transporte Stdio e HTTP/SSE.

use std::collections::HashMap;
use std::process::Stdio;
use std::time::Duration;

use corvus_core::{CorvusError, McpDiscoveredTool, McpServerConfig, McpTransport, Result};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};

const MCP_PROTOCOL_VERSION: &str = "2024-11-05";
const MCP_PROBE_TIMEOUT_SECS: u64 = 15;
const MCP_CALL_TIMEOUT_SECS: u64 = 60;
const MAX_MCP_RESULT_CHARS: usize = 12_000;

/// Normaliza un identificador para formar nombres válidos de herramienta MCP sin colisiones.
#[must_use]
pub fn sanitize_mcp_identifier(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut prev_underscore = false;
    for ch in raw.trim().chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            out.push(ch.to_ascii_lowercase());
            prev_underscore = false;
        } else if !prev_underscore && !out.is_empty() {
            out.push('_');
            prev_underscore = true;
        }
    }
    let trimmed = out.trim_matches('_').to_string();
    if trimmed.is_empty() {
        "tool".to_string()
    } else {
        trimmed
    }
}

/// Construye el nombre completo con espacio de nombres `mcp__<servidor>__<tool>`.
#[must_use]
pub fn namespaced_mcp_tool_name(server_id: &str, tool_name: &str) -> String {
    format!(
        "mcp__{}__{}",
        sanitize_mcp_identifier(server_id),
        sanitize_mcp_identifier(tool_name)
    )
}

/// Cliente MCP JSON-RPC 2.0 capaz de descubrir y ejecutar herramientas externas.
#[derive(Debug, Clone, Copy, Default)]
pub struct McpClient;

impl McpClient {
    /// Realiza el handshake `initialize` + `tools/list` contra un servidor MCP (`stdio` o `http`).
    pub async fn probe_tools(config: &McpServerConfig) -> Result<Vec<McpDiscoveredTool>> {
        let timeout = Duration::from_secs(MCP_PROBE_TIMEOUT_SECS);
        let server_id = config.id.clone();
        let fut = async move {
            let result = match &config.transport {
                McpTransport::Stdio { command, args, env } => {
                    probe_stdio(command, args, env).await?
                }
                McpTransport::Http { url, headers } => probe_http(url, headers).await?,
            };
            Ok::<_, CorvusError>(parse_discovered_tools(&server_id, &result))
        };

        tokio::time::timeout(timeout, fut).await.map_err(|_| {
            CorvusError::Sandbox(format!(
                "Tiempo de espera agotado probando servidor MCP '{}' ({}s)",
                config.name, MCP_PROBE_TIMEOUT_SECS
            ))
        })?
    }

    /// Invoca `tools/call` sobre un servidor MCP externo y devuelve la salida en texto plano.
    pub async fn call_tool(
        config: &McpServerConfig,
        raw_tool_name: &str,
        arguments: Value,
    ) -> Result<String> {
        let timeout = Duration::from_secs(MCP_CALL_TIMEOUT_SECS);
        let fut = async move {
            let result = match &config.transport {
                McpTransport::Stdio { command, args, env } => {
                    call_stdio(command, args, env, raw_tool_name, arguments).await?
                }
                McpTransport::Http { url, headers } => {
                    call_http(url, headers, raw_tool_name, arguments).await?
                }
            };
            Ok::<_, CorvusError>(extract_mcp_call_text(&result))
        };

        tokio::time::timeout(timeout, fut).await.map_err(|_| {
            CorvusError::Sandbox(format!(
                "Tiempo de espera agotado ejecutando tool '{}' en MCP '{}' ({}s)",
                raw_tool_name, config.name, MCP_CALL_TIMEOUT_SECS
            ))
        })?
    }
}

fn init_payload() -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": MCP_PROTOCOL_VERSION,
            "capabilities": {},
            "clientInfo": {
                "name": "corvus-client",
                "version": env!("CARGO_PKG_VERSION")
            }
        }
    })
}

fn initialized_notification() -> Value {
    json!({
        "jsonrpc": "2.0",
        "method": "notifications/initialized"
    })
}

async fn spawn_stdio_session(
    command: &str,
    args: &[String],
    env: &HashMap<String, String>,
) -> Result<(Child, ChildStdin, Lines<BufReader<ChildStdout>>)> {
    let trimmed = command.trim();
    if trimmed.is_empty() {
        return Err(CorvusError::Config(
            "El comando del servidor MCP stdio no puede estar vacío".to_string(),
        ));
    }

    let mut cmd = Command::new(trimmed);
    cmd.args(args)
        .envs(env)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);

    let mut child = cmd.spawn().map_err(|e| {
        CorvusError::Sandbox(format!("No se pudo lanzar servidor MCP '{trimmed}': {e}"))
    })?;

    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| CorvusError::Sandbox("No se pudo abrir stdin hacia servidor MCP".into()))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| CorvusError::Sandbox("No se pudo abrir stdout desde servidor MCP".into()))?;
    let mut lines = BufReader::new(stdout).lines();

    write_jsonrpc_line(&mut stdin, &init_payload()).await?;
    let _ = read_jsonrpc_response(&mut lines, 1).await?;
    write_jsonrpc_line(&mut stdin, &initialized_notification()).await?;

    Ok((child, stdin, lines))
}

async fn write_jsonrpc_line(stdin: &mut ChildStdin, payload: &Value) -> Result<()> {
    let mut line = serde_json::to_string(payload)
        .map_err(|e| CorvusError::Sandbox(format!("Error serializando JSON-RPC MCP: {e}")))?;
    line.push('\n');
    stdin
        .write_all(line.as_bytes())
        .await
        .map_err(|e| CorvusError::Sandbox(format!("Error escribiendo hacia MCP stdio: {e}")))?;
    stdin
        .flush()
        .await
        .map_err(|e| CorvusError::Sandbox(format!("Error haciendo flush en MCP stdio: {e}")))?;
    Ok(())
}

async fn read_jsonrpc_response(
    lines: &mut Lines<BufReader<ChildStdout>>,
    expected_id: u64,
) -> Result<Value> {
    while let Some(line) = lines
        .next_line()
        .await
        .map_err(|e| CorvusError::Sandbox(format!("Error leyendo salida de MCP stdio: {e}")))?
    {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        let Some(obj) = val.as_object() else {
            continue;
        };
        if obj.get("id").and_then(Value::as_u64) != Some(expected_id) {
            continue;
        }
        if let Some(err) = obj.get("error") {
            return Err(CorvusError::Sandbox(format!("Error JSON-RPC MCP: {err}")));
        }
        return Ok(obj.get("result").cloned().unwrap_or(Value::Null));
    }

    Err(CorvusError::Sandbox(
        "El servidor MCP stdio cerró stdout sin responder".to_string(),
    ))
}

async fn probe_stdio(
    command: &str,
    args: &[String],
    env: &HashMap<String, String>,
) -> Result<Value> {
    let (mut child, mut stdin, mut lines) = spawn_stdio_session(command, args, env).await?;
    let req = json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {} });
    let res = async {
        write_jsonrpc_line(&mut stdin, &req).await?;
        read_jsonrpc_response(&mut lines, 2).await
    }
    .await;
    drop(stdin);
    let _ = child.kill().await;
    res
}

async fn call_stdio(
    command: &str,
    args: &[String],
    env: &HashMap<String, String>,
    raw_tool_name: &str,
    arguments: Value,
) -> Result<Value> {
    let (mut child, mut stdin, mut lines) = spawn_stdio_session(command, args, env).await?;
    let req = json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/call",
        "params": {
            "name": raw_tool_name,
            "arguments": arguments
        }
    });
    let res = async {
        write_jsonrpc_line(&mut stdin, &req).await?;
        read_jsonrpc_response(&mut lines, 2).await
    }
    .await;
    drop(stdin);
    let _ = child.kill().await;
    res
}

async fn build_mcp_http_client(
    url: &str,
    headers: &HashMap<String, String>,
) -> Result<(reqwest::Client, HeaderMap, reqwest::Url)> {
    let parsed_url = reqwest::Url::parse(url.trim()).map_err(|e| {
        CorvusError::Config(format!("URL de servidor MCP HTTP inválida '{url}': {e}"))
    })?;
    if !parsed_url.username().is_empty() || parsed_url.password().is_some() {
        return Err(CorvusError::PolicyDenied(format!(
            "URL de servidor MCP HTTP '{url}' no puede contener credenciales incrustadas"
        )));
    }
    let raw_host = parsed_url
        .host_str()
        .filter(|h| !h.is_empty())
        .ok_or_else(|| {
            CorvusError::PolicyDenied(format!(
                "URL de servidor MCP HTTP '{url}' no contiene un host válido"
            ))
        })?;
    let clean_host = raw_host
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(raw_host);
    let is_explicit_loopback = clean_host == "127.0.0.1"
        || clean_host.eq_ignore_ascii_case("localhost")
        || clean_host == "::1";

    match parsed_url.scheme() {
        "https" => {}
        "http" if is_explicit_loopback => {}
        scheme => {
            return Err(CorvusError::PolicyDenied(format!(
                "Esquema '{scheme}' no permitido para MCP HTTP '{url}' (se requiere https:// o loopback explícito)"
            )));
        }
    }

    let port = parsed_url.port_or_known_default().ok_or_else(|| {
        CorvusError::PolicyDenied(format!(
            "No se pudo determinar el puerto de salida para MCP HTTP '{url}'"
        ))
    })?;

    let validated_addr = corvus_sandbox::proxy::resolve_and_validate_egress_addr(
        clean_host,
        port,
        is_explicit_loopback,
    )
    .await
    .map_err(CorvusError::PolicyDenied)?;

    let mut header_map = HeaderMap::new();
    header_map.insert(
        HeaderName::from_static("accept"),
        HeaderValue::from_static("application/json, text/event-stream"),
    );
    header_map.insert(
        HeaderName::from_static("content-type"),
        HeaderValue::from_static("application/json"),
    );
    for (k, v) in headers {
        let name = HeaderName::from_bytes(k.trim().as_bytes()).map_err(|e| {
            CorvusError::Config(format!("Nombre de cabecera MCP HTTP inválido '{k}': {e}"))
        })?;
        let val = HeaderValue::from_str(v.trim()).map_err(|e| {
            CorvusError::Config(format!(
                "Valor de cabecera MCP HTTP inválido para '{k}': {e}"
            ))
        })?;
        header_map.insert(name, val);
    }

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(MCP_CALL_TIMEOUT_SECS))
        .redirect(reqwest::redirect::Policy::none())
        .resolve(clean_host, validated_addr)
        .build()
        .map_err(|e| CorvusError::Sandbox(format!("Error construyendo cliente MCP HTTP: {e}")))?;
    Ok((client, header_map, parsed_url))
}

async fn post_mcp_http(
    client: &reqwest::Client,
    url: &reqwest::Url,
    headers: &HeaderMap,
    session_id: Option<&str>,
    payload: &Value,
    expected_id: Option<u64>,
) -> Result<(Option<String>, Value)> {
    let mut req = client
        .post(url.clone())
        .headers(headers.clone())
        .json(payload);
    if let Some(sid) = session_id {
        req = req.header("Mcp-Session-Id", sid);
    }
    let resp = req
        .send()
        .await
        .map_err(|e| CorvusError::Sandbox(format!("Error conectando con MCP HTTP '{url}': {e}")))?;

    let status = resp.status();
    let new_sid = resp
        .headers()
        .get("mcp-session-id")
        .and_then(|v| v.to_str().ok())
        .map(ToString::to_string);
    let ctype = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    let body = resp.text().await.unwrap_or_default();

    if !status.is_success() {
        return Err(CorvusError::Sandbox(format!(
            "Servidor MCP HTTP '{url}' respondió HTTP {status}: {body}"
        )));
    }

    let Some(exp_id) = expected_id else {
        return Ok((new_sid, Value::Null));
    };

    let result = parse_mcp_http_payload(&ctype, &body, exp_id)?;
    Ok((new_sid, result))
}

fn parse_mcp_http_payload(content_type: &str, body: &str, expected_id: u64) -> Result<Value> {
    let mut candidate = None;
    if content_type.contains("text/event-stream") || body.lines().any(|l| l.starts_with("data:")) {
        for line in body.lines() {
            let trimmed = line.trim();
            let Some(data_str) = trimmed.strip_prefix("data:") else {
                continue;
            };
            let json_part = data_str.trim();
            if json_part.is_empty() || json_part == "[DONE]" {
                continue;
            }
            if let Ok(val) = serde_json::from_str::<Value>(json_part) {
                if val.get("id").and_then(Value::as_u64) == Some(expected_id) {
                    candidate = Some(val);
                    break;
                }
                if candidate.is_none() {
                    candidate = Some(val);
                }
            }
        }
    } else {
        candidate = Some(serde_json::from_str::<Value>(body).map_err(|e| {
            CorvusError::Sandbox(format!(
                "Respuesta JSON inválida del servidor MCP HTTP: {e}"
            ))
        })?);
    }

    let Some(val) = candidate else {
        return Err(CorvusError::Sandbox(
            "Respuesta vacía o sin evento JSON del servidor MCP HTTP".to_string(),
        ));
    };

    if let Some(err) = val.get("error") {
        return Err(CorvusError::Sandbox(format!(
            "Error JSON-RPC MCP HTTP: {err}"
        )));
    }

    Ok(val.get("result").cloned().unwrap_or(Value::Null))
}

async fn init_http_session(
    client: &reqwest::Client,
    url: &reqwest::Url,
    headers: &HeaderMap,
) -> Result<Option<String>> {
    let (sid, _) = post_mcp_http(client, url, headers, None, &init_payload(), Some(1)).await?;
    let _ = post_mcp_http(
        client,
        url,
        headers,
        sid.as_deref(),
        &initialized_notification(),
        None,
    )
    .await;
    Ok(sid)
}

async fn probe_http(url: &str, headers: &HashMap<String, String>) -> Result<Value> {
    let (client, header_map, parsed_url) = build_mcp_http_client(url, headers).await?;
    let sid = init_http_session(&client, &parsed_url, &header_map).await?;
    let req = json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {} });
    let (_, result) = post_mcp_http(
        &client,
        &parsed_url,
        &header_map,
        sid.as_deref(),
        &req,
        Some(2),
    )
    .await?;
    Ok(result)
}

async fn call_http(
    url: &str,
    headers: &HashMap<String, String>,
    raw_tool_name: &str,
    arguments: Value,
) -> Result<Value> {
    let (client, header_map, parsed_url) = build_mcp_http_client(url, headers).await?;
    let sid = init_http_session(&client, &parsed_url, &header_map).await?;
    let req = json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/call",
        "params": {
            "name": raw_tool_name,
            "arguments": arguments
        }
    });
    let (_, result) = post_mcp_http(
        &client,
        &parsed_url,
        &header_map,
        sid.as_deref(),
        &req,
        Some(2),
    )
    .await?;
    Ok(result)
}

fn parse_discovered_tools(server_id: &str, result: &Value) -> Vec<McpDiscoveredTool> {
    let mut out = Vec::new();
    let Some(arr) = result.get("tools").and_then(Value::as_array) else {
        return out;
    };

    for item in arr {
        let Some(name) = item
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let description = item
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        let parameters_schema = item
            .get("inputSchema")
            .or_else(|| item.get("parameters"))
            .filter(|v| v.is_object())
            .cloned()
            .unwrap_or_else(|| json!({ "type": "object", "properties": {} }));

        out.push(McpDiscoveredTool {
            name: name.to_string(),
            namespaced_name: namespaced_mcp_tool_name(server_id, name),
            description,
            parameters_schema,
        });
    }
    out
}

fn extract_mcp_call_text(result: &Value) -> String {
    let is_err = result.get("isError").and_then(Value::as_bool) == Some(true);
    let mut chunks = Vec::new();
    if let Some(items) = result.get("content").and_then(Value::as_array) {
        for item in items {
            if let Some(txt) = item.get("text").and_then(Value::as_str) {
                chunks.push(txt.to_string());
            } else {
                chunks.push(item.to_string());
            }
        }
    }
    let mut body = if chunks.is_empty() {
        serde_json::to_string_pretty(result).unwrap_or_else(|_| result.to_string())
    } else {
        chunks.join("\n")
    };
    if is_err && !body.starts_with("ERROR MCP") {
        body = format!("ERROR MCP: {body}");
    }
    if body.chars().count() > MAX_MCP_RESULT_CHARS {
        let idx = body
            .char_indices()
            .nth(MAX_MCP_RESULT_CHARS)
            .map_or(body.len(), |(pos, _)| pos);
        body.truncate(idx);
    }
    body
}

/// Parsea configuraciones JSON estilo Claude Desktop / Cursor / VS Code (`{"mcpServers": {...}}`).
pub fn parse_mcp_servers_json(raw_json: &str) -> Result<Vec<McpServerConfig>> {
    let parsed: Value = serde_json::from_str(raw_json)
        .map_err(|e| CorvusError::Config(format!("JSON MCP inválido: {e}")))?;

    let servers_map: &Map<String, Value> = parsed
        .get("mcpServers")
        .or_else(|| parsed.get("servers"))
        .and_then(Value::as_object)
        .or_else(|| parsed.as_object())
        .ok_or_else(|| {
            CorvusError::Config("Se esperaba un objeto con 'mcpServers' o servidores".to_string())
        })?;

    let mut out = Vec::new();
    for (name, spec) in servers_map {
        let Some(obj) = spec.as_object() else {
            return Err(CorvusError::Config(format!(
                "La entrada MCP '{name}' debe ser un objeto JSON"
            )));
        };

        let transport = if let Some(command) = obj.get("command").and_then(Value::as_str) {
            let args: Vec<String> = obj
                .get("args")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(ToString::to_string)
                        .collect()
                })
                .unwrap_or_default();
            let env: HashMap<String, String> = obj
                .get("env")
                .and_then(Value::as_object)
                .map(|map| {
                    map.iter()
                        .filter_map(|(k, v)| v.as_str().map(|vs| (k.clone(), vs.to_string())))
                        .collect()
                })
                .unwrap_or_default();
            McpTransport::Stdio {
                command: command.to_string(),
                args,
                env,
            }
        } else if let Some(url) = obj.get("url").and_then(Value::as_str) {
            let headers: HashMap<String, String> = obj
                .get("headers")
                .and_then(Value::as_object)
                .map(|map| {
                    map.iter()
                        .filter_map(|(k, v)| v.as_str().map(|vs| (k.clone(), vs.to_string())))
                        .collect()
                })
                .unwrap_or_default();
            McpTransport::Http {
                url: url.to_string(),
                headers,
            }
        } else {
            return Err(CorvusError::Config(format!(
                "Servidor MCP '{name}' debe especificar 'command' (stdio) o 'url' (http)"
            )));
        };

        out.push(McpServerConfig {
            id: sanitize_mcp_identifier(name),
            name: name.clone(),
            enabled: true,
            transport,
            discovered_tools: Vec::new(),
            last_error: None,
        });
    }

    if out.is_empty() {
        return Err(CorvusError::Config(
            "El JSON no contiene ningún servidor MCP".to_string(),
        ));
    }

    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn mcp_http_rejects_ssrf_metadata_private_ips_and_non_loopback_http() {
        for bad_url in [
            "http://169.254.169.254/mcp",
            "https://169.254.169.254/mcp",
            "http://10.0.0.1/mcp",
            "https://10.0.0.1/mcp",
            "https://192.168.1.10/mcp",
            "https://[::ffff:127.0.0.1]/mcp",
            "http://example.com/mcp",
            "file:///etc/passwd",
        ] {
            let cfg = McpServerConfig {
                id: "ssrf".to_string(),
                name: "SSRF".to_string(),
                enabled: true,
                transport: McpTransport::Http {
                    url: bad_url.to_string(),
                    headers: HashMap::new(),
                },
                discovered_tools: Vec::new(),
                last_error: None,
            };
            let err = McpClient::probe_tools(&cfg)
                .await
                .expect_err(&format!("debe rechazar URL SSRF '{bad_url}'"));
            assert!(
                matches!(err, CorvusError::PolicyDenied(_)),
                "esperaba PolicyDenied para '{bad_url}', obtenido: {err:?}"
            );
        }
    }

    #[tokio::test]
    async fn mcp_http_does_not_follow_redirects() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let srv = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 2048];
            let _ = stream.read(&mut buf).await;
            let resp = "HTTP/1.1 302 Found\r\nLocation: http://169.254.169.254/latest/meta-data\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
            let _ = stream.write_all(resp.as_bytes()).await;
        });

        let cfg = McpServerConfig {
            id: "redir".to_string(),
            name: "Redir".to_string(),
            enabled: true,
            transport: McpTransport::Http {
                url: format!("http://{addr}/mcp"),
                headers: HashMap::new(),
            },
            discovered_tools: Vec::new(),
            last_error: None,
        };
        let err = McpClient::probe_tools(&cfg)
            .await
            .expect_err("no debe seguir redirect 302");
        assert!(err.to_string().contains("302"));
        srv.await.unwrap();
    }
}
