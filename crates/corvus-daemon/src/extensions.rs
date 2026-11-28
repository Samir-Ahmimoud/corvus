//! Gestor persistente de herramientas personalizadas y servidores MCP externos (`0o600`).

use std::fs::{self, Permissions};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use corvus_core::{
    CorvusError, CustomToolConfig, CustomToolKind, ExtensionsSnapshot, McpServerConfig,
    McpTransport, NetworkPolicy, ResourceLimits, Result, SandboxExecRequest, SandboxProvider,
    ToolCallRequest, ToolDefinition,
};
use corvus_orchestrator::{McpClient, parse_mcp_servers_json, sanitize_mcp_identifier};
use serde_json::{Value, json};
use tokio::sync::RwLock;
use tracing::warn;

const BUILTIN_TOOL_NAMES: &[&str] = &[
    "read_file",
    "write_file",
    "list_files",
    "run_in_sandbox",
    "git_diff",
];
const HTTP_TOOL_TIMEOUT_SECS: u64 = 30;
const MAX_EXTENSION_OUTPUT_CHARS: usize = 12_000;
const REDACTED_HEADER_VALUE: &str = "***";

/// Objetivo resuelto para ejecutar una extensión sin retener el candado `RwLock`.
#[derive(Debug, Clone)]
pub enum ExtensionExecTarget {
    Custom(CustomToolConfig),
    Mcp {
        server: McpServerConfig,
        raw_tool_name: String,
    },
}

/// Almacén persistente (`extensions.json`) de servidores MCP y tools personalizadas.
#[derive(Debug)]
pub struct ExtensionsManager {
    storage_path: Option<PathBuf>,
    data: ExtensionsSnapshot,
}

impl ExtensionsManager {
    /// Abre o inicializa el archivo `extensions.json` en `path` (`0o600`).
    #[must_use]
    pub fn open(path: impl Into<PathBuf>) -> Self {
        let storage_path = path.into();
        if let Ok(raw) = fs::read_to_string(&storage_path)
            && let Ok(loaded) = serde_json::from_str::<ExtensionsSnapshot>(&raw)
        {
            enforce_private_storage_permissions(&storage_path);
            return Self {
                storage_path: Some(storage_path),
                data: loaded,
            };
        }

        let mgr = Self {
            storage_path: Some(storage_path),
            data: ExtensionsSnapshot::default(),
        };
        if let Err(err) = mgr.save() {
            warn!("No se pudo inicializar archivo extensions.json: {err}");
        }
        mgr
    }

    /// Crea un gestor en memoria para tests unitarios.
    #[must_use]
    pub fn open_in_memory() -> Self {
        Self {
            storage_path: None,
            data: ExtensionsSnapshot::default(),
        }
    }

