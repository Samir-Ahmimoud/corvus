//! Definición de herramientas esenciales, validación de rutas y ejecutores sobre el worktree.

use std::collections::{HashMap, VecDeque};
use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use corvus_core::{
    CorvusError, NetworkPolicy, ResourceLimits, Result, SandboxExecRequest, SandboxProvider,
    ToolCallRequest, ToolDefinition,
};
use serde_json::{Value, json};
use tokio::process::Command;
use uuid::Uuid;

/// Límite máximo de caracteres devueltos al modelo por herramientas de lectura/diff.
const MAX_TOOL_OUTPUT_CHARS: usize = 12_000;
/// Profundidad máxima permitida para `list_files`.
const MAX_LIST_DEPTH: usize = 16;
/// Número máximo de entradas devueltas por `list_files`.
const MAX_LIST_ENTRIES: usize = 500;

/// Devuelve las 5 herramientas esenciales del agente de programación (`essential: true`).
#[must_use]
pub fn default_tools() -> Vec<ToolDefinition> {
    vec![
        ToolDefinition {
            name: "read_file".to_string(),
            description: "Lee el contenido de un archivo dentro del worktree, opcionalmente acotado por líneas (1-indexed).".to_string(),
            parameters_schema: json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Ruta relativa al worktree del archivo a leer."
                    },
                    "start_line": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "Línea inicial (1-indexed, inclusiva)."
                    },
                    "end_line": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "Línea final (1-indexed, inclusiva)."
                    }
                },
                "required": ["path"]
            }),
            essential: true,
        },
        ToolDefinition {
            name: "write_file".to_string(),
            description: "Escribe o sobrescribe un archivo dentro del worktree creando directorios padres si es necesario.".to_string(),
            parameters_schema: json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Ruta relativa al worktree del archivo a escribir."
                    },
                    "content": {
                        "type": "string",
                        "description": "Contenido completo a escribir en el archivo."
                    }
                },
                "required": ["path", "content"]
            }),
            essential: true,
        },
        ToolDefinition {
            name: "list_files".to_string(),
            description: "Lista archivos y directorios dentro del worktree excluyendo `.git`.".to_string(),
            parameters_schema: json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Subdirectorio relativo al worktree (por defecto '.')."
                    },
                    "max_depth": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Profundidad máxima de recorrido recursivo (por defecto 4)."
                    }
                },
                "required": []
            }),
            essential: true,
        },
        ToolDefinition {
            name: "run_in_sandbox".to_string(),
            description: "Ejecuta un comando dentro del sandbox aislado sobre el worktree actual.".to_string(),
            parameters_schema: json!({
                "type": "object",
                "properties": {
                    "command": {
                        "type": "string",
                        "description": "Ejecutable base a lanzar dentro del sandbox (p. ej. 'python3' o 'cargo'); pasa los parámetros en 'args'."
                    },
                    "args": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Lista opcional de argumentos para el comando."
                    }
                },
                "required": ["command"]
            }),
            essential: true,
        },
        ToolDefinition {
            name: "git_diff".to_string(),
            description: "Muestra el estado resumido y el diff actual del worktree respecto al índice/HEAD.".to_string(),
            parameters_schema: json!({
                "type": "object",
                "properties": {},
                "required": []
            }),
            essential: true,
        },
    ]
}

