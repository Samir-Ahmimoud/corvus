//! Proveedores HTTP nativos en Rust para OpenAI (y compatibles), Anthropic Claude y Google Gemini.

use std::time::Duration;

use async_trait::async_trait;
use corvus_core::{
    CapabilityProfile, ChatRole, CompiledLlmRequest, CorvusError, LlmProvider, LlmResponse,
    LlmUsage, ModelInfo, Result, ToolCallRequest, ToolDefinition,
};
use reqwest::StatusCode;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::compiler::format_compact_tools_instructions;
use crate::ollama::{extract_inline_thinking, strip_channel_markers};
use crate::tools::{normalize_tool_arguments, parse_tool_calls_from_text};

const CLOUD_HTTP_TIMEOUT_SECS: u64 = 180;

enum NormalizedTurn {
    User { text: String, images: Vec<String> },
    Assistant { text: String },
}

fn prepare_cloud_messages(
    req: &CompiledLlmRequest,
    inject_compact_tools: bool,
) -> (Option<String>, Vec<NormalizedTurn>) {
    let mut system_sections: Vec<String> = Vec::new();
    let mut turns: Vec<NormalizedTurn> = Vec::new();
    let mut last_was_tool_result = false;

    for msg in &req.messages {
        match msg.role {
            ChatRole::System => {
                let t = msg.content.trim();
                if !t.is_empty() {
                    system_sections.push(t.to_string());
                }
            }
            ChatRole::Tool => {
                let tool_name = msg.tool_name.as_deref().unwrap_or("tool");
                let block = format!("[Resultado de herramienta '{tool_name}']\n{}", msg.content);
                if last_was_tool_result
                    && let Some(NormalizedTurn::User { text, .. }) = turns.last_mut()
                {
                    text.push_str("\n\n");
                    text.push_str(&block);
                } else {
                    turns.push(NormalizedTurn::User {
                        text: block,
                        images: Vec::new(),
                    });
                    last_was_tool_result = true;
                }
            }
            ChatRole::User => {
                last_was_tool_result = false;
                turns.push(NormalizedTurn::User {
                    text: msg.content.clone(),
                    images: msg.images.clone(),
                });
            }
            ChatRole::Assistant => {
                last_was_tool_result = false;
                turns.push(NormalizedTurn::Assistant {
                    text: msg.content.clone(),
                });
            }
        }
    }

    if inject_compact_tools && !req.tools.is_empty() {
        let instructions = format_compact_tools_instructions(&req.tools);
        if !system_sections.iter().any(|s| s.contains("<tool_call>")) {
            system_sections.push(instructions);
        }
    }

    let system_prompt = if system_sections.is_empty() {
        None
    } else {
        Some(system_sections.join("\n\n"))
    };

    (system_prompt, turns)
}

fn combine_thinking(native: Option<&str>, inline: Option<String>) -> Option<String> {
    let clean_native = native
        .map(strip_channel_markers)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    match (clean_native, inline) {
        (Some(a), Some(b)) => Some(format!("{a}\n\n{b}")),
        (Some(a), None) | (None, Some(a)) => Some(a),
        (None, None) => None,
    }
}

fn build_http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(CLOUD_HTTP_TIMEOUT_SECS))
        .build()
        .unwrap_or_else(|_| reqwest::Client::new())
}

/// Cliente nativo compatible con la API OpenAI (`/chat/completions` y `/models`).
#[derive(Debug, Clone)]
pub struct OpenAiCompatProvider {
    base_url: String,
    api_key: String,
    provider_id: String,
    client: reqwest::Client,
}

