//! Proveedor LLM para instancias locales o remotas de Ollama (`/api/tags` y `/api/chat`).

use std::time::Duration;

use async_trait::async_trait;
use corvus_core::{
    CapabilityProfile, ChatMessage, ChatRole, CompiledLlmRequest, CorvusError, LlmProvider,
    LlmResponse, LlmUsage, ModelInfo, Result, ToolCallRequest, ToolDefinition,
};
use reqwest::StatusCode;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tracing::{debug, warn};
use uuid::Uuid;

use crate::compiler::format_compact_tools_instructions;
use crate::tools::{normalize_tool_arguments, parse_tool_calls_from_text};

/// URL local por defecto del demonio Ollama.
pub const DEFAULT_OLLAMA_URL: &str = "http://127.0.0.1:11434";
/// Timeout HTTP de 300s para permitir inferencia local (incluyendo CPU) sin cortes prematuros.
const OLLAMA_TIMEOUT_SECS: u64 = 300;
/// Umbral de tamaño en bytes (10 GiB) para sugerir `LocalCompact` si falta `parameter_size`.
const COMPACT_SIZE_THRESHOLD_BYTES: u64 = 10 * 1024 * 1024 * 1024;
/// Umbral de parámetros (14B) para sugerir `LocalCompact` vs `LocalMedium`.
const COMPACT_PARAM_THRESHOLD_B: f64 = 14.0;

/// Cliente HTTP para el API nativo de Ollama (`/api/tags` y `/api/chat`).
#[derive(Debug, Clone)]
pub struct OllamaProvider {
    base_url: String,
    client: reqwest::Client,
}

impl OllamaProvider {
    /// Crea un proveedor apuntando a la URL base indicada (p. ej. `http://127.0.0.1:11434`).
    #[must_use]
    pub fn new(base_url: impl Into<String>) -> Self {
        let base = base_url.into();
        let trimmed = base.trim_end_matches('/').to_string();
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(OLLAMA_TIMEOUT_SECS))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());

        Self {
            base_url: trimmed,
            client,
        }
    }

    /// Crea un proveedor apuntando a la instancia local por defecto (`http://127.0.0.1:11434`).
    #[must_use]
    pub fn default_local() -> Self {
        Self::new(DEFAULT_OLLAMA_URL)
    }

    /// Devuelve la URL base configurada (sin barra final).
    #[must_use]
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    async fn send_chat_request(
        &self,
        req: &CompiledLlmRequest,
        include_native_tools: bool,
        inject_fallback_tool_prompt: bool,
    ) -> std::result::Result<OllamaChatResponse, OllamaHttpError> {
        let url = format!("{}/api/chat", self.base_url);
        let mut messages = build_ollama_messages(&req.messages);

        if inject_fallback_tool_prompt && !req.tools.is_empty() {
            inject_compact_tools_into_messages(&mut messages, &req.tools);
        }

        let tools_payload = if include_native_tools && !req.tools.is_empty() {
            Some(
                req.tools
                    .iter()
                    .map(|t| OllamaTool {
                        kind: "function",
                        function: OllamaToolFunction {
                            name: &t.name,
                            description: &t.description,
                            parameters: &t.parameters_schema,
                        },
                    })
                    .collect::<Vec<_>>(),
            )
        } else {
            None
        };

        let payload = OllamaChatRequest {
            model: &req.model,
            messages,
            stream: false,
            options: OllamaChatOptions {
                num_ctx: req.max_context_tokens,
                temperature: req.temperature,
            },
            tools: tools_payload,
        };

        let resp = self
            .client
            .post(&url)
            .json(&payload)
            .send()
            .await
            .map_err(|e| {
                OllamaHttpError::Fatal(CorvusError::Llm(format!(
                    "Error de red comunicando con Ollama ({url}): {e}"
                )))
            })?;

        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            if status == StatusCode::BAD_REQUEST
                && include_native_tools
                && looks_like_unsupported_tools_error(&body)
            {
                return Err(OllamaHttpError::ToolsUnsupported(body));
            }
            return Err(OllamaHttpError::Fatal(CorvusError::Llm(format!(
                "Ollama respondió HTTP {status} en /api/chat: {body}"
            ))));
        }

        let parsed: OllamaChatResponse = resp.json().await.map_err(|e| {
            OllamaHttpError::Fatal(CorvusError::Llm(format!(
                "Respuesta JSON inválida de Ollama /api/chat: {e}"
            )))
        })?;

        Ok(parsed)
    }
}