    fn save(&self) -> Result<()> {
        let Some(path) = &self.storage_path else {
            return Ok(());
        };
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
            let _ = fs::set_permissions(parent, Permissions::from_mode(0o700));
        }
        let body = serde_json::to_string_pretty(&self.data).map_err(|e| {
            CorvusError::Storage(format!("Error serializando extensions.json: {e}"))
        })?;
        fs::write(path, body)?;
        fs::set_permissions(path, Permissions::from_mode(0o600))?;
        Ok(())
    }

    #[must_use]
    pub fn snapshot(&self) -> ExtensionsSnapshot {
        let mut snap = self.data.clone();
        for srv in &mut snap.mcp_servers {
            if let McpTransport::Http { headers, .. } = &mut srv.transport {
                redact_headers(headers);
            }
        }
        for tool in &mut snap.custom_tools {
            if let CustomToolKind::HttpEndpoint { headers, .. } = &mut tool.kind {
                redact_headers(headers);
            }
        }
        snap
    }

    /// Registra o actualiza un servidor MCP conservando tools descubiertas previas si no se pasan nuevas.
    pub fn upsert_mcp_server(&mut self, mut server: McpServerConfig) -> Result<McpServerConfig> {
        let clean_id = sanitize_mcp_identifier(if server.id.trim().is_empty() {
            &server.name
        } else {
            &server.id
        });
        if server.name.trim().is_empty() {
            server.name = clean_id.clone();
        }
        server.id = clean_id.clone();

        match &server.transport {
            McpTransport::Stdio { command, .. } if command.trim().is_empty() => {
                return Err(CorvusError::Config(
                    "El servidor MCP stdio requiere un comando no vacío".to_string(),
                ));
            }
            McpTransport::Http { url, .. }
                if !(url.trim().starts_with("http://") || url.trim().starts_with("https://")) =>
            {
                return Err(CorvusError::Config(
                    "La URL del servidor MCP HTTP debe comenzar por http:// o https://".to_string(),
                ));
            }
            _ => {}
        }

        if let McpTransport::Http { headers, .. } = &mut server.transport {
            let prev_headers = self
                .data
                .mcp_servers
                .iter()
                .find(|s| s.id == clean_id)
                .and_then(|prev| match &prev.transport {
                    McpTransport::Http { headers, .. } => Some(headers),
                    _ => None,
                });
            preserve_redacted_headers(headers, prev_headers);
        }

        if server.discovered_tools.is_empty()
            && let Some(prev) = self.data.mcp_servers.iter().find(|s| s.id == clean_id)
            && prev.transport == server.transport
        {
            server.discovered_tools = prev.discovered_tools.clone();
            server.last_error = prev.last_error.clone();
        }

        if let Some(slot) = self.data.mcp_servers.iter_mut().find(|s| s.id == clean_id) {
            *slot = server.clone();
        } else {
            self.data.mcp_servers.push(server.clone());
        }
        self.save()?;
        Ok(server)
    }

    pub fn delete_mcp_server(&mut self, id: &str) -> Result<()> {
        let before = self.data.mcp_servers.len();
        self.data.mcp_servers.retain(|s| s.id != id.trim());
        if self.data.mcp_servers.len() == before {
            return Err(CorvusError::NotFound(format!(
                "Servidor MCP '{id}' no encontrado"
            )));
        }
        self.save()
    }

    pub fn import_mcp_json(&mut self, raw_json: &str) -> Result<Vec<McpServerConfig>> {
        let parsed = parse_mcp_servers_json(raw_json)?;
        let mut imported = Vec::with_capacity(parsed.len());
        for srv in parsed {
            imported.push(self.upsert_mcp_server(srv)?);
        }
        Ok(imported)
    }

    /// Registra o actualiza una herramienta personalizada protegiendo los nombres reservados del núcleo.
    pub fn upsert_custom_tool(&mut self, mut tool: CustomToolConfig) -> Result<CustomToolConfig> {
        let clean_name = sanitize_mcp_identifier(&tool.name);
        if BUILTIN_TOOL_NAMES.contains(&clean_name.as_str()) {
            return Err(CorvusError::Config(format!(
                "El nombre '{clean_name}' está reservado para una herramienta nativa de Corvus"
            )));
        }
        if clean_name.starts_with("mcp__") {
            return Err(CorvusError::Config(
                "El prefijo 'mcp__' está reservado para herramientas descubiertas de MCP"
                    .to_string(),
            ));
        }
        tool.name = clean_name.clone();
        if tool.id.trim().is_empty() {
            tool.id = clean_name;
        } else {
            tool.id = sanitize_mcp_identifier(&tool.id);
        }
        if tool.description.trim().is_empty() {
            return Err(CorvusError::Config(
                "La herramienta personalizada requiere una descripción clara para el modelo"
                    .to_string(),
            ));
        }

        match &tool.kind {
            CustomToolKind::SandboxCommand { command, .. } if command.trim().is_empty() => {
                return Err(CorvusError::Config(
                    "SandboxCommand requiere un ejecutable base en 'command'".to_string(),
                ));
            }
            CustomToolKind::HttpEndpoint { url_template, .. }
                if !(url_template.trim().starts_with("http://")
                    || url_template.trim().starts_with("https://")) =>
            {
                return Err(CorvusError::Config(
                    "HttpEndpoint requiere una URL que comience por http:// o https://".to_string(),
                ));
            }
            _ => {}
        }

        if !tool.parameters_schema.is_object() {
            tool.parameters_schema = json!({ "type": "object", "properties": {} });
        }

        let target_id = tool.id.clone();
        if let CustomToolKind::HttpEndpoint { headers, .. } = &mut tool.kind {
            let prev_headers = self
                .data
                .custom_tools
                .iter()
                .find(|t| t.id == target_id)
                .and_then(|prev| match &prev.kind {
                    CustomToolKind::HttpEndpoint { headers, .. } => Some(headers),
                    _ => None,
                });
            preserve_redacted_headers(headers, prev_headers);
        }

        if let Some(slot) = self
            .data
            .custom_tools
            .iter_mut()
            .find(|t| t.id == target_id)
        {
            *slot = tool.clone();
        } else {
            self.data.custom_tools.push(tool.clone());
        }
        self.save()?;
        Ok(tool)
    }

    pub fn delete_custom_tool(&mut self, id: &str) -> Result<()> {
        let before = self.data.custom_tools.len();
        self.data
            .custom_tools
            .retain(|t| t.id != id.trim() && t.name != id.trim());
        if self.data.custom_tools.len() == before {
            return Err(CorvusError::NotFound(format!(
                "Herramienta personalizada '{id}' no encontrada"
            )));
        }
        self.save()
    }

    /// Devuelve definiciones LLM para todas las tools personalizadas y MCP habilitadas.
    #[must_use]
    pub fn tool_definitions(&self) -> Vec<ToolDefinition> {
        let mut out = Vec::new();
        for ct in &self.data.custom_tools {
            if !ct.enabled {
                continue;
            }
            out.push(ToolDefinition {
                name: ct.name.clone(),
                description: ct.description.clone(),
                parameters_schema: ct.parameters_schema.clone(),
                essential: true,
            });
        }
        for srv in &self.data.mcp_servers {
            if !srv.enabled {
                continue;
            }
            for dt in &srv.discovered_tools {
                let desc = if dt.description.is_empty() {
                    format!("Herramienta '{}' del servidor MCP '{}'", dt.name, srv.name)
                } else {
                    format!("[MCP: {}] {}", srv.name, dt.description)
                };
                out.push(ToolDefinition {
                    name: dt.namespaced_name.clone(),
                    description: desc,
                    parameters_schema: dt.parameters_schema.clone(),
                    essential: false,
                });
            }
        }
        out
    }

    #[must_use]
    pub fn resolve_execution_target(&self, call_name: &str) -> Option<ExtensionExecTarget> {
        if let Some(ct) = self
            .data
            .custom_tools
            .iter()
            .find(|t| t.enabled && t.name == call_name)
        {
            return Some(ExtensionExecTarget::Custom(ct.clone()));
        }
        for srv in &self.data.mcp_servers {
            if !srv.enabled {
                continue;
            }
            if let Some(dt) = srv
                .discovered_tools
                .iter()
                .find(|d| d.namespaced_name == call_name)
            {
                return Some(ExtensionExecTarget::Mcp {
                    server: srv.clone(),
                    raw_tool_name: dt.name.clone(),
                });
            }
        }
        None
    }

    #[must_use]
    pub fn target_needs_checkpoint(target: &ExtensionExecTarget) -> bool {
        match target {
            ExtensionExecTarget::Custom(ct) => {
                matches!(ct.kind, CustomToolKind::SandboxCommand { .. })
            }
            ExtensionExecTarget::Mcp { server, .. } => {
                matches!(server.transport, McpTransport::Stdio { .. })
            }
        }
    }
}