impl OpenAiCompatProvider {
    #[must_use]
    pub fn new(
        base_url: impl Into<String>,
        api_key: impl Into<String>,
        provider_id: impl Into<String>,
    ) -> Self {
        let mut url = base_url.into().trim().trim_end_matches('/').to_string();
        for suffix in ["/chat/completions", "/models"] {
            if let Some(stripped) = url.strip_suffix(suffix) {
                url = stripped.trim_end_matches('/').to_string();
            }
        }
        if matches!(
            url.as_str(),
            "https://api.openai.com"
                | "https://api.deepseek.com"
                | "https://api.x.ai"
                | "https://openrouter.ai/api"
                | "https://opencode.ai/zen"
                | "https://api.groq.com/openai"
                | "http://127.0.0.1:1234"
                | "http://localhost:1234"
        ) {
            url.push_str("/v1");
        }
        Self {
            base_url: url,
            api_key: api_key.into(),
            provider_id: provider_id.into(),
            client: build_http_client(),
        }
    }

    fn apply_headers(&self, builder: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        let mut builder = builder.header("Accept", "application/json");
        if !self.api_key.trim().is_empty() {
            builder = builder.bearer_auth(self.api_key.trim());
        }
        if self.base_url.contains("openrouter.ai") {
            builder = builder
                .header("HTTP-Referer", "https://corvus.local")
                .header("X-Title", "Corvus ADE");
        }
        builder
    }

    fn build_openai_messages(req: &CompiledLlmRequest, inject_compact_tools: bool) -> Vec<Value> {
        let (system_prompt, turns) = prepare_cloud_messages(req, inject_compact_tools);
        let mut out = Vec::with_capacity(turns.len() + 1);
        if let Some(sys) = system_prompt {
            out.push(json!({ "role": "system", "content": sys }));
        }
        for turn in turns {
            match turn {
                NormalizedTurn::User { text, images } => {
                    if images.is_empty() {
                        out.push(json!({ "role": "user", "content": text }));
                    } else {
                        let mut parts = vec![json!({ "type": "text", "text": text })];
                        for b64 in images {
                            parts.push(json!({
                                "type": "image_url",
                                "image_url": { "url": format!("data:image/png;base64,{b64}") }
                            }));
                        }
                        out.push(json!({ "role": "user", "content": parts }));
                    }
                }
                NormalizedTurn::Assistant { text } => {
                    out.push(json!({ "role": "assistant", "content": text }));
                }
            }
        }
        out
    }
}

#[async_trait]
impl LlmProvider for OpenAiCompatProvider {
    async fn chat(&self, req: CompiledLlmRequest) -> Result<LlmResponse> {
        let url = format!("{}/chat/completions", self.base_url);
        let use_native_tools = req.use_native_tools && !req.tools.is_empty();
        let messages = Self::build_openai_messages(&req, !use_native_tools);

        let mut payload = Map::new();
        payload.insert("model".to_string(), Value::String(req.model.clone()));
        payload.insert("messages".to_string(), Value::Array(messages));
        if let Some(temp) = req.temperature {
            payload.insert("temperature".to_string(), json!(temp));
        }
        if use_native_tools {
            let tools: Vec<Value> = req
                .tools
                .iter()
                .map(|t| {
                    json!({
                        "type": "function",
                        "function": {
                            "name": t.name,
                            "description": t.description,
                            "parameters": t.parameters_schema,
                        }
                    })
                })
                .collect();
            payload.insert("tools".to_string(), Value::Array(tools));
        }

        let resp = self
            .apply_headers(self.client.post(&url))
            .json(&Value::Object(payload))
            .send()
            .await
            .map_err(|e| {
                CorvusError::Llm(format!(
                    "Error HTTP conectando con {} ({url}): {e}",
                    self.provider_id
                ))
            })?;
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            return Err(CorvusError::Llm(format!(
                "{} respondió HTTP {status}: {body}",
                self.provider_id
            )));
        }

        let parsed: Value = serde_json::from_str(&body).map_err(|e| {
            CorvusError::Llm(format!(
                "Respuesta JSON inválida de {}: {e}",
                self.provider_id
            ))
        })?;