#[async_trait]
impl LlmProvider for OllamaProvider {
    async fn chat(&self, req: CompiledLlmRequest) -> Result<LlmResponse> {
        let try_native = req.use_native_tools && !req.tools.is_empty();

        let raw_resp = match self.send_chat_request(&req, try_native, false).await {
            Ok(ok) => ok,
            Err(OllamaHttpError::ToolsUnsupported(msg)) => {
                warn!(
                    model = %req.model,
                    "Modelo en Ollama rechazó tools nativas ({msg}); reintentando sin campo 'tools'"
                );
                self.send_chat_request(&req, false, true)
                    .await
                    .map_err(OllamaHttpError::into_corvus_error)?
            }
            Err(OllamaHttpError::Fatal(err)) => return Err(err),
        };

        Ok(map_ollama_response(raw_resp))
    }

    async fn list_models(&self) -> Result<Vec<ModelInfo>> {
        let url = format!("{}/api/tags", self.base_url);
        let resp = self.client.get(&url).send().await.map_err(|e| {
            CorvusError::Llm(format!("No se pudo conectar con Ollama en {url}: {e}"))
        })?;

        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(CorvusError::Llm(format!(
                "Ollama respondió HTTP {status} en /api/tags: {body}"
            )));
        }

        let tags: OllamaTagsResponse = resp.json().await.map_err(|e| {
            CorvusError::Llm(format!("Respuesta JSON inválida de Ollama /api/tags: {e}"))
        })?;

        let models = tags
            .models
            .into_iter()
            .map(|entry| {
                let param_size = entry.details.and_then(|d| d.parameter_size);
                let suggested = suggest_profile(param_size.as_deref(), entry.size);
                ModelInfo {
                    name: entry.name,
                    size_bytes: entry.size,
                    parameter_size: param_size,
                    context_length: None,
                    suggested_profile: suggested,
                }
            })
            .collect();

        Ok(models)
    }

    fn provider_name(&self) -> &'static str {
        "ollama"
    }
}

/// Sugiere el [`CapabilityProfile`] adecuado para un modelo Ollama según su
/// `parameter_size` (`<= 14B` -> `LocalCompact`) o `size_bytes` (`<= 10 GiB` -> `LocalCompact`).
#[must_use]
pub fn suggest_profile(parameter_size: Option<&str>, size_bytes: Option<u64>) -> CapabilityProfile {
    if let Some(params_b) = parameter_size.and_then(parse_parameter_billions) {
        return if params_b <= COMPACT_PARAM_THRESHOLD_B {
            CapabilityProfile::LocalCompact
        } else {
            CapabilityProfile::LocalMedium
        };
    }

    if let Some(bytes) = size_bytes {
        return if bytes <= COMPACT_SIZE_THRESHOLD_BYTES {
            CapabilityProfile::LocalCompact
        } else {
            CapabilityProfile::LocalMedium
        };
    }

    CapabilityProfile::LocalCompact
}

fn parse_parameter_billions(raw: &str) -> Option<f64> {
    let upper = raw.trim().to_ascii_uppercase();
    if upper.is_empty() {
        return None;
    }

    if let Some(num_part) = upper.strip_suffix('B') {
        if let Some((left, right)) = num_part.split_once('X')
            && let (Ok(a), Ok(b)) = (left.trim().parse::<f64>(), right.trim().parse::<f64>())
        {
            return Some(a * b);
        }
        return num_part.trim().parse::<f64>().ok();
    }

    if let Some(num_part) = upper.strip_suffix('M') {
        return num_part.trim().parse::<f64>().ok().map(|m| m / 1_000.0);
    }

    if let Some(num_part) = upper.strip_suffix('K') {
        return num_part.trim().parse::<f64>().ok().map(|k| k / 1_000_000.0);
    }

    None
}

fn looks_like_unsupported_tools_error(body: &str) -> bool {
    let lower = body.to_ascii_lowercase();
    lower.contains("does not support tools")
        || lower.contains("not support tool")
        || lower.contains("tools is not supported")
        || lower.contains("tool calling")
}