/// Realiza `tools/list` sobre un servidor MCP y persiste las herramientas descubiertas.
pub async fn probe_and_update_mcp_server(
    extensions: &Arc<RwLock<ExtensionsManager>>,
    server_id: &str,
) -> Result<McpServerConfig> {
    let server = {
        let guard = extensions.read().await;
        guard
            .data
            .mcp_servers
            .iter()
            .find(|s| s.id == server_id.trim())
            .cloned()
            .ok_or_else(|| {
                CorvusError::NotFound(format!("Servidor MCP '{server_id}' no encontrado"))
            })?
    };

    let probe_res = McpClient::probe_tools(&server).await;
    let mut guard = extensions.write().await;
    let slot = guard
        .data
        .mcp_servers
        .iter_mut()
        .find(|s| s.id == server.id)
        .ok_or_else(|| {
            CorvusError::NotFound(format!("Servidor MCP '{server_id}' no encontrado"))
        })?;

    match probe_res {
        Ok(tools) => {
            slot.discovered_tools = tools;
            slot.last_error = None;
        }
        Err(err) => {
            slot.last_error = Some(err.to_string());
        }
    }
    let updated = slot.clone();
    guard.save()?;
    Ok(updated)
}

/// Ejecuta un objetivo de extensión resuelto (Tool personalizada `Sandbox`/`HTTP` o `McpClient`).
pub async fn execute_extension_target(
    target: ExtensionExecTarget,
    call: &ToolCallRequest,
    worktree_path: &Path,
    sandbox: &Arc<dyn SandboxProvider>,
    network: &NetworkPolicy,
    limits: ResourceLimits,
) -> Result<String> {
    match target {
        ExtensionExecTarget::Mcp {
            server,
            raw_tool_name,
        } => McpClient::call_tool(&server, &raw_tool_name, call.arguments.clone()).await,
        ExtensionExecTarget::Custom(custom) => match &custom.kind {
            CustomToolKind::SandboxCommand {
                command,
                args_template,
            } => {
                let mut args = Vec::with_capacity(args_template.len());
                for tpl in args_template {
                    let is_pure_placeholder =
                        tpl.trim().starts_with("{{") && tpl.trim().ends_with("}}");
                    let rendered = render_template_impl(tpl, &call.arguments, false);
                    if is_pure_placeholder && rendered.trim().is_empty() {
                        continue;
                    }
                    args.push(rendered);
                }
                let req = SandboxExecRequest {
                    worktree_path: worktree_path.to_path_buf(),
                    command: command.trim().to_string(),
                    args,
                    env: std::collections::HashMap::new(),
                    network: network.clone(),
                    limits,
                };
                let out = sandbox.execute(req).await?;
                let mut summary = format!(
                    "exit_code: {}\ntimed_out: {}\ntruncated: {}\nduration_ms: {}",
                    out.exit_code, out.timed_out, out.truncated, out.duration_ms
                );
                if !out.stdout.is_empty() {
                    summary.push_str("\n--- stdout ---\n");
                    summary.push_str(&out.stdout);
                }
                if !out.stderr.is_empty() {
                    summary.push_str("\n--- stderr ---\n");
                    summary.push_str(&out.stderr);
                }
                Ok(truncate_ext_chars(&summary))
            }
            CustomToolKind::HttpEndpoint {
                method,
                url_template,
                headers,
            } => {
                let allowed_hosts = match network {
                    NetworkPolicy::DenyAll => {
                        return Err(CorvusError::PolicyDenied(format!(
                            "Tool HTTP '{}' bloqueada por NetworkPolicy::DenyAll",
                            custom.name
                        )));
                    }
                    NetworkPolicy::Allowlist(hosts) => hosts,
                };

                let rendered_url = render_template_str(url_template, &call.arguments);
                let parsed_url = reqwest::Url::parse(rendered_url.trim()).map_err(|_| {
                    CorvusError::PolicyDenied(format!(
                        "URL inválida en tool HTTP '{}': {rendered_url}",
                        custom.name
                    ))
                })?;

                if !parsed_url.username().is_empty() || parsed_url.password().is_some() {
                    return Err(CorvusError::PolicyDenied(format!(
                        "URL con credenciales incrustadas no permitida en tool HTTP '{}'",
                        custom.name
                    )));
                }

                let raw_host =
                    parsed_url
                        .host_str()
                        .filter(|h| !h.is_empty())
                        .ok_or_else(|| {
                            CorvusError::PolicyDenied(format!(
                                "URL sin host válido en tool HTTP '{}': {rendered_url}",
                                custom.name
                            ))
                        })?;
                let clean_host = raw_host
                    .strip_prefix('[')
                    .and_then(|s| s.strip_suffix(']'))
                    .unwrap_or(raw_host);
                let port = parsed_url.port_or_known_default().ok_or_else(|| {
                    CorvusError::PolicyDenied(format!(
                        "URL sin puerto válido en tool HTTP '{}': {rendered_url}",
                        custom.name
                    ))
                })?;

                if !allowlist_matches_host(allowed_hosts, clean_host) {
                    return Err(CorvusError::PolicyDenied(format!(
                        "Host '{clean_host}' no autorizado por NetworkPolicy::Allowlist en tool HTTP '{}'",
                        custom.name
                    )));
                }

                let is_literal_loopback = clean_host == "127.0.0.1"
                    || clean_host.eq_ignore_ascii_case("localhost")
                    || clean_host == "::1";
                let allow_explicit_loopback = is_literal_loopback
                    && allowed_hosts.iter().any(|entry| {
                        normalize_host_pattern(entry) == clean_host.to_ascii_lowercase()
                    });

                match parsed_url.scheme() {
                    "https" => {}
                    "http" if allow_explicit_loopback => {}
                    scheme => {
                        return Err(CorvusError::PolicyDenied(format!(
                            "Esquema '{scheme}' no permitido en tool HTTP '{}': se requiere https:// o loopback explícito en allowlist",
                            custom.name
                        )));
                    }
                }

                let validated_addr = corvus_sandbox::proxy::resolve_and_validate_egress_addr(
                    clean_host,
                    port,
                    allow_explicit_loopback,
                )
                .await
                .map_err(CorvusError::PolicyDenied)?;

                let client = reqwest::Client::builder()
                    .timeout(std::time::Duration::from_secs(HTTP_TOOL_TIMEOUT_SECS))
                    .redirect(reqwest::redirect::Policy::none())
                    .resolve(clean_host, validated_addr)
                    .build()
                    .map_err(|e| CorvusError::Sandbox(format!("Error HTTP client: {e}")))?;

                let parsed_method = method.trim().to_ascii_uppercase();
                let mut req_builder = match parsed_method.as_str() {
                    "POST" => client.post(parsed_url.clone()).json(&call.arguments),
                    "PUT" => client.put(parsed_url.clone()).json(&call.arguments),
                    "PATCH" => client.patch(parsed_url.clone()).json(&call.arguments),
                    "DELETE" => client.delete(parsed_url.clone()),
                    _ => client.get(parsed_url.clone()),
                };
                for (k, v) in headers {
                    req_builder = req_builder.header(k.as_str(), v.as_str());
                }
                let resp = req_builder.send().await.map_err(|e| {
                    CorvusError::Sandbox(format!("Error llamando endpoint '{}': {e}", rendered_url))
                })?;
                let status = resp.status();
                let body = resp.text().await.unwrap_or_default();
                let combined = format!("HTTP {status}\n{body}");
                Ok(truncate_ext_chars(&combined))
            }
        },
    }
}