        let choice = parsed
            .get("choices")
            .and_then(Value::as_array)
            .and_then(|arr| arr.first())
            .ok_or_else(|| {
                CorvusError::Llm(format!(
                    "{} devolvió respuesta sin choices: {body}",
                    self.provider_id
                ))
            })?;

        let msg_obj = choice.get("message").unwrap_or(&Value::Null);
        let raw_content = msg_obj
            .get("content")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let raw_reasoning = msg_obj
            .get("reasoning_content")
            .or_else(|| msg_obj.get("reasoning"))
            .and_then(Value::as_str);

        let sanitized_raw = strip_channel_markers(&raw_content);
        let (content, inline_thought) = extract_inline_thinking(&sanitized_raw);
        let thinking = combine_thinking(raw_reasoning, inline_thought);

        let mut tool_calls = Vec::new();
        if let Some(tcs) = msg_obj.get("tool_calls").and_then(Value::as_array) {
            for (idx, tc) in tcs.iter().enumerate() {
                let func = tc.get("function").unwrap_or(&Value::Null);
                let Some(name) = func
                    .get("name")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                else {
                    continue;
                };
                let raw_args = func.get("arguments").cloned().unwrap_or_else(|| json!({}));
                let Ok(arguments) = normalize_tool_arguments(raw_args) else {
                    continue;
                };
                let id = tc
                    .get("id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map_or_else(
                        || format!("call_{}_{}", idx + 1, Uuid::new_v4().simple()),
                        ToString::to_string,
                    );
                tool_calls.push(ToolCallRequest {
                    id,
                    name: name.to_string(),
                    arguments,
                });
            }
        }
        if tool_calls.is_empty()
            && let Ok(parsed_text_calls) = parse_tool_calls_from_text(&content)
        {
            tool_calls = parsed_text_calls;
        }

        let usage_obj = parsed.get("usage").unwrap_or(&Value::Null);
        let prompt_tokens = usage_obj
            .get("prompt_tokens")
            .and_then(Value::as_u64)
            .and_then(|v| usize::try_from(v).ok())
            .unwrap_or(0);
        let completion_tokens = usage_obj
            .get("completion_tokens")
            .and_then(Value::as_u64)
            .and_then(|v| usize::try_from(v).ok())
            .unwrap_or(0);
        let total_tokens = usage_obj
            .get("total_tokens")
            .and_then(Value::as_u64)
            .and_then(|v| usize::try_from(v).ok())
            .unwrap_or_else(|| prompt_tokens.saturating_add(completion_tokens));

        Ok(LlmResponse {
            content,
            thinking,
            tool_calls,
            usage: LlmUsage {
                prompt_tokens,
                completion_tokens,
                total_tokens,
            },
            raw_finish_reason: choice
                .get("finish_reason")
                .and_then(Value::as_str)
                .map(ToString::to_string),
        })
    }

    async fn list_models(&self) -> Result<Vec<ModelInfo>> {
        let primary_url = format!("{}/models", self.base_url);
        let mut resp = self
            .apply_headers(self.client.get(&primary_url))
            .send()
            .await
            .map_err(|e| {
                CorvusError::Llm(format!(
                    "No se pudo consultar modelos en {} ({primary_url}): {e}",
                    self.provider_id
                ))
            })?;
        if resp.status() == StatusCode::NOT_FOUND
            && !self.base_url.contains("/v1")
            && !self.base_url.contains("/v2")
        {
            let fallback_url = format!("{}/v1/models", self.base_url);
            if let Ok(alt) = self
                .apply_headers(self.client.get(&fallback_url))
                .send()
                .await
            {
                resp = alt;
            }
        }
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
            return Err(CorvusError::Llm(format!(
                "Credenciales rechazadas por {} (HTTP {status}): {body}",
                self.provider_id
            )));
        }
        if !status.is_success() {
            return Err(CorvusError::Llm(format!(
                "{} respondió HTTP {status} en /models: {body}",
                self.provider_id
            )));
        }
        let parsed: Value = serde_json::from_str(&body).map_err(|e| {
            CorvusError::Llm(format!(
                "JSON inválido en /models de {}: {e}",
                self.provider_id
            ))
        })?;
        let items: Vec<Value> = if let Some(arr) = parsed.get("data").and_then(Value::as_array) {
            arr.clone()
        } else if let Some(arr) = parsed.get("models").and_then(Value::as_array) {
            arr.clone()
        } else if let Some(arr) = parsed.as_array() {
            arr.clone()
        } else {
            Vec::new()
        };
        let mut models = Vec::new();
        for item in items {
            let model_name = item
                .get("id")
                .or_else(|| item.get("name"))
                .and_then(Value::as_str)
                .or_else(|| item.as_str());
            if let Some(id) = model_name.map(str::trim).filter(|s| !s.is_empty()) {
                models.push(ModelInfo {
                    name: id.to_string(),
                    size_bytes: None,
                    parameter_size: None,
                    context_length: Some(CapabilityProfile::Frontier.effective_context_tokens()),
                    suggested_profile: CapabilityProfile::Frontier,
                });
            }
        }
        Ok(models)
    }

    fn provider_name(&self) -> &'static str {
        "openai_compatible"
    }
}