fn inject_compact_tools_into_messages(
    messages: &mut Vec<OllamaChatMessage>,
    tools: &[ToolDefinition],
) {
    let instructions = format_compact_tools_instructions(tools);
    if let Some(first) = messages.first_mut()
        && first.role == "system"
    {
        if !first.content.contains("<tool_call>") {
            if !first.content.is_empty() {
                first.content.push_str("\n\n");
            }
            first.content.push_str(&instructions);
        }
        return;
    }

    messages.insert(
        0,
        OllamaChatMessage {
            role: "system",
            content: instructions,
            images: Vec::new(),
            tool_name: None,
        },
    );
}

fn strip_tag_blocks(
    input: &str,
    open_tag: &str,
    close_tag: &str,
    thoughts: &mut Vec<String>,
) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(start) = rest.find(open_tag) {
        out.push_str(&rest[..start]);
        let after_open = &rest[start + open_tag.len()..];
        if let Some(end) = after_open.find(close_tag) {
            let block = after_open[..end].trim();
            if !block.is_empty() {
                thoughts.push(block.to_string());
            }
            rest = &after_open[end + close_tag.len()..];
        } else {
            let block = after_open.trim();
            if !block.is_empty() {
                thoughts.push(block.to_string());
            }
            rest = "";
            break;
        }
    }
    out.push_str(rest);
    out
}

pub(crate) fn extract_inline_thinking(raw_content: &str) -> (String, Option<String>) {
    let mut thoughts = Vec::new();
    let stage1 = strip_tag_blocks(raw_content, "<think>", "</think>", &mut thoughts);
    let stage2 = strip_tag_blocks(&stage1, "<thought>", "</thought>", &mut thoughts);
    let cleaned = if thoughts.is_empty() {
        raw_content.to_string()
    } else {
        stage2.trim().to_string()
    };
    let combined = if thoughts.is_empty() {
        None
    } else {
        Some(thoughts.join("\n\n"))
    };
    (cleaned, combined)
}

pub(crate) fn strip_channel_markers(raw: &str) -> String {
    if !raw.contains("<|") && !raw.contains("<channel|>") {
        return raw.to_string();
    }
    let mut out = raw.to_string();
    for marker in [
        "<|channel>thought",
        "<channel|>",
        "<|thought|>",
        "<|/thought|>",
    ] {
        out = out.replace(marker, "");
    }
    out
}

fn build_ollama_messages(messages: &[ChatMessage]) -> Vec<OllamaChatMessage> {
    let mut out: Vec<OllamaChatMessage> = Vec::with_capacity(messages.len());
    let mut last_was_tool_result = false;

    for msg in messages {
        if msg.role == ChatRole::Tool {
            let tool_name = msg.tool_name.as_deref().unwrap_or("tool");
            let block = format!("[Resultado de herramienta '{tool_name}']\n{}", msg.content);
            if last_was_tool_result && let Some(prev) = out.last_mut() {
                prev.content.push_str("\n\n");
                prev.content.push_str(&block);
            } else {
                out.push(OllamaChatMessage {
                    role: "user",
                    content: block,
                    images: Vec::new(),
                    tool_name: None,
                });
                last_was_tool_result = true;
            }
            continue;
        }

        last_was_tool_result = false;
        out.push(OllamaChatMessage::from(msg));
    }

    out
}