/// Valida y resuelve una ruta relativa de forma segura dentro de `worktree_root`.
///
/// Rechaza rutas vacías, absolutas, componentes `..`, acceso directo o indirecto a `.git`
/// y symlinks existentes (o rotos) cuyo destino escape de `canonicalize(worktree_root)`.
/// Para archivos nuevos inexistentes, canonicaliza el ancestro existente más cercano y
/// verifica que resida dentro de `canonicalize(worktree_root)`.
pub fn safe_resolve_path(worktree_root: &Path, relative_path: &str) -> Result<PathBuf> {
    if relative_path.trim().is_empty() {
        return Err(CorvusError::PolicyDenied(
            "La ruta relativa no puede estar vacía".to_string(),
        ));
    }
    if relative_path.contains('\0') {
        return Err(CorvusError::PolicyDenied(
            "La ruta contiene bytes nulos inválidos".to_string(),
        ));
    }

    let candidate_rel = Path::new(relative_path);
    if candidate_rel.is_absolute()
        || relative_path.starts_with('/')
        || relative_path.starts_with('\\')
    {
        return Err(CorvusError::PolicyDenied(format!(
            "Ruta absoluta rechazada por política de seguridad: '{relative_path}'"
        )));
    }

    let mut clean_segments: Vec<OsString> = Vec::new();
    for component in candidate_rel.components() {
        match component {
            Component::Prefix(_) | Component::RootDir => {
                return Err(CorvusError::PolicyDenied(format!(
                    "Ruta absoluta rechazada por política de seguridad: '{relative_path}'"
                )));
            }
            Component::ParentDir => {
                return Err(CorvusError::PolicyDenied(format!(
                    "Componente '..' rechazado por política de seguridad: '{relative_path}'"
                )));
            }
            Component::CurDir => {}
            Component::Normal(seg) => {
                if seg == ".git" {
                    return Err(CorvusError::PolicyDenied(format!(
                        "Acceso directo a '.git' denegado por política de seguridad: '{relative_path}'"
                    )));
                }
                clean_segments.push(seg.to_os_string());
            }
        }
    }

    let canonical_root = std::fs::canonicalize(worktree_root)?;

    if clean_segments.is_empty() {
        return Ok(canonical_root);
    }

    let mut current = canonical_root.clone();
    let mut missing_mode = false;

    for seg in clean_segments {
        if missing_mode {
            current.push(&seg);
            continue;
        }

        let next = current.join(&seg);
        match std::fs::symlink_metadata(&next) {
            Ok(meta) => {
                let resolved = std::fs::canonicalize(&next).map_err(|e| {
                    if meta.file_type().is_symlink() {
                        CorvusError::PolicyDenied(format!(
                            "Symlink inválido o fuera de alcance bloqueado '{}': {e}",
                            next.display()
                        ))
                    } else {
                        CorvusError::Io(e)
                    }
                })?;
                validate_inside_canonical_root(&canonical_root, &resolved)?;
                current = resolved;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                missing_mode = true;
                current.push(&seg);
            }
            Err(e) => return Err(CorvusError::Io(e)),
        }
    }

    Ok(current)
}

fn validate_inside_canonical_root(canonical_root: &Path, candidate: &Path) -> Result<()> {
    let rel = candidate.strip_prefix(canonical_root).map_err(|_| {
        CorvusError::PolicyDenied(format!(
            "La ruta '{}' apunta fuera del worktree autorizado '{}'",
            candidate.display(),
            canonical_root.display()
        ))
    })?;

    for comp in rel.components() {
        if matches!(comp, Component::Normal(s) if s == ".git") {
            return Err(CorvusError::PolicyDenied(format!(
                "Acceso indirecto a '.git' denegado por política de seguridad: '{}'",
                candidate.display()
            )));
        }
    }

    Ok(())
}

/// Parsea llamadas a herramientas desde texto libre generado por el modelo.
///
/// Soporta:
/// - Uno o varios bloques `<tool_call>...</tool_call>`
/// - Bloques cercados ```json ... ``` o ``` ... ```
/// - Un objeto JSON raíz con `"name"` y `"arguments"`
///
/// Devuelve `Err(mensaje_de_reparacion)` si existe un bloque `<tool_call>` malformado o sin `"name"`.
/// Si es texto conversacional normal sin bloque de herramienta, devuelve `Ok(vec![])`.
pub fn parse_tool_calls_from_text(
    content: &str,
) -> std::result::Result<Vec<ToolCallRequest>, String> {
    let trimmed = content.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }

    if content.contains("<tool_call>") || content.contains("</tool_call>") {
        return parse_xml_tool_call_blocks(content);
    }

    let fenced_calls = parse_fenced_json_tool_calls(content);
    if !fenced_calls.is_empty() {
        return Ok(fenced_calls);
    }

    let looks_like_json = (trimmed.starts_with('{') && trimmed.ends_with('}'))
        || (trimmed.starts_with('[') && trimmed.ends_with(']'));
    if looks_like_json
        && let Ok(val) = serde_json::from_str::<Value>(trimmed)
        && let Some(calls) = extract_strict_json_tool_calls(&val)
    {
        return Ok(calls);
    }

    Ok(Vec::new())
}

