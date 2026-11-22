//! Compilador de contexto dependiente del perfil de capacidades del modelo (D-09).

use corvus_core::{CapabilityProfile, ChatMessage, ChatRole, CompiledLlmRequest, ToolDefinition};
use serde_json::Value;

use crate::tools::truncate_chars;

/// Sobrecarga fija aproximada por mensaje (roles, delimitadores, metadatos).
const PER_MESSAGE_TOKEN_OVERHEAD: usize = 4;
/// Longitud máxima por fragmento de memoria en modo `summary_only_memory`.
const COMPACT_MEMORY_SNIPPET_CHARS: usize = 220;
/// Longitud máxima por fragmento de memoria en modo completo (`Frontier`).
const FULL_MEMORY_SNIPPET_CHARS: usize = 1_200;

/// Compilador de contexto que adapta herramientas, memoria e historial al `CapabilityProfile`.
pub struct ContextCompiler;

/// Estima de forma conservadora los tokens de una cadena (`chars / 4` redondeado arriba + ~10% de margen).
#[must_use]
pub fn estimate_tokens(text: &str) -> usize {
    if text.is_empty() {
        return 0;
    }
    let base = text.chars().count().div_ceil(4);
    let margin = base.div_ceil(10);
    base.saturating_add(margin)
}

impl ContextCompiler {
    /// Alias asociado de [`estimate_tokens`].
    #[must_use]
    pub fn estimate_tokens(text: &str) -> usize {
        estimate_tokens(text)
    }

    /// Compila una petición LLM ajustada al presupuesto y capacidades del perfil indicado.
    #[must_use]
    pub fn compile(
        model: &str,
        profile: CapabilityProfile,
        system_rules: &str,
        memory_snippets: &[String],
        history: &[ChatMessage],
        available_tools: &[ToolDefinition],
    ) -> CompiledLlmRequest {
        let caps = profile.capabilities();
        let prompt_budget = (caps.effective_context_tokens * 3) / 4;

        // 1. Seleccionar herramientas priorizando `essential == true` sin alterar orden relativo.
        let selected_tools = select_tools(available_tools, caps.max_tools_exposed);
        let use_native_tools = caps.prefer_native_tool_calling && !selected_tools.is_empty();

        // Estimar presupuesto reservado por esquemas JSON nativos si se envían fuera del prompt.
        let native_tools_tokens = if use_native_tools {
            selected_tools
                .iter()
                .map(|t| {
                    let schema_str = t.parameters_schema.to_string();
                    estimate_tokens(&t.name)
                        + estimate_tokens(&t.description)
                        + estimate_tokens(&schema_str)
                        + 8
                })
                .sum()
        } else {
            0
        };

        // 2. Construir el bloque de sistema (reglas + memoria compactada + herramientas si no son nativas).
        let memory_budget = if caps.summary_only_memory {
            (prompt_budget * 15) / 100
        } else {
            (prompt_budget * 25) / 100
        };

        let mut system_sections: Vec<String> = Vec::new();
        let rules_trimmed = system_rules.trim();
        if !rules_trimmed.is_empty() {
            system_sections.push(rules_trimmed.to_string());
        }

        // Incorporar posibles mensajes System heredados del historial para mantener un único mensaje System inicial.
        for msg in history {
            if msg.role == ChatRole::System {
                let extra = msg.content.trim();
                if !extra.is_empty() && !rules_trimmed.contains(extra) {
                    system_sections.push(extra.to_string());
                }
            }
        }

        if let Some(memory_block) =
            compile_memory_section(memory_snippets, caps.summary_only_memory, memory_budget)
        {
            system_sections.push(memory_block);
        }

        if !caps.prefer_native_tool_calling && !selected_tools.is_empty() {
            system_sections.push(format_compact_tools_instructions(&selected_tools));
        }

        let system_content = system_sections.join("\n\n");
        let system_msg = ChatMessage {
            role: ChatRole::System,
            content: system_content,
            images: Vec::new(),
            tool_call_id: None,
            tool_name: None,
        };

        // 3. Compactar historial preservando System, primer User y cola reciente.
        let conversation: Vec<&ChatMessage> = history
            .iter()
            .filter(|m| m.role != ChatRole::System)
            .collect();

        let used_fixed = estimate_message_tokens(&system_msg).saturating_add(native_tools_tokens);
        let history_budget = prompt_budget.saturating_sub(used_fixed);

        let mut compiled_messages = vec![system_msg];
        compact_history_into(&conversation, history_budget, &mut compiled_messages);

        let temperature = match profile {
            CapabilityProfile::LocalCompact => Some(0.1),
            CapabilityProfile::LocalMedium | CapabilityProfile::Frontier => Some(0.2),
        };

        CompiledLlmRequest {
            model: model.to_string(),
            profile,
            messages: compiled_messages,
            tools: selected_tools,
            max_context_tokens: caps.effective_context_tokens,
            temperature,
            use_native_tools,
        }
    }
}

