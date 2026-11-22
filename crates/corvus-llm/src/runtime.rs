//! Motor nativo de ejecución iterativa (`NativeAgentLoop`) con auto-reparación y `CircuitBreaker`.

use std::sync::Arc;

use corvus_core::{
    AgentEvent, AgentRunRequest, AgentRunResult, ChatMessage, ChatRole, CorvusError, LlmProvider,
    Result, ToolCallRequest, ToolDefinition,
};
use tokio::sync::mpsc;
use tracing::{debug, warn};

use crate::breaker::CircuitBreaker;
use crate::compiler::ContextCompiler;
use crate::tools::{ToolExecutor, parse_tool_calls_from_text, truncate_chars};

/// Longitud máxima de vista previa para argumentos y salidas de herramientas en eventos.
const EVENT_PREVIEW_CHARS: usize = 240;

/// Bucle de ejecución agéntica nativo en Rust independiente del proveedor LLM.
pub struct NativeAgentLoop {
    provider: Arc<dyn LlmProvider>,
    executor: Arc<dyn ToolExecutor>,
}

impl NativeAgentLoop {
    /// Construye un nuevo `NativeAgentLoop` combinando un [`LlmProvider`] y un [`ToolExecutor`].
    #[must_use]
    pub fn new(provider: Arc<dyn LlmProvider>, executor: Arc<dyn ToolExecutor>) -> Self {
        Self { provider, executor }
    }

    /// Devuelve una referencia al proveedor LLM subyacente.
    #[must_use]
    pub fn provider(&self) -> &Arc<dyn LlmProvider> {
        &self.provider
    }

    /// Devuelve una referencia al ejecutor de herramientas subyacente.
    #[must_use]
    pub fn executor(&self) -> &Arc<dyn ToolExecutor> {
        &self.executor
    }

    /// Ejecuta el ciclo compilación -> LLM -> herramientas hasta obtener respuesta final
    /// o dispararse el [`CircuitBreaker`].
    pub async fn run(
        &self,
        req: &AgentRunRequest,
        system_rules: &str,
        memory_snippets: &[String],
        initial_history: &[ChatMessage],
        available_tools: &[ToolDefinition],
        events: Option<&mpsc::Sender<AgentEvent>>,
    ) -> Result<AgentRunResult> {
        self.run_with_images(
            req,
            system_rules,
            memory_snippets,
            initial_history,
            available_tools,
            &[],
            events,
        )
        .await
    }