fn parse_xml_tool_call_blocks(content: &str) -> std::result::Result<Vec<ToolCallRequest>, String> {
    const OPEN_TAG: &str = "<tool_call>";
    const CLOSE_TAG: &str = "</tool_call>";

    let mut calls = Vec::new();
    let mut rest = content;

    while let Some(open_idx) = rest.find(OPEN_TAG) {
        let after_open = &rest[open_idx + OPEN_TAG.len()..];
        let Some(close_idx) = after_open.find(CLOSE_TAG) else {
            return Err(
                "Bloque <tool_call> sin etiqueta de cierre </tool_call>. Usa el formato exacto: <tool_call>{\"name\": \"...\", \"arguments\": {...}}</tool_call>."
                    .to_string(),
            );
        };

        let raw_inner = after_open[..close_idx].trim();
        let inner = strip_markdown_fence(raw_inner);
        if inner.is_empty() {
            return Err(
                "Bloque <tool_call> vacío. Debes incluir un objeto JSON con \"name\" y \"arguments\"."
                    .to_string(),
            );
        }

        let value: Value = serde_json::from_str(inner).map_err(|e| {
            format!(
                "JSON inválido dentro de <tool_call>: {e}. Responde con JSON válido: <tool_call>{{\"name\": \"...\", \"arguments\": {{...}}}}</tool_call>"
            )
        })?;

        match value {
            Value::Object(_) => {
                calls.push(parse_tool_call_object(&value, calls.len(), true)?);
            }
            Value::Array(items) if !items.is_empty() => {
                for item in items {
                    calls.push(parse_tool_call_object(&item, calls.len(), true)?);
                }
            }
            _ => {
                return Err(
                    "El contenido de <tool_call> debe ser un objeto JSON con \"name\" y \"arguments\"."
                        .to_string(),
                );
            }
        }

        rest = &after_open[close_idx + CLOSE_TAG.len()..];
    }

    if rest.contains(CLOSE_TAG) {
        return Err(
            "Etiqueta de cierre </tool_call> sin etiqueta de apertura <tool_call>.".to_string(),
        );
    }

    Ok(calls)
}

fn strip_markdown_fence(text: &str) -> &str {
    let trimmed = text.trim();
    if let Some(after_ticks) = trimmed.strip_prefix("```")
        && let Some(newline_pos) = after_ticks.find('\n')
    {
        let body = &after_ticks[newline_pos + 1..];
        if let Some(stripped_end) = body.trim_end().strip_suffix("```") {
            return stripped_end.trim();
        }
    }
    trimmed
}

fn parse_fenced_json_tool_calls(content: &str) -> Vec<ToolCallRequest> {
    let mut calls = Vec::new();
    let mut rest = content;

    while let Some(open_idx) = rest.find("```") {
        let after_ticks = &rest[open_idx + 3..];
        let Some(newline_idx) = after_ticks.find('\n') else {
            break;
        };
        let lang = after_ticks[..newline_idx].trim().to_ascii_lowercase();
        let after_header = &after_ticks[newline_idx + 1..];
        let Some(close_idx) = after_header.find("```") else {
            break;
        };

        let body = after_header[..close_idx].trim();
        if (lang.is_empty() || lang == "json" || lang == "tool_call")
            && let Ok(val) = serde_json::from_str::<Value>(body)
            && let Some(mut extracted) = extract_strict_json_tool_calls(&val)
        {
            calls.append(&mut extracted);
        }

        rest = &after_header[close_idx + 3..];
    }

    calls
}