/// Cliente HTTP nativo para Anthropic Claude (`/v1/messages` y `/v1/models`).
#[derive(Debug, Clone)]
pub struct AnthropicProvider {
    base_url: String,
    token: String,
    use_bearer: bool,
    client: reqwest::Client,
}

impl AnthropicProvider {
    #[must_use]
    pub fn new(base_url: impl Into<String>, token: impl Into<String>, use_bearer: bool) -> Self {
        let trimmed = base_url.into().trim_end_matches('/').to_string();
        let normalized = trimmed.strip_suffix("/v1").unwrap_or(&trimmed).to_string();
        Self {
            base_url: normalized,
            token: token.into(),
            use_bearer,
            client: build_http_client(),
        }
    }

    fn apply_auth(&self, builder: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        let trimmed = self.token.trim();
        let effective_bearer = self.use_bearer || trimmed.starts_with("sk-ant-oat");
        let builder = builder
            .header("Accept", "application/json")
            .header("anthropic-version", "2023-06-01");
        if effective_bearer {
            builder
                .bearer_auth(trimmed)
                .header("anthropic-beta", "oauth-2025-04-20")
        } else {
            builder.header("x-api-key", trimmed)
        }
    }
}

#[async_trait]
impl LlmProvider for AnthropicProvider {
    async fn chat(&self, req: CompiledLlmRequest) -> Result<LlmResponse> {
        let url = format!("{}/v1/messages", self.base_url);
        let use_native_tools = req.use_native_tools && !req.tools.is_empty();
        let (system_prompt, turns) = prepare_cloud_messages(&req, !use_native_tools);

        // Anthropic exige alternancia limpia y comenzar con rol `user`.
        let mut msg_values: Vec<Value> = Vec::with_capacity(turns.len());
        let mut last_role = "";
        for turn in turns {
            match turn {
                NormalizedTurn::User { text, images } => {
                    let mut blocks = Vec::new();
                    for b64 in images {
                        blocks.push(json!({
                            "type": "image",
                            "source": {
                                "type": "base64",
                                "media_type": "image/png",
                                "data": b64
                            }
                        }));
                    }
                    blocks.push(json!({ "type": "text", "text": text }));
                    if last_role == "user"
                        && let Some(prev) = msg_values.last_mut()
                        && let Some(arr) = prev.get_mut("content").and_then(Value::as_array_mut)
                    {
                        arr.extend(blocks);
                    } else {
                        msg_values.push(json!({ "role": "user", "content": blocks }));
                        last_role = "user";
                    }
                }
                NormalizedTurn::Assistant { text } => {
                    if msg_values.is_empty() {
                        msg_values.push(json!({ "role": "user", "content": [{ "type": "text", "text": "Continúa." }] }));
                    }
                    if last_role == "assistant"
                        && let Some(prev) = msg_values.last_mut()
                        && let Some(prev_txt) = prev
                            .get("content")
                            .and_then(Value::as_str)
                            .map(str::to_owned)
                    {
                        let merged = format!("{prev_txt}\n\n{text}");
                        prev["content"] = Value::String(merged);
                    } else {
                        msg_values.push(json!({ "role": "assistant", "content": text }));
                        last_role = "assistant";
                    }
                }
            }
        }

        let mut payload = Map::new();
        payload.insert("model".to_string(), Value::String(req.model.clone()));
        payload.insert("max_tokens".to_string(), json!(4096));
        payload.insert("messages".to_string(), Value::Array(msg_values));
        if let Some(sys) = system_prompt {
            payload.insert("system".to_string(), Value::String(sys));
        }
        if let Some(temp) = req.temperature {
            payload.insert("temperature".to_string(), json!(temp));
        }
        if use_native_tools {
            let tools: Vec<Value> = req
                .tools
                .iter()
                .map(|t| {
                    json!({
                        "name": t.name,
                        "description": t.description,
                        "input_schema": t.parameters_schema,
                    })
                })
                .collect();
            payload.insert("tools".to_string(), Value::Array(tools));
        }

        let resp = self
            .apply_auth(self.client.post(&url))
            .json(&Value::Object(payload))
            .send()
            .await
            .map_err(|e| {
                CorvusError::Llm(format!("Error HTTP comunicando con Anthropic ({url}): {e}"))
            })?;

        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            return Err(CorvusError::Llm(format!(
                "Anthropic respondió HTTP {status}: {body}"
            )));
        }