    /// Ejecuta el ciclo agéntico adjuntando imágenes base64 opcionales en el mensaje de usuario inicial.
    #[allow(clippy::too_many_arguments)]
    pub async fn run_with_images(
        &self,
        req: &AgentRunRequest,
        system_rules: &str,
        memory_snippets: &[String],
        initial_history: &[ChatMessage],
        available_tools: &[ToolDefinition],
        images: &[String],
        events: Option<&mpsc::Sender<AgentEvent>>,
    ) -> Result<AgentRunResult> {
        emit_event(
            events,
            AgentEvent::PromptSubmitted {
                prompt: req.prompt.clone(),
            },
        )
        .await;

        let mut history = initial_history.to_vec();
        if !req.prompt.trim().is_empty() || !images.is_empty() || history.is_empty() {
            history.push(ChatMessage {
                role: ChatRole::User,
                content: req.prompt.clone(),
                images: images.to_vec(),
                tool_call_id: None,
                tool_name: None,
            });
        }

        let mut breaker = CircuitBreaker::new(req.circuit_breaker);

        loop {
            if let Err(CorvusError::CircuitBreakerTripped(reason)) = breaker.check_before_turn() {
                return Ok(trip_result(events, &breaker, reason).await);
            }

            let compiled = ContextCompiler::compile(
                &req.model,
                req.profile,
                system_rules,
                memory_snippets,
                &history,
                available_tools,
            );
            let estimated_tokens: usize = compiled
                .messages
                .iter()
                .map(|m| ContextCompiler::estimate_tokens(&m.content))
                .sum();
            let (iteration, _) = breaker.stats();

            emit_event(
                events,
                AgentEvent::LlmTurnStarted {
                    iteration,
                    model: req.model.clone(),
                    estimated_tokens,
                },
            )
            .await;

            let response = match self.provider.chat(compiled).await {
                Ok(resp) => resp,
                Err(err) => {
                    emit_event(
                        events,
                        AgentEvent::ErrorOccurred {
                            message: err.to_string(),
                        },
                    )
                    .await;
                    return Err(err);
                }
            };

            let turn_tokens = if response.usage.total_tokens > 0 {
                response.usage.total_tokens
            } else {
                response
                    .usage
                    .prompt_tokens
                    .saturating_add(response.usage.completion_tokens)
            };

            if let Err(CorvusError::CircuitBreakerTripped(reason)) =
                breaker.record_tokens(turn_tokens)
            {
                return Ok(trip_result(events, &breaker, reason).await);
            }

            if let Some(thought) = response.thinking.as_deref() {
                let trimmed = thought.trim();
                if !trimmed.is_empty() {
                    emit_event(
                        events,
                        AgentEvent::AgentThinking {
                            iteration,
                            content: truncate_chars(trimmed, 2_000),
                        },
                    )
                    .await;
                }
            }

            let tool_calls = if !response.tool_calls.is_empty() {
                response.tool_calls
            } else {
                match parse_tool_calls_from_text(&response.content) {
                    Ok(calls) => calls,
                    Err(repair_msg) => {
                        warn!(iteration, "Bloque <tool_call> malformado: {repair_msg}");
                        if !response.content.trim().is_empty() {
                            history.push(ChatMessage {
                                role: ChatRole::Assistant,
                                content: response.content.clone(),
                                images: Vec::new(),
                                tool_call_id: None,
                                tool_name: None,
                            });
                        }
                        history.push(ChatMessage {
                            role: ChatRole::User,
                            content: format!(
                                "Error de formato en <tool_call>: {repair_msg} Corrige el JSON de la llamada a herramienta o responde en texto plano si ya terminaste."
                            ),
                            images: Vec::new(),
                            tool_call_id: None,
                            tool_name: None,
                        });

                        if let Err(CorvusError::CircuitBreakerTripped(reason)) =
                            breaker.record_tool_outcome("malformed_tool_call", false)
                        {
                            return Ok(trip_result(events, &breaker, reason).await);
                        }
                        continue;
                    }
                }
            };

            if tool_calls.is_empty() {
                emit_event(
                    events,
                    AgentEvent::AssistantMessage {
                        content: response.content.clone(),
                        tokens_used: turn_tokens,
                    },
                )
                .await;

                let (iterations, total_tokens) = breaker.stats();
                return Ok(AgentRunResult {
                    final_response: response.content,
                    iterations,
                    total_tokens,
                    tripped_breaker: None,
                });
            }

            let assistant_record = if response.content.trim().is_empty() {
                format_tool_calls_summary(&tool_calls)
            } else {
                response.content.clone()
            };
            history.push(ChatMessage {
                role: ChatRole::Assistant,
                content: assistant_record,
                images: Vec::new(),
                tool_call_id: None,
                tool_name: None,
            });

            for call in &tool_calls {
                let args_json =
                    serde_json::to_string(&call.arguments).unwrap_or_else(|_| "{}".to_string());
                emit_event(
                    events,
                    AgentEvent::ToolCallRequested {
                        tool_name: call.name.clone(),
                        arguments_preview: truncate_chars(&args_json, EVENT_PREVIEW_CHARS),
                    },
                )
                .await;

                debug!(tool = %call.name, id = %call.id, "Ejecutando herramienta");

                match self.executor.execute_tool(call).await {
                    Ok(output) => {
                        emit_event(
                            events,
                            AgentEvent::ToolCallCompleted {
                                tool_name: call.name.clone(),
                                success: true,
                                output_preview: truncate_chars(&output, EVENT_PREVIEW_CHARS),
                            },
                        )
                        .await;

                        history.push(ChatMessage {
                            role: ChatRole::Tool,
                            content: output,
                            images: Vec::new(),
                            tool_call_id: Some(call.id.clone()),
                            tool_name: Some(call.name.clone()),
                        });

                        let sig = format!("ok:{}", call.name);
                        if let Err(CorvusError::CircuitBreakerTripped(reason)) =
                            breaker.record_tool_outcome(&sig, true)
                        {
                            return Ok(trip_result(events, &breaker, reason).await);
                        }
                    }
                    Err(CorvusError::PolicyDenied(reason)) => {
                        emit_event(
                            events,
                            AgentEvent::ToolCallBlocked {
                                tool_name: call.name.clone(),
                                reason: reason.clone(),
                            },
                        )
                        .await;

                        history.push(ChatMessage {
                            role: ChatRole::Tool,
                            content: format!(
                                "ERROR CRÍTICO — ACCIÓN NO EJECUTADA (política denegada en '{}'): {reason}. La operación NO se realizó y NO se creó ni modificó ningún archivo. Informa honestamente al usuario que esta herramienta está bloqueada/desactivada y NO afirmes que el cambio fue aplicado.",
                                call.name
                            ),
                            images: Vec::new(),
                            tool_call_id: Some(call.id.clone()),
                            tool_name: Some(call.name.clone()),
                        });

                        let sig = format!("policy:{}:{reason}", call.name);
                        if let Err(CorvusError::CircuitBreakerTripped(breaker_reason)) =
                            breaker.record_tool_outcome(&sig, false)
                        {
                            return Ok(trip_result(events, &breaker, breaker_reason).await);
                        }
                    }
                    Err(err) => {
                        let err_msg = err.to_string();
                        emit_event(
                            events,
                            AgentEvent::ToolCallCompleted {
                                tool_name: call.name.clone(),
                                success: false,
                                output_preview: truncate_chars(&err_msg, EVENT_PREVIEW_CHARS),
                            },
                        )
                        .await;

                        history.push(ChatMessage {
                            role: ChatRole::Tool,
                            content: format!(
                                "ERROR ejecutando herramienta '{}': {err_msg}",
                                call.name
                            ),
                            images: Vec::new(),
                            tool_call_id: Some(call.id.clone()),
                            tool_name: Some(call.name.clone()),
                        });

                        let sig = format!("err:{}:{err_msg}", call.name);
                        if let Err(CorvusError::CircuitBreakerTripped(breaker_reason)) =
                            breaker.record_tool_outcome(&sig, false)
                        {
                            return Ok(trip_result(events, &breaker, breaker_reason).await);
                        }
                    }
                }
            }
        }
    }
}

async fn emit_event(events: Option<&mpsc::Sender<AgentEvent>>, event: AgentEvent) {
    if let Some(tx) = events {
        let _ = tx.send(event).await;
    }
}

async fn trip_result(
    events: Option<&mpsc::Sender<AgentEvent>>,
    breaker: &CircuitBreaker,
    reason: String,
) -> AgentRunResult {
    emit_event(
        events,
        AgentEvent::CircuitBreakerTriggered {
            reason: reason.clone(),
        },
    )
    .await;
    let (iterations, total_tokens) = breaker.stats();
    AgentRunResult {
        final_response: format!("Ejecución detenida por circuit breaker: {reason}"),
        iterations,
        total_tokens,
        tripped_breaker: Some(reason),
    }
}

fn format_tool_calls_summary(calls: &[ToolCallRequest]) -> String {
    calls
        .iter()
        .map(|call| {
            let payload = serde_json::json!({
                "name": call.name,
                "arguments": call.arguments,
            });
            format!("<tool_call>{payload}</tool_call>")
        })
        .collect::<Vec<_>>()
        .join("\n")
}