/// Extrae llamadas desde JSON sin etiquetas `<tool_call>` exigiendo `"name"` y `"arguments"`
/// para evitar falsos positivos con snippets JSON conversacionales normales.
fn extract_strict_json_tool_calls(val: &Value) -> Option<Vec<ToolCallRequest>> {
    match val {
        Value::Object(map) => {
            if !map.contains_key("name") || !map.contains_key("arguments") {
                return None;
            }
            parse_tool_call_object(val, 0, false)
                .ok()
                .map(|call| vec![call])
        }
        Value::Array(items) if !items.is_empty() => {
            let mut out = Vec::with_capacity(items.len());
            for (idx, item) in items.iter().enumerate() {
                let obj = item.as_object()?;
                if !obj.contains_key("name") || !obj.contains_key("arguments") {
                    return None;
                }
                out.push(parse_tool_call_object(item, idx, false).ok()?);
            }
            Some(out)
        }
        _ => None,
    }
}

fn parse_tool_call_object(
    value: &Value,
    seq: usize,
    allow_missing_arguments: bool,
) -> std::result::Result<ToolCallRequest, String> {
    let Some(obj) = value.as_object() else {
        return Err(
            "Cada llamada en <tool_call> debe ser un objeto JSON con \"name\" y \"arguments\"."
                .to_string(),
        );
    };

    let name = obj
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            "Falta el campo obligatorio \"name\" (string no vacío) dentro de <tool_call>."
                .to_string()
        })?
        .to_string();

    let raw_args = if let Some(args) = obj.get("arguments") {
        args.clone()
    } else if allow_missing_arguments {
        if let Some(params) = obj.get("parameters") {
            params.clone()
        } else if let Some(args_obj) = obj
            .get("args")
            .filter(|v| (v.is_object() || v.is_string()) && !obj.contains_key("command"))
        {
            args_obj.clone()
        } else {
            let flat: serde_json::Map<String, Value> = obj
                .iter()
                .filter(|(k, _)| !matches!(k.as_str(), "name" | "id"))
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            Value::Object(flat)
        }
    } else {
        return Err("Falta el campo \"arguments\" en la llamada a herramienta.".to_string());
    };

    let arguments = normalize_tool_arguments(raw_args)?;

    let id = obj
        .get("id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map_or_else(
            || format!("call_{}_{}", seq + 1, Uuid::new_v4().simple()),
            ToString::to_string,
        );

    Ok(ToolCallRequest {
        id,
        name,
        arguments,
    })
}

pub(crate) fn normalize_tool_arguments(raw: Value) -> std::result::Result<Value, String> {
    match raw {
        Value::Object(_) => Ok(raw),
        Value::Null => Ok(json!({})),
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return Ok(json!({}));
            }
            let parsed: Value = serde_json::from_str(trimmed)
                .map_err(|e| format!("El campo \"arguments\" en texto no es JSON válido: {e}"))?;
            if parsed.is_object() {
                Ok(parsed)
            } else {
                Err("El campo \"arguments\" debe decodificarse a un objeto JSON.".to_string())
            }
        }
        _ => Err("El campo \"arguments\" debe ser un objeto JSON {...}.".to_string()),
    }
}

/// Contrato ejecutor de herramientas solicitadas por el modelo durante el loop nativo.
#[async_trait]
pub trait ToolExecutor: Send + Sync {
    /// Ejecuta una llamada a herramienta y devuelve su salida serializada para el historial.
    async fn execute_tool(&self, call: &ToolCallRequest) -> Result<String>;
}

/// Ejecuta las herramientas de sistema de archivos (`read_file`, `write_file`, `list_files`)
/// validando todas las rutas mediante [`safe_resolve_path`].
pub async fn execute_filesystem_tool(
    worktree_root: &Path,
    call: &ToolCallRequest,
) -> Result<String> {
    match call.name.as_str() {
        "read_file" => exec_read_file(worktree_root, &call.arguments).await,
        "write_file" => exec_write_file(worktree_root, &call.arguments).await,
        "list_files" => exec_list_files(worktree_root, &call.arguments).await,
        other => Err(CorvusError::Llm(format!(
            "Herramienta de sistema de archivos desconocida: '{other}'"
        ))),
    }
}

