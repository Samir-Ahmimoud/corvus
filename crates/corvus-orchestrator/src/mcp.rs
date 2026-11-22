//! Servidor MCP (*Model Context Protocol*) JSON-RPC 2.0 interno de `corvus`.

use std::path::PathBuf;
use std::str::FromStr;
use std::sync::Arc;

use async_trait::async_trait;
use corvus_core::{
    CheckpointInfo, DiffSummary, GraphStats, MemoryNodeSummary, Result, SessionId, SkillExecOutput,
    SkillRecord, SkillStatus,
};
use serde::Serialize;
use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

const JSONRPC_PARSE_ERROR: i64 = -32700;
const JSONRPC_INVALID_REQUEST: i64 = -32600;
const JSONRPC_METHOD_NOT_FOUND: i64 = -32601;
const JSONRPC_INVALID_PARAMS: i64 = -32602;
const MCP_RESOURCE_NOT_FOUND: i64 = -32002;
const MCP_PROTOCOL_VERSION: &str = "2024-11-05";

/// Contrato que desacopla [`McpServer`] del estado concreto de `corvusd`.
#[async_trait]
pub trait McpBackend: Send + Sync {
    /// Consulta nodos relevantes en el Context Graph para un repositorio.
    async fn memory_query(
        &self,
        repo_path: PathBuf,
        query: String,
        max_nodes: usize,
    ) -> Result<Vec<MemoryNodeSummary>>;

    /// Inserta un nodo de memoria (de proyecto o global) en el Context Graph.
    async fn memory_add(
        &self,
        repo_path: Option<PathBuf>,
        global: bool,
        title: String,
        summary: String,
        body: String,
    ) -> Result<MemoryNodeSummary>;

    /// Lista todas las skills registradas en el almacén Zero-Trust.
    async fn skill_list(&self) -> Result<Vec<SkillRecord>>;

    /// Ejecuta una skill activa con su entrada y sesión opcional.
    async fn skill_run(
        &self,
        name: String,
        input: String,
        session_id: Option<SessionId>,
    ) -> Result<SkillExecOutput>;

    /// Obtiene el diff consolidado del worktree asociado a una sesión.
    async fn diff_get(&self, session_id: SessionId) -> Result<DiffSummary>;

    /// Crea un checkpoint Git sombra en el worktree de la sesión.
    async fn checkpoint_create(
        &self,
        session_id: SessionId,
        label: String,
    ) -> Result<CheckpointInfo>;

    /// Devuelve estadísticas agregadas del Context Graph y la bóveda Obsidian.
    async fn memory_stats(&self, repo_path: Option<PathBuf>) -> Result<GraphStats>;
}

/// Servidor MCP JSON-RPC 2.0 capaz de responder línea a línea sobre stdio o IPC.
pub struct McpServer<B: ?Sized> {
    backend: Arc<B>,
}

impl<B: McpBackend + ?Sized> McpServer<B> {
    /// Construye un servidor MCP respaldado por `backend`.
    #[must_use]
    pub fn new(backend: Arc<B>) -> Self {
        Self { backend }
    }

    /// Procesa una línea JSON-RPC 2.0 y devuelve `None` si se trata de una notificación.
    pub async fn handle_json_line(&self, line: &str) -> Option<String> {
        let raw_val: Value = match serde_json::from_str(line) {
            Ok(val) => val,
            Err(err) => {
                return Some(jsonrpc_error(
                    Value::Null,
                    JSONRPC_PARSE_ERROR,
                    format!("Parse error: {err}"),
                ));
            }
        };

        let Some(obj) = raw_val.as_object() else {
            return Some(jsonrpc_error(
                Value::Null,
                JSONRPC_INVALID_REQUEST,
                "Invalid Request: se esperaba un objeto JSON-RPC 2.0",
            ));
        };

        let id = obj.get("id").cloned();
        let is_valid_version = obj.get("jsonrpc").and_then(Value::as_str) == Some("2.0");
        let method = obj
            .get("method")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|m| !m.is_empty());

        let Some(method) = method.filter(|_| is_valid_version) else {
            return Some(jsonrpc_error(
                id.unwrap_or(Value::Null),
                JSONRPC_INVALID_REQUEST,
                "Invalid Request: faltan 'jsonrpc: \"2.0\"' o 'method'",
            ));
        };

        if id.is_none() || method.starts_with("notifications/") {
            return None;
        }

        let req_id = id.unwrap_or(Value::Null);
        let params = obj.get("params").cloned();

