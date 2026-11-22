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
        self.data.clone()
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
                    let rendered = render_template_str(tpl, &call.arguments);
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
                let rendered_url = render_template_str(url_template, &call.arguments);
                if !(rendered_url.starts_with("http://") || rendered_url.starts_with("https://")) {
                    return Err(CorvusError::PolicyDenied(format!(
                        "URL inválida en tool HTTP '{}': {rendered_url}",
                        custom.name
                    )));
                }
                let client = reqwest::Client::builder()
                    .timeout(std::time::Duration::from_secs(HTTP_TOOL_TIMEOUT_SECS))
                    .build()
                    .map_err(|e| CorvusError::Sandbox(format!("Error HTTP client: {e}")))?;

                let parsed_method = method.trim().to_ascii_uppercase();
                let mut req_builder = match parsed_method.as_str() {
                    "POST" => client.post(&rendered_url).json(&call.arguments),
                    "PUT" => client.put(&rendered_url).json(&call.arguments),
                    "PATCH" => client.patch(&rendered_url).json(&call.arguments),
                    "DELETE" => client.delete(&rendered_url),
                    _ => client.get(&rendered_url),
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
    let mut out = String::with_capacity(tpl.len());
    let mut rest = tpl;
    while let Some(start) = rest.find("{{") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        if let Some(end) = after.find("}}") {
            let key = after[..end].trim();
            if let Some(val) = args.get(key) {
                match val {
                    Value::String(s) => out.push_str(s),
                    Value::Number(n) => out.push_str(&n.to_string()),
                    Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
                    Value::Null => {}
                    other => out.push_str(&other.to_string()),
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