fn render_template_str(tpl: &str, args: &Value) -> String {
    render_template_impl(tpl, args, true)
}

fn render_template_impl(tpl: &str, args: &Value, percent_encode: bool) -> String {
    let mut out = String::with_capacity(tpl.len());
    let mut rest = tpl;
    while let Some(start) = rest.find("{{") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        if let Some(end) = after.find("}}") {
            let key = after[..end].trim();
            if let Some(val) = args.get(key) {
                let raw_piece = match val {
                    Value::String(s) => Some(s.clone()),
                    Value::Number(n) => Some(n.to_string()),
                    Value::Bool(b) => Some(if *b {
                        "true".to_string()
                    } else {
                        "false".to_string()
                    }),
                    Value::Null => None,
                    other => Some(other.to_string()),
                };
                if let Some(piece) = raw_piece {
                    if percent_encode {
                        out.push_str(&percent_encode_unreserved(&piece));
                    } else {
                        out.push_str(&piece);
                    }
                }
            }
            rest = &after[end + 2..];
        } else {
            out.push_str("{{");
            rest = after;
        }
    }
    out.push_str(rest);
    out
}

fn percent_encode_unreserved(raw: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(raw.len());
    for &byte in raw.as_bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(byte as char);
        } else {
            out.push('%');
            out.push(HEX[(byte >> 4) as usize] as char);
            out.push(HEX[(byte & 0x0f) as usize] as char);
        }
    }
    out
}