fn select_tools(available_tools: &[ToolDefinition], max_tools: usize) -> Vec<ToolDefinition> {
    if max_tools == 0 {
        return Vec::new();
    }
    let mut ordered: Vec<&ToolDefinition> = available_tools.iter().collect();
    ordered.sort_by_key(|tool| !tool.essential);
    ordered.into_iter().take(max_tools).cloned().collect()
}

fn compile_memory_section(
    snippets: &[String],
    summary_only: bool,
    token_budget: usize,
) -> Option<String> {
    let non_empty: Vec<&str> = snippets
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect();
    if non_empty.is_empty() || token_budget == 0 {
        return None;
    }

    let max_snippet_chars = if summary_only {
        COMPACT_MEMORY_SNIPPET_CHARS
    } else {
        FULL_MEMORY_SNIPPET_CHARS
    };

    let mut lines = Vec::new();
    let header = if summary_only {
        "## Memoria relevante (resumen compacto)"
    } else {
        "## Memoria relevante"
    };
    let mut used_tokens = estimate_tokens(header) + 2;
    let mut omitted = 0usize;

    for raw in non_empty {
        let normalized = if summary_only {
            let one_line = raw.split_whitespace().collect::<Vec<_>>().join(" ");
            truncate_chars(&one_line, max_snippet_chars)
        } else {
            truncate_chars(raw, max_snippet_chars)
        };
        let bullet = format!("- {normalized}");
        let cost = estimate_tokens(&bullet) + 1;
        if used_tokens.saturating_add(cost) > token_budget {
            omitted += 1;
            continue;
        }
        used_tokens = used_tokens.saturating_add(cost);
        lines.push(bullet);
    }

    if lines.is_empty() {
        return None;
    }

    let mut out = format!("{header}\n{}", lines.join("\n"));
    if omitted > 0 {
        out.push_str(&format!(
            "\n(... {omitted} recuerdos adicionales omitidos por presupuesto)"
        ));
    }
    Some(out)
}

/// Formatea especificaciones compactas y protocolo `<tool_call>` para modelos sin tool-calling nativo.
pub(crate) fn format_compact_tools_instructions(tools: &[ToolDefinition]) -> String {
    let mut out = String::from(
        "## Herramientas disponibles\n\
Para invocar una herramienta, emite uno o más bloques con el formato EXACTO:\n\
<tool_call>{\"name\": \"nombre_herramienta\", \"arguments\": {...}}</tool_call>\n\n\
Cuando hayas terminado o puedas responder directamente al usuario, responde en texto plano SIN usar <tool_call>.\n\n\
Especificaciones:\n",
    );

    for tool in tools {
        let signature = format_compact_tool_signature(tool);
        let desc = tool
            .description
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        out.push_str(&format!("- {signature}: {desc}\n"));
    }

    out.trim_end().to_string()
}