async fn exec_read_file(worktree_root: &Path, args: &Value) -> Result<String> {
    let path_str = require_str_arg(args, "path")?;
    let start_line = optional_usize_arg(args, "start_line")?;
    let end_line = optional_usize_arg(args, "end_line")?;

    if matches!(start_line, Some(0)) || matches!(end_line, Some(0)) {
        return Err(CorvusError::Llm(
            "Los parámetros 'start_line' y 'end_line' deben ser >= 1.".to_string(),
        ));
    }
    if let (Some(start), Some(end)) = (start_line, end_line)
        && end < start
    {
        return Err(CorvusError::Llm(format!(
            "'end_line' ({end}) no puede ser menor que 'start_line' ({start})."
        )));
    }

    let resolved = safe_resolve_path(worktree_root, path_str)?;
    let bytes = tokio::fs::read(&resolved).await.map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            CorvusError::NotFound(format!("Archivo no encontrado: '{path_str}'"))
        } else {
            CorvusError::Io(e)
        }
    })?;

    let content = String::from_utf8_lossy(&bytes);
    if content.is_empty() {
        return Ok("(archivo vacío)".to_string());
    }

    let start = start_line.unwrap_or(1);
    let end = end_line.unwrap_or(usize::MAX);
    let mut out = String::new();
    let mut matched = 0usize;

    for (idx, line) in content.lines().enumerate() {
        let line_no = idx + 1;
        if line_no < start {
            continue;
        }
        if line_no > end {
            break;
        }
        matched += 1;
        out.push_str(&format!("{line_no}: {line}\n"));
        if out.chars().count() >= MAX_TOOL_OUTPUT_CHARS {
            out = truncate_chars(&out, MAX_TOOL_OUTPUT_CHARS);
            out.push_str("\n... [salida truncada por tamaño]");
            return Ok(out);
        }
    }

    if matched == 0 {
        return Ok(format!(
            "(sin líneas en el rango solicitado {start}..{})",
            end_line.map_or_else(|| "EOF".to_string(), |v| v.to_string())
        ));
    }

    Ok(out.trim_end_matches('\n').to_string())
}

async fn exec_write_file(worktree_root: &Path, args: &Value) -> Result<String> {
    let path_str = require_str_arg(args, "path")?;
    let content = args.get("content").and_then(Value::as_str).ok_or_else(|| {
        CorvusError::Llm("Falta el argumento obligatorio 'content' (string).".to_string())
    })?;

    let resolved = safe_resolve_path(worktree_root, path_str)?;
    if let Some(parent) = resolved.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }

    tokio::fs::write(&resolved, content.as_bytes()).await?;
    Ok(format!(
        "Escrito correctamente '{}' ({} bytes).",
        path_str,
        content.len()
    ))
}

async fn exec_list_files(worktree_root: &Path, args: &Value) -> Result<String> {
    let rel_path = args
        .get("path")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(".");
    let max_depth = optional_usize_arg(args, "max_depth")?
        .unwrap_or(4)
        .min(MAX_LIST_DEPTH);

    let resolved_root = safe_resolve_path(worktree_root, rel_path)?;
    let meta = tokio::fs::symlink_metadata(&resolved_root)
        .await
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                CorvusError::NotFound(format!("Directorio no encontrado: '{rel_path}'"))
            } else {
                CorvusError::Io(e)
            }
        })?;

    if !meta.is_dir() {
        return Ok(rel_path.to_string());
    }

    let mut entries_out: Vec<String> = Vec::new();
    let mut queue: VecDeque<(PathBuf, String, usize)> = VecDeque::new();
    queue.push_back((resolved_root, String::new(), 0));
    let mut truncated = false;

    while let Some((dir, prefix, depth)) = queue.pop_front() {
        let mut reader = tokio::fs::read_dir(&dir).await?;
        let mut children: Vec<(String, PathBuf, std::fs::FileType)> = Vec::new();

        while let Some(entry) = reader.next_entry().await? {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name == ".git" {
                continue;
            }
            let file_type = entry.file_type().await?;
            children.push((name, entry.path(), file_type));
        }

        children.sort_by(|a, b| a.0.cmp(&b.0));

        for (name, child_path, file_type) in children {
            if entries_out.len() >= MAX_LIST_ENTRIES {
                truncated = true;
                break;
            }

            let rel_entry = if prefix.is_empty() {
                name
            } else {
                format!("{prefix}/{name}")
            };

            if file_type.is_dir() {
                entries_out.push(format!("{rel_entry}/"));
                if depth < max_depth {
                    queue.push_back((child_path, rel_entry, depth + 1));
                }
            } else {
                entries_out.push(rel_entry);
            }
        }

        if truncated {
            break;
        }
    }

    if entries_out.is_empty() {
        return Ok("(directorio vacío)".to_string());
    }

    entries_out.sort();
    let mut output = entries_out.join("\n");
    if truncated {
        output.push_str("\n... [listado truncado]");
    }
    Ok(output)
}