fn enforce_private_storage_permissions(path: &Path) {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
        && let Err(err) = fs::set_permissions(parent, Permissions::from_mode(0o700))
    {
        warn!(
            dir = %parent.display(),
            "No se pudieron reforzar permisos 0o700 en directorio padre de extensions.json: {err}"
        );
    }
    if let Err(err) = fs::set_permissions(path, Permissions::from_mode(0o600)) {
        warn!(
            file = %path.display(),
            "No se pudieron reforzar permisos 0o600 en extensions.json: {err}"
        );
    }
}

fn redact_headers(headers: &mut std::collections::HashMap<String, String>) {
    for val in headers.values_mut() {
        if !val.is_empty() {
            *val = REDACTED_HEADER_VALUE.to_string();
        }
    }
}

fn preserve_redacted_headers(
    incoming: &mut std::collections::HashMap<String, String>,
    previous: Option<&std::collections::HashMap<String, String>>,
) {
    let Some(prev_map) = previous else {
        return;
    };
    for (k, v) in incoming.iter_mut() {
        if v == REDACTED_HEADER_VALUE
            && let Some(prev_val) = prev_map.get(k).or_else(|| {
                prev_map
                    .iter()
                    .find(|(pk, _)| pk.eq_ignore_ascii_case(k))
                    .map(|(_, pv)| pv)
            })
        {
            *v = prev_val.clone();
        }
    }
}