fn format_compact_tool_signature(tool: &ToolDefinition) -> String {
    let required: Vec<&str> = tool
        .parameters_schema
        .get("required")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();

    let Some(props) = tool
        .parameters_schema
        .get("properties")
        .and_then(Value::as_object)
    else {
        return format!("{}()", tool.name);
    };

    let mut params = Vec::with_capacity(props.len());
    for (param_name, schema) in props {
        let ty = schema.get("type").and_then(Value::as_str).unwrap_or("any");
        let type_str = if ty == "array" {
            let item_ty = schema
                .get("items")
                .and_then(|it| it.get("type"))
                .and_then(Value::as_str)
                .unwrap_or("any");
            format!("array<{item_ty}>")
        } else {
            ty.to_string()
        };

        let opt = if required.contains(&param_name.as_str()) {
            ""
        } else {
            "?"
        };
        params.push(format!("{param_name}{opt}: {type_str}"));
    }

    format!("{}({})", tool.name, params.join(", "))
}

fn estimate_message_tokens(msg: &ChatMessage) -> usize {
    let tool_meta = msg.tool_name.as_deref().map_or(0, estimate_tokens);
    estimate_tokens(&msg.content)
        .saturating_add(tool_meta)
        .saturating_add(PER_MESSAGE_TOKEN_OVERHEAD)
}

fn compact_history_into(
    conversation: &[&ChatMessage],
    history_budget: usize,
    out: &mut Vec<ChatMessage>,
) {
    if conversation.is_empty() {
        return;
    }

    let first_user_idx = conversation.iter().position(|m| m.role == ChatRole::User);

    match first_user_idx {
        Some(u0) => {
            let first_user = conversation[u0];
            let first_user_tokens = estimate_message_tokens(first_user);
            out.push((*first_user).clone());

            let tail = &conversation[u0 + 1..];
            if tail.is_empty() {
                if u0 > 0 {
                    // Se omitieron mensajes previos al primer mensaje de usuario.
                    out.insert(1, build_omission_note(&conversation[..u0]));
                }
                return;
            }

            let available_for_tail = history_budget.saturating_sub(first_user_tokens);
            let total_tail_tokens: usize = tail.iter().map(|m| estimate_message_tokens(m)).sum();

            if u0 == 0 && total_tail_tokens <= available_for_tail {
                for msg in tail {
                    out.push((*msg).clone());
                }
                return;
            }

            // Reservar margen para la nota de compactación si se omitirán mensajes.
            let note_reserve = 56usize;
            let tail_budget = available_for_tail.saturating_sub(note_reserve);
            let tail_start = select_tail_start_grouped(tail, tail_budget);

            if tail_start == tail.len() && tail_budget >= 64 {
                // Incluso el último grupo supera el presupuesto: conservarlo truncado para no perder el turno actual.
                let last_group_start = last_turn_group_start(tail);
                let mut omitted: Vec<&ChatMessage> = Vec::new();
                omitted.extend_from_slice(&conversation[..u0]);
                omitted.extend_from_slice(&tail[..last_group_start]);
                if !omitted.is_empty() {
                    out.push(build_omission_note(&omitted));
                }
                push_truncated_group(&tail[last_group_start..], tail_budget, out);
                return;
            }

            let mut omitted: Vec<&ChatMessage> = Vec::new();
            omitted.extend_from_slice(&conversation[..u0]);
            omitted.extend_from_slice(&tail[..tail_start]);

            if !omitted.is_empty() {
                out.push(build_omission_note(&omitted));
            }

            for msg in &tail[tail_start..] {
                out.push((*msg).clone());
            }
        }
        None => {
            // Caso atípico sin mensajes `User`: conservar la cola más reciente posible.
            let total_tokens: usize = conversation
                .iter()
                .map(|m| estimate_message_tokens(m))
                .sum();
            if total_tokens <= history_budget {
                for msg in conversation {
                    out.push((*msg).clone());
                }
                return;
            }

            let tail_budget = history_budget.saturating_sub(56);
            let tail_start = select_tail_start_grouped(conversation, tail_budget);
            if tail_start == conversation.len() && tail_budget >= 64 {
                let last_group_start = last_turn_group_start(conversation);
                if last_group_start > 0 {
                    out.push(build_omission_note(&conversation[..last_group_start]));
                }
                push_truncated_group(&conversation[last_group_start..], tail_budget, out);
                return;
            }
            if tail_start > 0 {
                out.push(build_omission_note(&conversation[..tail_start]));
            }
            for msg in &conversation[tail_start..] {
                out.push((*msg).clone());
            }
        }
    }
}