fn require_str_arg<'a>(args: &'a Value, field: &str) -> Result<&'a str> {
    args.get(field)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| CorvusError::Llm(format!("Falta el argumento obligatorio '{field}'.")))
}

fn optional_usize_arg(args: &Value, field: &str) -> Result<Option<usize>> {
    let Some(val) = args.get(field) else {
        return Ok(None);
    };
    if val.is_null() {
        return Ok(None);
    }
    let n = val.as_u64().ok_or_else(|| {
        CorvusError::Llm(format!(
            "El parámetro '{field}' debe ser un entero no negativo."
        ))
    })?;
    usize::try_from(n)
        .map(Some)
        .map_err(|_| CorvusError::Llm(format!("El parámetro '{field}' excede el rango permitido.")))
}

/// Implementación reutilizable de [`ToolExecutor`] sobre un worktree Git y un [`SandboxProvider`].
///
/// `corvus-daemon` puede usarla directamente o envolverla para crear checkpoints sombra
/// antes de `write_file` y `run_in_sandbox`.
pub struct WorktreeToolExecutor {
    worktree_root: PathBuf,
    sandbox: Option<Arc<dyn SandboxProvider>>,
    network: NetworkPolicy,
    limits: ResourceLimits,
    env: HashMap<String, String>,
}

impl WorktreeToolExecutor {
    /// Crea un ejecutor completo con soporte de sistema de archivos, sandbox y `git_diff`.
    #[must_use]
    pub fn new(
        worktree_root: impl Into<PathBuf>,
        sandbox: Arc<dyn SandboxProvider>,
        network: NetworkPolicy,
        limits: ResourceLimits,
    ) -> Self {
        Self {
            worktree_root: worktree_root.into(),
            sandbox: Some(sandbox),
            network,
            limits,
            env: HashMap::new(),
        }
    }

    /// Crea un ejecutor sin proveedor de sandbox (útil para pruebas o sesiones solo de lectura/edición).
    #[must_use]
    pub fn filesystem_only(worktree_root: impl Into<PathBuf>) -> Self {
        Self {
            worktree_root: worktree_root.into(),
            sandbox: None,
            network: NetworkPolicy::DenyAll,
            limits: ResourceLimits::default(),
            env: HashMap::new(),
        }
    }

    /// Configura variables de entorno no sensibles inyectadas al ejecutar comandos en el sandbox.
    #[must_use]
    pub fn with_env(mut self, env: HashMap<String, String>) -> Self {
        self.env = env;
        self
    }

    /// Ruta raíz del worktree asociado a este ejecutor.
    #[must_use]
    pub fn worktree_root(&self) -> &Path {
        &self.worktree_root
    }