        let response = match method {
            "initialize" => jsonrpc_ok(
                req_id,
                json!({
                    "protocolVersion": MCP_PROTOCOL_VERSION,
                    "capabilities": {
                        "tools": {},
                        "resources": {}
                    },
                    "serverInfo": {
                        "name": "corvus-mcp",
                        "version": env!("CARGO_PKG_VERSION")
                    }
                }),
            ),
            "ping" => jsonrpc_ok(req_id, json!({})),
            "tools/list" => jsonrpc_ok(req_id, json!({ "tools": mcp_tool_definitions() })),
            "tools/call" => self.handle_tools_call(req_id, params).await,
            "resources/list" => {
                jsonrpc_ok(req_id, json!({ "resources": mcp_resource_definitions() }))
            }
            "resources/read" => self.handle_resources_read(req_id, params).await,
            other => jsonrpc_error(
                req_id,
                JSONRPC_METHOD_NOT_FOUND,
                format!("Method not found: '{other}'"),
            ),
        };

        Some(response)
    }

    /// Ejecuta el bucle JSON-lines sobre entrada y salida estándar para `corvus mcp stdio`.
    pub async fn serve_stdio(&self) -> Result<()> {
        let stdin = tokio::io::stdin();
        let mut stdout = tokio::io::stdout();
        let mut lines = BufReader::new(stdin).lines();

        while let Some(line) = lines.next_line().await? {
            if line.trim().is_empty() {
                continue;
            }
            if let Some(reply) = self.handle_json_line(&line).await {
                stdout.write_all(reply.as_bytes()).await?;
                stdout.write_all(b"\n").await?;
                stdout.flush().await?;
            }
        }

        Ok(())
    }

    async fn handle_tools_call(&self, req_id: Value, params: Option<Value>) -> String {
        let Some(params_obj) = params.as_ref().and_then(Value::as_object) else {
            return jsonrpc_error(
                req_id,
                JSONRPC_INVALID_PARAMS,
                "Invalid params: se esperaba un objeto con 'name'",
            );
        };

        let Some(tool_name) = params_obj
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return jsonrpc_error(
                req_id,
                JSONRPC_INVALID_PARAMS,
                "Invalid params: falta 'name' de herramienta",
            );
        };

        let empty_args = Map::new();
        let args = match params_obj.get("arguments") {
            None | Some(Value::Null) => &empty_args,
            Some(Value::Object(map)) => map,
            Some(_) => {
                return jsonrpc_error(
                    req_id,
                    JSONRPC_INVALID_PARAMS,
                    "Invalid params: 'arguments' debe ser un objeto JSON",
                );
            }
        };

        match tool_name {
            "corvus_memory_query" => {
                let Ok(repo_path) = require_string_arg(args, "repo_path") else {
                    return invalid_tool_arg(req_id, "repo_path");
                };
                let Ok(query) = require_string_arg(args, "query") else {
                    return invalid_tool_arg(req_id, "query");
                };
                let max_nodes = match optional_usize_arg(args, "max_nodes") {
                    Ok(Some(n)) => n.max(1),
                    Ok(None) => 8,
                    Err(msg) => return jsonrpc_error(req_id, JSONRPC_INVALID_PARAMS, msg),
                };

                tool_result_from_backend(
                    req_id,
                    self.backend
                        .memory_query(PathBuf::from(repo_path), query, max_nodes)
                        .await,
                )
            }
            "corvus_memory_add" => {
                let repo_path = optional_string_arg(args, "repo_path").map(PathBuf::from);
                let global = match args.get("global") {
                    None | Some(Value::Null) => false,
                    Some(Value::Bool(flag)) => *flag,
                    Some(_) => {
                        return jsonrpc_error(
                            req_id,
                            JSONRPC_INVALID_PARAMS,
                            "El parámetro 'global' debe ser booleano",
                        );
                    }
                };
                let Ok(title) = require_string_arg(args, "title") else {
                    return invalid_tool_arg(req_id, "title");
                };
                let Ok(summary) = require_string_arg(args, "summary") else {
                    return invalid_tool_arg(req_id, "summary");
                };
                let Ok(body) = require_string_arg(args, "body") else {
                    return invalid_tool_arg(req_id, "body");
                };

                tool_result_from_backend(
                    req_id,
                    self.backend
                        .memory_add(repo_path, global, title, summary, body)
                        .await,
                )
            }
            "corvus_skill_list" => {
                tool_result_from_backend(req_id, self.backend.skill_list().await)
            }
            "corvus_skill_run" => {
                let Ok(name) = require_string_arg(args, "name") else {
                    return invalid_tool_arg(req_id, "name");
                };
                let Some(input) = args
                    .get("input")
                    .and_then(Value::as_str)
                    .map(ToString::to_string)
                else {
                    return invalid_tool_arg(req_id, "input");
                };
                let session_id = match optional_string_arg(args, "session_id") {
                    Some(raw) => match SessionId::from_str(&raw) {
                        Ok(id) => Some(id),
                        Err(err) => {
                            return jsonrpc_error(req_id, JSONRPC_INVALID_PARAMS, err.to_string());
                        }
                    },
                    None => None,
                };

                tool_result_from_backend(
                    req_id,
                    self.backend.skill_run(name, input, session_id).await,
                )
            }
            "corvus_diff_get" => {
                let Ok(raw_sid) = require_string_arg(args, "session_id") else {
                    return invalid_tool_arg(req_id, "session_id");
                };
                let session_id = match SessionId::from_str(&raw_sid) {
                    Ok(id) => id,
                    Err(err) => {
                        return jsonrpc_error(req_id, JSONRPC_INVALID_PARAMS, err.to_string());
                    }
                };
                tool_result_from_backend(req_id, self.backend.diff_get(session_id).await)
            }
            "corvus_checkpoint_create" => {
                let Ok(raw_sid) = require_string_arg(args, "session_id") else {
                    return invalid_tool_arg(req_id, "session_id");
                };
                let session_id = match SessionId::from_str(&raw_sid) {
                    Ok(id) => id,
                    Err(err) => {
                        return jsonrpc_error(req_id, JSONRPC_INVALID_PARAMS, err.to_string());
                    }
                };
                let Ok(label) = require_string_arg(args, "label") else {
                    return invalid_tool_arg(req_id, "label");
                };
                tool_result_from_backend(
                    req_id,
                    self.backend.checkpoint_create(session_id, label).await,
                )
            }
            unknown => jsonrpc_error(
                req_id,
                JSONRPC_INVALID_PARAMS,
                format!("Herramienta MCP desconocida: '{unknown}'"),
            ),
        }
    }

    async fn handle_resources_read(&self, req_id: Value, params: Option<Value>) -> String {
        let Some(params_obj) = params.as_ref().and_then(Value::as_object) else {
            return jsonrpc_error(
                req_id,
                JSONRPC_INVALID_PARAMS,
                "Invalid params: se esperaba un objeto con 'uri'",
            );
        };
        let Some(uri) = params_obj
            .get("uri")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return jsonrpc_error(
                req_id,
                JSONRPC_INVALID_PARAMS,
                "Invalid params: falta 'uri' de recurso",
            );
        };

        match uri {
            "corvus://memory/stats" => {
                let repo_path = optional_string_arg(params_obj, "repo_path").map(PathBuf::from);
                match self.backend.memory_stats(repo_path).await {
                    Ok(stats) => resource_ok(req_id, uri, &stats),
                    Err(err) => jsonrpc_error(req_id, MCP_RESOURCE_NOT_FOUND, err.to_string()),
                }
            }
            "corvus://skills/active" => match self.backend.skill_list().await {
                Ok(skills) => {
                    let active: Vec<SkillRecord> = skills
                        .into_iter()
                        .filter(|skill| skill.status == SkillStatus::Active)
                        .collect();
                    resource_ok(req_id, uri, &active)
                }
                Err(err) => jsonrpc_error(req_id, MCP_RESOURCE_NOT_FOUND, err.to_string()),
            },
            unknown => jsonrpc_error(
                req_id,
                MCP_RESOURCE_NOT_FOUND,
                format!("Recurso MCP no encontrado: '{unknown}'"),
            ),
        }
    }
}