fn last_turn_group_start(slice: &[&ChatMessage]) -> usize {
    if slice.is_empty() {
        return 0;
    }
    let mut idx = slice.len() - 1;
    while idx > 0 && slice[idx].role == ChatRole::Tool {
        idx -= 1;
    }
    idx
}

fn push_truncated_group(group: &[&ChatMessage], budget: usize, out: &mut Vec<ChatMessage>) {
    if group.is_empty() {
        return;
    }
    let per_msg_tokens = (budget / group.len()).max(16);
    // ~3.5 caracteres por token tras descontar sobrecarga de cabecera.
    let max_chars = per_msg_tokens
        .saturating_sub(PER_MESSAGE_TOKEN_OVERHEAD)
        .max(16)
        * 3;
    for msg in group {
        let mut cloned = (*msg).clone();
        if estimate_message_tokens(&cloned) > per_msg_tokens {
            let mut truncated = truncate_chars(&cloned.content, max_chars);
            truncated.push_str("\n... [mensaje truncado por límite de contexto]");
            cloned.content = truncated;
        }
        out.push(cloned);
    }
}

/// Selecciona el índice inicial en `slice` desde el final agrupando cada turno
/// `Assistant` con sus respuestas `Tool` posteriores para evitar mensajes `Tool` huérfanos.
fn select_tail_start_grouped(slice: &[&ChatMessage], budget: usize) -> usize {
    if slice.is_empty() {
        return 0;
    }

    // Construir rangos atómicos [start..end) de turnos.
    let mut groups: Vec<(usize, usize, usize)> = Vec::new();
    let mut i = 0usize;
    while i < slice.len() {
        let start = i;
        let mut tokens = estimate_message_tokens(slice[i]);
        i += 1;
        if slice[start].role == ChatRole::Assistant {
            while i < slice.len() && slice[i].role == ChatRole::Tool {
                tokens = tokens.saturating_add(estimate_message_tokens(slice[i]));
                i += 1;
            }
        }
        groups.push((start, i, tokens));
    }

    let mut used = 0usize;
    let mut chosen_start = slice.len();

    for &(start, _end, group_tokens) in groups.iter().rev() {
        if used.saturating_add(group_tokens) > budget {
            break;
        }
        used = used.saturating_add(group_tokens);
        chosen_start = start;
    }

    chosen_start
}

fn build_omission_note(omitted: &[&ChatMessage]) -> ChatMessage {
    let mut user_cnt = 0usize;
    let mut asst_cnt = 0usize;
    let mut tool_cnt = 0usize;
    let mut tool_names: Vec<&str> = Vec::new();

    for msg in omitted {
        match msg.role {
            ChatRole::User => user_cnt += 1,
            ChatRole::Assistant => asst_cnt += 1,
            ChatRole::Tool => {
                tool_cnt += 1;
                if let Some(name) = msg.tool_name.as_deref()
                    && !tool_names.contains(&name)
                    && tool_names.len() < 5
                {
                    tool_names.push(name);
                }
            }
            ChatRole::System => {}
        }
    }

    let tools_info = if tool_names.is_empty() {
        String::new()
    } else {
        format!("; herramientas ejecutadas: {}", tool_names.join(", "))
    };

    let content = format!(
        "[Contexto compactado: se omitieron {} mensajes intermedios ({user_cnt} usuario, {asst_cnt} asistente, {tool_cnt} herramienta{tools_info}).]",
        omitted.len()
    );

    ChatMessage {
        role: ChatRole::System,
        content,
        images: Vec::new(),
        tool_call_id: None,
        tool_name: None,
    }
}