fn normalize_host_pattern(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Some(after_bracket) = trimmed.strip_prefix('[') {
        if let Some(end_bracket) = after_bracket.find(']') {
            let host_part = &after_bracket[..end_bracket];
            let rest = &after_bracket[end_bracket + 1..];
            if rest.is_empty()
                || rest
                    .strip_prefix(':')
                    .is_some_and(|port| port.chars().all(|c| c.is_ascii_digit()))
            {
                return host_part.to_ascii_lowercase();
            }
        }
        return trimmed.to_ascii_lowercase();
    }

    if let Some((host_part, port_part)) = trimmed.split_once(':')
        && !port_part.contains(':')
        && (port_part.is_empty() || port_part.chars().all(|c| c.is_ascii_digit()))
    {
        return host_part.to_ascii_lowercase();
    }

    trimmed.to_ascii_lowercase()
}

fn allowlist_matches_host(allowed_hosts: &[String], target_host: &str) -> bool {
    let target = normalize_host_pattern(target_host);
    if target.is_empty()
        || target.contains('@')
        || target.contains('/')
        || target.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return false;
    }

    allowed_hosts.iter().any(|entry| {
        let pat = normalize_host_pattern(entry);
        if pat.is_empty() || pat == "*" || pat == "*.*" {
            return false;
        }
        if let Some(domain) = pat.strip_prefix("*.") {
            if domain.is_empty()
                || domain.starts_with('.')
                || domain.ends_with('.')
                || domain.contains('*')
                || domain.contains("..")
            {
                return false;
            }
            target.strip_suffix(domain).is_some_and(|prefix| {
                prefix.len() > 1
                    && prefix.ends_with('.')
                    && !prefix.starts_with('.')
                    && !prefix.contains("..")
            })
        } else {
            pat == target
        }
    })
}