        let parsed: Value = serde_json::from_str(&body)
            .map_err(|e| CorvusError::Llm(format!("JSON inválido de Anthropic: {e}")))?;

        let mut text_parts = Vec::new();
        let mut thinking_parts = Vec::new();
        let mut tool_calls = Vec::new();

        if let Some(blocks) = parsed.get("content").and_then(Value::as_array) {
            for (idx, block) in blocks.iter().enumerate() {
                let kind = block.get("type").and_then(Value::as_str).unwrap_or("");
                match kind {
                    "thinking" => {
                        if let Some(t) = block.get("thinking").and_then(Value::as_str)
                            && !t.trim().is_empty()
                        {
                            thinking_parts.push(t.trim().to_string());
                        }
                    }
                    "text" => {
                        if let Some(t) = block.get("text").and_then(Value::as_str) {
                            text_parts.push(t.to_string());
                        }
                    }
                    "tool_use" => {
                        if let Some(name) = block
                            .get("name")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                        {
                            let input = block.get("input").cloned().unwrap_or_else(|| json!({}));
                            let arguments =
                                normalize_tool_arguments(input).unwrap_or_else(|_| json!({}));
                            let id = block
                                .get("id")
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .map_or_else(
                                    || format!("call_{}_{}", idx + 1, Uuid::new_v4().simple()),
                                    ToString::to_string,
                                );
                            tool_calls.push(ToolCallRequest {
                                id,
                                name: name.to_string(),
                                arguments,
                            });
                        }
                    }
                    _ => {}
                }
            }
        }

        let joined_raw = strip_channel_markers(&text_parts.join("\n"));
        let (content, inline_thought) = extract_inline_thinking(&joined_raw);
        let native_thought = if thinking_parts.is_empty() {
            None
        } else {
            Some(thinking_parts.join("\n\n"))
        };
        let thinking = combine_thinking(native_thought.as_deref(), inline_thought);

        if tool_calls.is_empty()
            && let Ok(parsed_text_calls) = parse_tool_calls_from_text(&content)
        {
            tool_calls = parsed_text_calls;
        }