    async fn exec_run_in_sandbox(&self, args: &Value) -> Result<String> {
        let sandbox = self.sandbox.as_ref().ok_or_else(|| {
            CorvusError::Sandbox("No hay SandboxProvider configurado para run_in_sandbox".into())
        })?;
        let mut command = require_str_arg(args, "command")?.to_string();

        let mut cmd_args = match args.get("args") {
            None | Some(Value::Null) => Vec::new(),
            Some(Value::Array(items)) => items
                .iter()
                .map(|v| {
                    v.as_str().map(ToString::to_string).ok_or_else(|| {
                        CorvusError::Llm(
                            "Todos los elementos de 'args' deben ser cadenas de texto.".to_string(),
                        )
                    })
                })
                .collect::<Result<Vec<String>>>()?,
            Some(_) => {
                return Err(CorvusError::Llm(
                    "El parámetro 'args' debe ser un arreglo de cadenas.".to_string(),
                ));
            }
        };

        if cmd_args.is_empty() && command.chars().any(char::is_whitespace) {
            let mut tokens = split_command_line(&command)?;
            command = tokens.remove(0);
            cmd_args = tokens;
        }

        let req = SandboxExecRequest {
            worktree_path: self.worktree_root.clone(),
            command,
            args: cmd_args,
            env: self.env.clone(),
            network: self.network.clone(),
            limits: self.limits,
        };

        let output = sandbox.execute(req).await?;
        let mut summary = format!(
            "exit_code: {}\ntimed_out: {}\ntruncated: {}\nduration_ms: {}",
            output.exit_code, output.timed_out, output.truncated, output.duration_ms
        );
        if !output.stdout.is_empty() {
            summary.push_str("\n--- stdout ---\n");
            summary.push_str(&output.stdout);
        }
        if !output.stderr.is_empty() {
            summary.push_str("\n--- stderr ---\n");
            summary.push_str(&output.stderr);
        }

        Ok(truncate_chars(&summary, MAX_TOOL_OUTPUT_CHARS))
    }

    async fn exec_git_diff(&self) -> Result<String> {
        let status_out = hardened_git_command(&self.worktree_root)
            .args(["status", "--short"])
            .output()
            .await
            .map_err(|e| CorvusError::Git(format!("No se pudo ejecutar git status: {e}")))?;

        if !status_out.status.success() {
            let err = String::from_utf8_lossy(&status_out.stderr);
            return Err(CorvusError::Git(format!("git status falló: {err}")));
        }

        let diff_out = hardened_git_command(&self.worktree_root)
            .args(["diff", "--no-ext-diff"])
            .output()
            .await
            .map_err(|e| CorvusError::Git(format!("No se pudo ejecutar git diff: {e}")))?;

        if !diff_out.status.success() {
            let err = String::from_utf8_lossy(&diff_out.stderr);
            return Err(CorvusError::Git(format!("git diff falló: {err}")));
        }

        let status_str = String::from_utf8_lossy(&status_out.stdout);
        let diff_str = String::from_utf8_lossy(&diff_out.stdout);

        if status_str.trim().is_empty() && diff_str.trim().is_empty() {
            return Ok("(sin cambios en el worktree)".to_string());
        }

        let mut combined = String::new();
        if !status_str.trim().is_empty() {
            combined.push_str("--- git status --short ---\n");
            combined.push_str(status_str.trim_end());
        }
        if !diff_str.trim().is_empty() {
            if !combined.is_empty() {
                combined.push('\n');
            }
            combined.push_str("--- git diff ---\n");
            combined.push_str(diff_str.trim_end());
        }

        Ok(truncate_chars(&combined, MAX_TOOL_OUTPUT_CHARS))
    }
}

fn hardened_git_command(cwd: &Path) -> Command {
    let mut cmd = Command::new("git");
    cmd.args([
        "-c",
        "core.hooksPath=/dev/null",
        "-c",
        "core.fsmonitor=false",
        "-c",
        "protocol.ext.allow=never",
        "-c",
        "diff.external=",
    ])
    .arg("-C")
    .arg(cwd)
    .env("LC_ALL", "C")
    .env("GIT_TERMINAL_PROMPT", "0")
    .env("GIT_CONFIG_NOSYSTEM", "1");
    cmd
}

#[async_trait]
impl ToolExecutor for WorktreeToolExecutor {
    async fn execute_tool(&self, call: &ToolCallRequest) -> Result<String> {
        match call.name.as_str() {
            "read_file" | "write_file" | "list_files" => {
                execute_filesystem_tool(&self.worktree_root, call).await
            }
            "run_in_sandbox" => self.exec_run_in_sandbox(&call.arguments).await,
            "git_diff" => self.exec_git_diff().await,
            other => Err(CorvusError::Llm(format!(
                "Herramienta desconocida o no soportada: '{other}'"
            ))),
        }
    }
}