fn tool_result_from_backend<T: Serialize>(req_id: Value, res: Result<T>) -> String {
    match res {
        Ok(value) => match serde_json::to_string_pretty(&value) {
            Ok(text) => jsonrpc_ok(
                req_id,
                json!({
                    "content": [{ "type": "text", "text": text }],
                    "isError": false
                }),
            ),
            Err(err) => jsonrpc_ok(
                req_id,
                json!({
                    "content": [{ "type": "text", "text": format!("Error serializando salida: {err}") }],
                    "isError": true
                }),
            ),
        },
        Err(err) => jsonrpc_ok(
            req_id,
            json!({
                "content": [{ "type": "text", "text": err.to_string() }],
                "isError": true
            }),
        ),
    }
}

fn resource_ok<T: Serialize>(req_id: Value, uri: &str, payload: &T) -> String {
    match serde_json::to_string_pretty(payload) {
        Ok(text) => jsonrpc_ok(
            req_id,
            json!({
                "contents": [{
                    "uri": uri,
                    "mimeType": "application/json",
                    "text": text
                }]
            }),
        ),
        Err(err) => jsonrpc_error(
            req_id,
            MCP_RESOURCE_NOT_FOUND,
            format!("Error serializando recurso '{uri}': {err}"),
        ),
    }
}