        let usage = parsed.get("usage").unwrap_or(&Value::Null);
        let prompt_tokens = usage
            .get("input_tokens")
            .and_then(Value::as_u64)
            .and_then(|v| usize::try_from(v).ok())
            .unwrap_or(0);
        let completion_tokens = usage
            .get("output_tokens")
            .and_then(Value::as_u64)
            .and_then(|v| usize::try_from(v).ok())
            .unwrap_or(0);

        Ok(LlmResponse {
            content,
            thinking,
            tool_calls,
            usage: LlmUsage {
                prompt_tokens,
                completion_tokens,
                total_tokens: prompt_tokens.saturating_add(completion_tokens),
            },
            raw_finish_reason: parsed
                .get("stop_reason")
                .and_then(Value::as_str)
                .map(ToString::to_string),
        })
    }

    async fn list_models(&self) -> Result<Vec<ModelInfo>> {
        let url = format!("{}/v1/models", self.base_url);
        let resp = self
            .apply_auth(self.client.get(&url))
            .send()
            .await
            .map_err(|e| {
                CorvusError::Llm(format!("Error conectando con Anthropic ({url}): {e}"))
            })?;

        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
            return Err(CorvusError::Llm(format!(
                "Credenciales Anthropic rechazadas (HTTP {status}): {body}"
            )));
        }

        let mut models = Vec::new();
        if status.is_success()
            && let Ok(parsed) = serde_json::from_str::<Value>(&body)
            && let Some(arr) = parsed.get("data").and_then(Value::as_array)
        {
            for item in arr {
                if let Some(id) = item.get("id").and_then(Value::as_str) {
                    models.push(ModelInfo {
                        name: id.to_string(),
                        size_bytes: None,
                        parameter_size: None,
                        context_length: Some(
                            CapabilityProfile::Frontier.effective_context_tokens(),
                        ),
                        suggested_profile: CapabilityProfile::Frontier,
                    });
                }
            }
        }

        if models.is_empty() {
            for fallback in [
                "claude-sonnet-4-20250514",
                "claude-opus-4-20250514",
                "claude-3-7-sonnet-latest",
                "claude-3-5-haiku-latest",
            ] {
                models.push(ModelInfo {
                    name: fallback.to_string(),
                    size_bytes: None,
                    parameter_size: None,
                    context_length: Some(CapabilityProfile::Frontier.effective_context_tokens()),
                    suggested_profile: CapabilityProfile::Frontier,
                });
            }
        }
        Ok(models)
    }

    fn provider_name(&self) -> &'static str {
        "anthropic"
    }
}

/// Cliente HTTP nativo para Google Gemini REST API (`/v1beta/models/*`).
#[derive(Debug, Clone)]
pub struct GeminiProvider {
    base_url: String,
    token: String,
    use_bearer: bool,
    client: reqwest::Client,
}

impl GeminiProvider {
    #[must_use]
    pub fn new(base_url: impl Into<String>, token: impl Into<String>, use_bearer: bool) -> Self {
        let mut normalized = base_url.into().trim().trim_end_matches('/').to_string();
        for suffix in ["/models", "/v1beta", "/v1"] {
            if let Some(stripped) = normalized.strip_suffix(suffix) {
                normalized = stripped.trim_end_matches('/').to_string();
            }
        }
        Self {
            base_url: normalized,
            token: token.into(),
            use_bearer,
            client: build_http_client(),
        }
    }

    fn apply_auth(&self, builder: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        if self.use_bearer {
            builder.bearer_auth(self.token.trim())
        } else {
            builder.header("x-goog-api-key", self.token.trim())
        }
    }
}