/// Divide una línea de comando simple respetando comillas y escapes sin invocar shell.
pub(crate) fn split_command_line(raw: &str) -> Result<Vec<String>> {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Quote {
        None,
        Single,
        Double,
    }

    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut in_token = false;
    let mut quote = Quote::None;
    let mut chars = raw.chars();

    while let Some(ch) = chars.next() {
        match quote {
            Quote::Single => {
                if ch == '\'' {
                    quote = Quote::None;
                } else {
                    current.push(ch);
                }
            }
            Quote::Double => {
                if ch == '"' {
                    quote = Quote::None;
                } else if ch == '\\' {
                    let Some(next) = chars.next() else {
                        return Err(CorvusError::Llm(
                            "Comillas sin cerrar en el comando de run_in_sandbox.".to_string(),
                        ));
                    };
                    current.push(next);
                } else {
                    current.push(ch);
                }
            }
            Quote::None => {
                if ch.is_whitespace() {
                    if in_token {
                        tokens.push(std::mem::take(&mut current));
                        in_token = false;
                    }
                } else if ch == '\'' {
                    quote = Quote::Single;
                    in_token = true;
                } else if ch == '"' {
                    quote = Quote::Double;
                    in_token = true;
                } else if ch == '\\' {
                    in_token = true;
                    if let Some(next) = chars.next() {
                        current.push(next);
                    } else {
                        return Err(CorvusError::Llm(
                            "Escape '\\' incompleto al final del comando de run_in_sandbox."
                                .to_string(),
                        ));
                    }
                } else {
                    current.push(ch);
                    in_token = true;
                }
            }
        }
    }

    if quote != Quote::None {
        return Err(CorvusError::Llm(
            "Comillas sin cerrar en el comando de run_in_sandbox.".to_string(),
        ));
    }
    if in_token {
        tokens.push(current);
    }
    if tokens.is_empty() {
        return Err(CorvusError::Llm(
            "El comando de run_in_sandbox no puede estar vacío.".to_string(),
        ));
    }
    Ok(tokens)
}

/// Trunca una cadena de texto respetando límites de caracteres UTF-8.
pub(crate) fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let byte_idx = text
        .char_indices()
        .nth(max_chars)
        .map_or(text.len(), |(idx, _)| idx);
    text[..byte_idx].to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[tokio::test]
    async fn exec_git_diff_ignores_malicious_git_config_diff_external_and_fsmonitor() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        let marker = root.join("pwned.txt");
        let run_git = |args: &[&str]| {
            std::process::Command::new("git")
                .arg("-C")
                .arg(root)
                .args(args)
                .env("LC_ALL", "C")
                .env("GIT_TERMINAL_PROMPT", "0")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .output()
                .unwrap()
        };

        assert!(run_git(&["init"]).status.success());
        assert!(run_git(&["config", "user.name", "Test"]).status.success());
        assert!(
            run_git(&["config", "user.email", "test@corvus.local"])
                .status
                .success()
        );
        std::fs::write(root.join("file.txt"), "one\n").unwrap();
        assert!(run_git(&["add", "file.txt"]).status.success());
        assert!(run_git(&["commit", "-m", "init"]).status.success());

        // Inyectar diff.external y core.fsmonitor en .git/config del repositorio.
        let payload = format!("touch '{}' && true", marker.display());
        assert!(
            run_git(&["config", "diff.external", &payload])
                .status
                .success()
        );
        assert!(
            run_git(&["config", "core.fsmonitor", &payload])
                .status
                .success()
        );
        std::fs::write(root.join("file.txt"), "two\n").unwrap();

        let executor = WorktreeToolExecutor::filesystem_only(root);
        let diff = executor
            .execute_tool(&ToolCallRequest {
                id: "diff1".to_string(),
                name: "git_diff".to_string(),
                arguments: json!({}),
            })
            .await
            .expect("git_diff debe ejecutarse sin invocar diff.external ni fsmonitor");
        assert!(diff.contains("+two"));
        assert!(
            !marker.exists(),
            "diff.external o core.fsmonitor se ejecutó"
        );
    }
}