fn truncate_ext_chars(raw: &str) -> String {
    if raw.chars().count() <= MAX_EXTENSION_OUTPUT_CHARS {
        return raw.to_string();
    }
    let idx = raw
        .char_indices()
        .nth(MAX_EXTENSION_OUTPUT_CHARS)
        .map_or(raw.len(), |(pos, _)| pos);
    raw[..idx].to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use corvus_core::SandboxExecOutput;
    use std::collections::HashMap;
    use tempfile::TempDir;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    struct DummySandbox;

    #[async_trait]
    impl SandboxProvider for DummySandbox {
        async fn execute(&self, _req: SandboxExecRequest) -> Result<SandboxExecOutput> {
            Ok(SandboxExecOutput {
                exit_code: 0,
                stdout: String::new(),
                stderr: String::new(),
                timed_out: false,
                truncated: false,
                duration_ms: 0,
            })
        }

        fn name(&self) -> &'static str {
            "dummy"
        }

        fn is_available(&self) -> bool {
            true
        }
    }

    #[test]
    fn open_reapplies_0600_and_snapshot_redacts_and_preserves_headers() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path().join("ext");
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("extensions.json");

        let mut mgr = ExtensionsManager::open(&file);
        let mut mcp_headers = HashMap::new();
        mcp_headers.insert("Authorization".to_string(), "Bearer mcp-secret".to_string());
        mcp_headers.insert("X-Empty".to_string(), String::new());
        mgr.upsert_mcp_server(McpServerConfig {
            id: "docs".to_string(),
            name: "Docs".to_string(),
            enabled: true,
            transport: McpTransport::Http {
                url: "https://mcp.example.com/rpc".to_string(),
                headers: mcp_headers,
            },
            discovered_tools: vec![corvus_core::McpDiscoveredTool {
                name: "search".to_string(),
                namespaced_name: "mcp__docs__search".to_string(),
                description: "Search".to_string(),
                parameters_schema: json!({"type": "object"}),
            }],
            last_error: None,
        })
        .unwrap();

        let mut tool_headers = HashMap::new();
        tool_headers.insert("X-Api-Key".to_string(), "tool-secret-123".to_string());
        mgr.upsert_custom_tool(CustomToolConfig {
            id: "fetch_item".to_string(),
            name: "fetch_item".to_string(),
            description: "Fetch item".to_string(),
            enabled: true,
            kind: CustomToolKind::HttpEndpoint {
                method: "GET".to_string(),
                url_template: "https://api.example.com/items/{{id}}".to_string(),
                headers: tool_headers,
            },
            parameters_schema: json!({"type": "object"}),
        })
        .unwrap();

        let snap = mgr.snapshot();
        match &snap.mcp_servers[0].transport {
            McpTransport::Http { headers, .. } => {
                assert_eq!(
                    headers.get("Authorization").map(String::as_str),
                    Some("***")
                );
                assert_eq!(headers.get("X-Empty").map(String::as_str), Some(""));
            }
            _ => panic!("esperaba Http"),
        }
        match &snap.custom_tools[0].kind {
            CustomToolKind::HttpEndpoint { headers, .. } => {
                assert_eq!(headers.get("X-Api-Key").map(String::as_str), Some("***"));
            }
            _ => panic!("esperaba HttpEndpoint"),
        }

        // Upsert enviando "***" debe preservar los secretos previos (y discovered_tools).
        let mut incoming_mcp_headers = HashMap::new();
        incoming_mcp_headers.insert("Authorization".to_string(), "***".to_string());
        incoming_mcp_headers.insert("X-New".to_string(), "plain-val".to_string());
        let saved_mcp = mgr
            .upsert_mcp_server(McpServerConfig {
                id: "docs".to_string(),
                name: "Docs".to_string(),
                enabled: true,
                transport: McpTransport::Http {
                    url: "https://mcp.example.com/rpc".to_string(),
                    headers: incoming_mcp_headers,
                },
                discovered_tools: vec![],
                last_error: None,
            })
            .unwrap();
        match &saved_mcp.transport {
            McpTransport::Http { headers, .. } => {
                assert_eq!(
                    headers.get("Authorization").map(String::as_str),
                    Some("Bearer mcp-secret")
                );
                assert_eq!(headers.get("X-New").map(String::as_str), Some("plain-val"));
            }
            _ => panic!("esperaba Http"),
        }

        let mut incoming_tool_headers = HashMap::new();
        incoming_tool_headers.insert("X-Api-Key".to_string(), "***".to_string());
        let saved_tool = mgr
            .upsert_custom_tool(CustomToolConfig {
                id: "fetch_item".to_string(),
                name: "fetch_item".to_string(),
                description: "Fetch item v2".to_string(),
                enabled: true,
                kind: CustomToolKind::HttpEndpoint {
                    method: "GET".to_string(),
                    url_template: "https://api.example.com/items/{{id}}".to_string(),
                    headers: incoming_tool_headers,
                },
                parameters_schema: json!({"type": "object"}),
            })
            .unwrap();
        match &saved_tool.kind {
            CustomToolKind::HttpEndpoint { headers, .. } => {
                assert_eq!(
                    headers.get("X-Api-Key").map(String::as_str),
                    Some("tool-secret-123")
                );
            }
            _ => panic!("esperaba HttpEndpoint"),
        }

        // Re-apertura debe re-aplicar 0o600 y 0o700.
        drop(mgr);
        fs::set_permissions(&dir, Permissions::from_mode(0o755)).unwrap();
        fs::set_permissions(&file, Permissions::from_mode(0o644)).unwrap();
        let reopened = ExtensionsManager::open(&file);
        assert_eq!(
            fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            fs::metadata(&file).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let snap2 = reopened.snapshot();
        match &snap2.custom_tools[0].kind {
            CustomToolKind::HttpEndpoint { headers, .. } => {
                assert_eq!(headers.get("X-Api-Key").map(String::as_str), Some("***"));
            }
            _ => panic!("esperaba HttpEndpoint"),
        }
    }

    #[test]
    fn render_template_str_percent_encodes_outside_rfc3986_unreserved() {
        let rendered = render_template_str(
            "https://api.example.com/items/{{id}}?q={{q}}&safe={{safe}}",
            &json!({
                "id": "a/b?x=1#frag",
                "q": "hello world&admin=1",
                "safe": "AZaz09-._~"
            }),
        );
        assert_eq!(
            rendered,
            "https://api.example.com/items/a%2Fb%3Fx%3D1%23frag?q=hello%20world%26admin%3D1&safe=AZaz09-._~"
        );
    }

    #[tokio::test]
    async fn http_endpoint_enforces_network_policy_ssrf_and_no_redirects() {
        let sandbox: Arc<dyn SandboxProvider> = Arc::new(DummySandbox);
        let tmp = TempDir::new().unwrap();

        let metadata_target = ExtensionExecTarget::Custom(CustomToolConfig {
            id: "meta".to_string(),
            name: "meta".to_string(),
            description: "Meta".to_string(),
            enabled: true,
            kind: CustomToolKind::HttpEndpoint {
                method: "GET".to_string(),
                url_template: "http://169.254.169.254/latest/meta-data".to_string(),
                headers: HashMap::new(),
            },
            parameters_schema: json!({"type": "object"}),
        });
        let call = ToolCallRequest {
            id: "c1".to_string(),
            name: "meta".to_string(),
            arguments: json!({}),
        };

        let deny_err = execute_extension_target(
            metadata_target.clone(),
            &call,
            tmp.path(),
            &sandbox,
            &NetworkPolicy::DenyAll,
            ResourceLimits::default(),
        )
        .await
        .expect_err("DenyAll debe bloquear HttpEndpoint");
        assert!(matches!(deny_err, CorvusError::PolicyDenied(_)));

        let meta_err = execute_extension_target(
            metadata_target,
            &call,
            tmp.path(),
            &sandbox,
            &NetworkPolicy::Allowlist(vec!["169.254.169.254".to_string()]),
            ResourceLimits::default(),
        )
        .await
        .expect_err("169.254.169.254 debe rechazarse incluso en allowlist");
        assert!(matches!(meta_err, CorvusError::PolicyDenied(_)));

        // Servidor mock loopback para verificar allowlist + percent-encoding + no redirects.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 2048];
            let n = stream.read(&mut buf).await.unwrap();
            let req = String::from_utf8_lossy(&buf[..n]).into_owned();
            assert!(req.starts_with("GET /items/a%2Fb HTTP/1.1"), "req: {req}");
            let body = "loopback-ok";
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes()).await;
        });

        let ok_target = ExtensionExecTarget::Custom(CustomToolConfig {
            id: "loop".to_string(),
            name: "loop".to_string(),
            description: "Loopback test".to_string(),
            enabled: true,
            kind: CustomToolKind::HttpEndpoint {
                method: "GET".to_string(),
                url_template: format!("http://{addr}/items/{{{{id}}}}"),
                headers: HashMap::new(),
            },
            parameters_schema: json!({"type": "object"}),
        });
        let ok_call = ToolCallRequest {
            id: "c2".to_string(),
            name: "loop".to_string(),
            arguments: json!({"id": "a/b"}),
        };
        let out = execute_extension_target(
            ok_target,
            &ok_call,
            tmp.path(),
            &sandbox,
            &NetworkPolicy::Allowlist(vec!["127.0.0.1".to_string()]),
            ResourceLimits::default(),
        )
        .await
        .expect("loopback explícito en allowlist debe funcionar");
        assert!(out.contains("HTTP 200 OK"));
        assert!(out.contains("loopback-ok"));
        srv.await.unwrap();
    }
}