fn sanitize_gemini_schema(schema: &Value) -> Value {
    match schema {
        Value::Object(map) => {
            let mut clean = Map::new();
            for (k, v) in map {
                match k.as_str() {
                    "$schema" | "additionalProperties" | "minimum" | "maximum" => {}
                    "properties" => {
                        if let Some(props) = v.as_object() {
                            let mut sub = Map::new();
                            for (pk, pv) in props {
                                sub.insert(pk.clone(), sanitize_gemini_schema(pv));
                            }
                            clean.insert(k.clone(), Value::Object(sub));
                        }
                    }
                    "items" => {
                        clean.insert(k.clone(), sanitize_gemini_schema(v));
                    }
                    _ => {
                        clean.insert(k.clone(), v.clone());
                    }
                }
            }
            if !clean.contains_key("type") {
                clean.insert("type".to_string(), Value::String("object".to_string()));
            }
            Value::Object(clean)
        }
        other => other.clone(),
    }
}

fn build_gemini_tool_declarations(tools: &[ToolDefinition]) -> Value {
    let decls: Vec<Value> = tools
        .iter()
        .map(|t| {
            json!({
                "name": t.name,
                "description": t.description,
                "parameters": sanitize_gemini_schema(&t.parameters_schema),
            })
        })
        .collect();
    json!([{ "functionDeclarations": decls }])
}

#[async_trait]
impl LlmProvider for GeminiProvider {
    async fn chat(&self, req: CompiledLlmRequest) -> Result<LlmResponse> {
        let model_id = req.model.strip_prefix("models/").unwrap_or(&req.model);
        let url = format!("{}/v1beta/models/{model_id}:generateContent", self.base_url);
        let use_native_tools = req.use_native_tools && !req.tools.is_empty();
        let (system_prompt, turns) = prepare_cloud_messages(&req, !use_native_tools);

        let contents: Vec<Value> = turns
            .into_iter()
            .map(|turn| match turn {
                NormalizedTurn::User { text, images } => {
                    let mut parts = vec![json!({ "text": text })];
                    for b64 in images {
                        parts.push(json!({
                            "inlineData": {
                                "mimeType": "image/png",
                                "data": b64
                            }
                        }));
                    }
                    json!({ "role": "user", "parts": parts })
                }
                NormalizedTurn::Assistant { text } => {
                    json!({ "role": "model", "parts": [{ "text": text }] })
                }
            })
            .collect();

        let mut payload = Map::new();
        payload.insert("contents".to_string(), Value::Array(contents));
        if let Some(sys) = system_prompt {
            payload.insert(
                "systemInstruction".to_string(),
                json!({ "parts": [{ "text": sys }] }),
            );
        }
        if let Some(temp) = req.temperature {
            payload.insert(
                "generationConfig".to_string(),
                json!({ "temperature": temp }),
            );
        }
        if use_native_tools {
            payload.insert(
                "tools".to_string(),
                build_gemini_tool_declarations(&req.tools),
            );
        }

        let resp = self
            .apply_auth(self.client.post(&url))
            .json(&Value::Object(payload))
            .send()
            .await
            .map_err(|e| {
                CorvusError::Llm(format!("Error HTTP comunicando con Gemini ({url}): {e}"))
            })?;

        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            return Err(CorvusError::Llm(format!(
                "Gemini respondió HTTP {status}: {body}"
            )));
        }

        let parsed: Value = serde_json::from_str(&body)
            .map_err(|e| CorvusError::Llm(format!("JSON inválido de Gemini: {e}")))?;

        let candidate = parsed
            .get("candidates")
            .and_then(Value::as_array)
            .and_then(|arr| arr.first())
            .ok_or_else(|| CorvusError::Llm(format!("Gemini no devolvió candidates: {body}")))?;

        let mut text_parts = Vec::new();
        let mut thought_parts = Vec::new();
        let mut tool_calls = Vec::new();