fn require_string_arg(args: &Map<String, Value>, key: &str) -> std::result::Result<String, ()> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .ok_or(())
}

fn optional_string_arg(args: &Map<String, Value>, key: &str) -> Option<String> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
}

fn optional_usize_arg(
    args: &Map<String, Value>,
    key: &str,
) -> std::result::Result<Option<usize>, String> {
    let Some(val) = args.get(key) else {
        return Ok(None);
    };
    if val.is_null() {
        return Ok(None);
    }
    let Some(num) = val.as_u64() else {
        return Err(format!(
            "El parámetro '{key}' debe ser un entero no negativo"
        ));
    };
    usize::try_from(num)
        .map(Some)
        .map_err(|_| format!("El parámetro '{key}' excede el rango permitido"))
}

fn invalid_tool_arg(req_id: Value, field: &str) -> String {
    jsonrpc_error(
        req_id,
        JSONRPC_INVALID_PARAMS,
        format!("Invalid params: falta argumento obligatorio '{field}'"),
    )
}

fn jsonrpc_ok(id: Value, result: Value) -> String {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result
    })
    .to_string()
}

fn jsonrpc_error(id: Value, code: i64, message: impl Into<String>) -> String {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message.into()
        }
    })
    .to_string()
}

fn mcp_tool_definitions() -> Vec<Value> {
    vec![
        json!({
            "name": "corvus_memory_query",
            "description": "Consulta el Context Graph temporal de Corvus para recuperar nodos relevantes de memoria de proyecto y global.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "repo_path": { "type": "string", "description": "Ruta del repositorio Git objetivo." },
                    "query": { "type": "string", "description": "Consulta semántica o técnica a buscar." },
                    "max_nodes": { "type": "integer", "minimum": 1, "description": "Máximo de nodos a devolver (por defecto 8)." }
                },
                "required": ["repo_path", "query"]
            }
        }),
        json!({
            "name": "corvus_memory_add",
            "description": "Añade un nodo de memoria persistente en el Context Graph (ámbito de proyecto o global).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "repo_path": { "type": "string", "description": "Ruta del repositorio (opcional si global=true)." },
                    "global": { "type": "boolean", "description": "Indica si el nodo pertenece a la memoria global sanitizada." },
                    "title": { "type": "string", "description": "Título breve del aprendizaje o decisión." },
                    "summary": { "type": "string", "description": "Resumen compacto para modelos locales." },
                    "body": { "type": "string", "description": "Contenido técnico completo." }
                },
                "required": ["title", "summary", "body"]
            }
        }),
        json!({
            "name": "corvus_skill_list",
            "description": "Lista las skills registradas en el almacén Zero-Trust de Corvus.",
            "inputSchema": {
                "type": "object",
                "properties": {},
                "required": []
            }
        }),
        json!({
            "name": "corvus_skill_run",
            "description": "Ejecuta una skill activa de Corvus dentro de su sandbox confinado (WASM o bwrap).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "name": { "type": "string", "description": "Nombre de la skill activa." },
                    "input": { "type": "string", "description": "Entrada textual entregada a la skill." },
                    "session_id": { "type": "string", "description": "UUID opcional de sesión cuyo worktree se usará." }
                },
                "required": ["name", "input"]
            }
        }),
        json!({
            "name": "corvus_diff_get",
            "description": "Devuelve el resumen y unified patch del diff actual de una sesión.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session_id": { "type": "string", "description": "UUID de la sesión." }
                },
                "required": ["session_id"]
            }
        }),
        json!({
            "name": "corvus_checkpoint_create",
            "description": "Crea un checkpoint Git sombra (time-travel) en el worktree de una sesión.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session_id": { "type": "string", "description": "UUID de la sesión." },
                    "label": { "type": "string", "description": "Etiqueta descriptiva del checkpoint." }
                },
                "required": ["session_id", "label"]
            }
        }),
    ]
}

fn mcp_resource_definitions() -> Vec<Value> {
    vec![
        json!({
            "uri": "corvus://memory/stats",
            "name": "Context Graph Memory Stats",
            "description": "Estadísticas agregadas del Context Graph temporal y la bóveda Obsidian.",
            "mimeType": "application/json"
        }),
        json!({
            "uri": "corvus://skills/active",
            "name": "Active Skills",
            "description": "Listado JSON de skills con estado activo verificadas en Corvus.",
            "mimeType": "application/json"
        }),
    ]
}