fn map_ollama_response(raw: OllamaChatResponse) -> LlmResponse {
    let native_thought = raw
        .message
        .thinking
        .as_deref()
        .map(strip_channel_markers)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let sanitized_raw = strip_channel_markers(&raw.message.content);
    let (content, inline_thought) = extract_inline_thinking(&sanitized_raw);
    let thinking = match (native_thought, inline_thought) {
        (Some(a), Some(b)) => Some(format!("{a}\n\n{b}")),
        (Some(a), None) | (None, Some(a)) => Some(a),
        (None, None) => None,
    };
    let mut tool_calls: Vec<ToolCallRequest> = Vec::new();

    for (idx, tc) in raw.message.tool_calls.into_iter().enumerate() {
        let name = tc.function.name.trim().to_string();
        if name.is_empty() {
            continue;
        }
        let arguments = match normalize_tool_arguments(tc.function.arguments) {
            Ok(args) => args,
            Err(err) => {
                debug!(tool = %name, "Argumentos de tool_call nativa inválidos: {err}");
                continue;
            }
        };
        let id = tc
            .id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map_or_else(
                || format!("call_{}_{}", idx + 1, Uuid::new_v4().simple()),
                ToString::to_string,
            );

        tool_calls.push(ToolCallRequest {
            id,
            name,
            arguments,
        });
    }

    // Si Ollama no devolvió tool_calls estructuradas, intentamos extraerlas desde el texto.
    // Si hay `<tool_call>` malformado (Err), dejamos `tool_calls` vacío para que
    // `NativeAgentLoop` preserve el `LlmUsage` y dispare el ciclo de auto-reparación.
    if tool_calls.is_empty()
        && let Ok(parsed_from_text) = parse_tool_calls_from_text(&content)
    {
        tool_calls = parsed_from_text;
    }

    let prompt_tokens = raw.prompt_eval_count.unwrap_or(0);
    let completion_tokens = raw.eval_count.unwrap_or(0);
    let usage = LlmUsage {
        prompt_tokens,
        completion_tokens,
        total_tokens: prompt_tokens.saturating_add(completion_tokens),
    };

    LlmResponse {
        content,
        thinking,
        tool_calls,
        usage,
        raw_finish_reason: raw.done_reason,
    }
}

enum OllamaHttpError {
    ToolsUnsupported(String),
    Fatal(CorvusError),
}

impl OllamaHttpError {
    fn into_corvus_error(self) -> CorvusError {
        match self {
            Self::ToolsUnsupported(msg) => CorvusError::Llm(msg),
            Self::Fatal(err) => err,
        }
    }
}

#[derive(Serialize)]
struct OllamaChatRequest<'a> {
    model: &'a str,
    messages: Vec<OllamaChatMessage>,
    stream: bool,
    options: OllamaChatOptions,
    #[serde(skip_serializing_if = "Option::is_none")]
    tools: Option<Vec<OllamaTool<'a>>>,
}

#[derive(Serialize)]
struct OllamaChatOptions {
    num_ctx: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    temperature: Option<f32>,
}

#[derive(Serialize)]
struct OllamaTool<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    function: OllamaToolFunction<'a>,
}

#[derive(Serialize)]
struct OllamaToolFunction<'a> {
    name: &'a str,
    description: &'a str,
    parameters: &'a Value,
}

#[derive(Serialize)]
struct OllamaChatMessage {
    role: &'static str,
    content: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    images: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_name: Option<String>,
}

impl From<&ChatMessage> for OllamaChatMessage {
    fn from(msg: &ChatMessage) -> Self {
        let role = match msg.role {
            ChatRole::System => "system",
            ChatRole::User => "user",
            ChatRole::Assistant => "assistant",
            ChatRole::Tool => "tool",
        };
        let tool_name = if msg.role == ChatRole::Tool {
            msg.tool_name.clone()
        } else {
            None
        };
        Self {
            role,
            content: msg.content.clone(),
            images: msg.images.clone(),
            tool_name,
        }
    }
}

#[derive(Deserialize)]
struct OllamaChatResponse {
    message: OllamaResponseMessage,
    #[serde(default)]
    done_reason: Option<String>,
    #[serde(default)]
    prompt_eval_count: Option<usize>,
    #[serde(default)]
    eval_count: Option<usize>,
}

#[derive(Deserialize)]
struct OllamaResponseMessage {
    #[serde(default)]
    content: String,
    #[serde(default)]
    thinking: Option<String>,
    #[serde(default)]
    tool_calls: Vec<OllamaNativeToolCall>,
}

#[derive(Deserialize)]
struct OllamaNativeToolCall {
    #[serde(default)]
    id: Option<String>,
    function: OllamaNativeFunctionCall,
}

#[derive(Deserialize)]
struct OllamaNativeFunctionCall {
    name: String,
    #[serde(default)]
    arguments: Value,
}

#[derive(Deserialize)]
struct OllamaTagsResponse {
    #[serde(default)]
    models: Vec<OllamaTagEntry>,
}

#[derive(Deserialize)]
struct OllamaTagEntry {
    name: String,
    #[serde(default)]
    size: Option<u64>,
    #[serde(default)]
    details: Option<OllamaTagDetails>,
}

#[derive(Deserialize)]
struct OllamaTagDetails {
    #[serde(default)]
    parameter_size: Option<String>,
}