        if let Some(parts) = candidate
            .get("content")
            .and_then(|c| c.get("parts"))
            .and_then(Value::as_array)
        {
            for (idx, part) in parts.iter().enumerate() {
                if part.get("thought").and_then(Value::as_bool) == Some(true)
                    && let Some(t) = part.get("text").and_then(Value::as_str)
                {
                    if !t.trim().is_empty() {
                        thought_parts.push(t.trim().to_string());
                    }
                    continue;
                }
                if let Some(t) = part.get("text").and_then(Value::as_str) {
                    text_parts.push(t.to_string());
                }
                if let Some(fc) = part.get("functionCall").and_then(Value::as_object)
                    && let Some(name) = fc
                        .get("name")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                {
                    let args = fc.get("args").cloned().unwrap_or_else(|| json!({}));
                    let arguments = normalize_tool_arguments(args).unwrap_or_else(|_| json!({}));
                    tool_calls.push(ToolCallRequest {
                        id: format!("call_{}_{}", idx + 1, Uuid::new_v4().simple()),
                        name: name.to_string(),
                        arguments,
                    });
                }
            }
        }

        let joined_raw = strip_channel_markers(&text_parts.join("\n"));
        let (content, inline_thought) = extract_inline_thinking(&joined_raw);
        let native_thought = if thought_parts.is_empty() {
            None
        } else {
            Some(thought_parts.join("\n\n"))
        };
        let thinking = combine_thinking(native_thought.as_deref(), inline_thought);

        if tool_calls.is_empty()
            && let Ok(parsed_text_calls) = parse_tool_calls_from_text(&content)
        {
            tool_calls = parsed_text_calls;
        }

        let usage = parsed.get("usageMetadata").unwrap_or(&Value::Null);
        let prompt_tokens = usage
            .get("promptTokenCount")
            .and_then(Value::as_u64)
            .and_then(|v| usize::try_from(v).ok())
            .unwrap_or(0);
        let completion_tokens = usage
            .get("candidatesTokenCount")
            .and_then(Value::as_u64)
            .and_then(|v| usize::try_from(v).ok())
            .unwrap_or(0);
        let total_tokens = usage
            .get("totalTokenCount")
            .and_then(Value::as_u64)
            .and_then(|v| usize::try_from(v).ok())
            .unwrap_or_else(|| prompt_tokens.saturating_add(completion_tokens));

        Ok(LlmResponse {
            content,
            thinking,
            tool_calls,
            usage: LlmUsage {
                prompt_tokens,
                completion_tokens,
                total_tokens,
            },
            raw_finish_reason: candidate
                .get("finishReason")
                .and_then(Value::as_str)
                .map(ToString::to_string),
        })
    }

    async fn list_models(&self) -> Result<Vec<ModelInfo>> {
        let url = format!("{}/v1beta/models", self.base_url);
        let resp = self
            .apply_auth(self.client.get(&url))
            .send()
            .await
            .map_err(|e| CorvusError::Llm(format!("Error conectando con Gemini ({url}): {e}")))?;
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            return Err(CorvusError::Llm(format!(
                "Gemini respondió HTTP {status} en /v1beta/models: {body}"
            )));
        }
        let parsed: Value = serde_json::from_str(&body).map_err(|e| {
            CorvusError::Llm(format!("JSON inválido en /v1beta/models de Gemini: {e}"))
        })?;
        let mut models = Vec::new();
        if let Some(arr) = parsed.get("models").and_then(Value::as_array) {
            for item in arr {
                if let Some(raw_name) = item.get("name").and_then(Value::as_str) {
                    let name = raw_name.strip_prefix("models/").unwrap_or(raw_name);
                    models.push(ModelInfo {
                        name: name.to_string(),
                        size_bytes: None,
                        parameter_size: None,
                        context_length: Some(
                            CapabilityProfile::Frontier.effective_context_tokens(),
                        ),
                        suggested_profile: CapabilityProfile::Frontier,
                    });
                }
            }
        }
        models.sort_by_key(|m| !m.name.starts_with("gemini"));
        Ok(models)
    }

    fn provider_name(&self) -> &'static str {
        "gemini"
    }
}
