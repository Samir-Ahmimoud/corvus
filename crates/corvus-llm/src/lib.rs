//! Compilador de contexto, proveedores LLM (Ollama) y Runtime de agente nativo para `corvus`.

pub mod breaker;
pub mod compiler;
pub mod ollama;
pub mod providers;
pub mod runtime;
pub mod tools;

pub use breaker::CircuitBreaker;
pub use compiler::{ContextCompiler, estimate_tokens};
pub use ollama::{DEFAULT_OLLAMA_URL, OllamaProvider, suggest_profile};
pub use providers::{AnthropicProvider, GeminiProvider, OpenAiCompatProvider};
pub use runtime::NativeAgentLoop;
pub use tools::{
    ToolExecutor, WorktreeToolExecutor, default_tools, execute_filesystem_tool,
    parse_tool_calls_from_text, safe_resolve_path,
};

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::os::unix::fs::symlink;
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex};

    use async_trait::async_trait;
    use corvus_core::{
        AgentEvent, AgentRunRequest, CapabilityProfile, ChatMessage, ChatRole,
        CircuitBreakerConfig, CompiledLlmRequest, CorvusError, LlmProvider, LlmResponse, LlmUsage,
        ModelInfo, NetworkPolicy, ResourceLimits, Result, SandboxExecOutput, SandboxExecRequest,
        SandboxProvider, SessionId, ToolCallRequest, ToolDefinition,
    };
    use serde_json::json;
    use tempfile::TempDir;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio::sync::mpsc;

    struct MockLlmProvider {
        responses: Mutex<VecDeque<Result<LlmResponse>>>,
        recorded_requests: Mutex<Vec<CompiledLlmRequest>>,
    }

    impl MockLlmProvider {
        fn new(responses: Vec<Result<LlmResponse>>) -> Self {
            Self {
                responses: Mutex::new(VecDeque::from(responses)),
                recorded_requests: Mutex::new(Vec::new()),
            }
        }

        fn take_requests(&self) -> Vec<CompiledLlmRequest> {
            self.recorded_requests.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl LlmProvider for MockLlmProvider {
        async fn chat(&self, req: CompiledLlmRequest) -> Result<LlmResponse> {
            self.recorded_requests.lock().unwrap().push(req);
            self.responses
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| {
                    Err(CorvusError::Llm(
                        "MockLlmProvider sin más respuestas en cola".to_string(),
                    ))
                })
        }

        async fn list_models(&self) -> Result<Vec<ModelInfo>> {
            Ok(vec![ModelInfo {
                name: "mock-model".to_string(),
                size_bytes: Some(4_000_000_000),
                parameter_size: Some("7B".to_string()),
                context_length: Some(8192),
                suggested_profile: CapabilityProfile::LocalCompact,
            }])
        }

        fn provider_name(&self) -> &'static str {
            "mock"
        }
    }

    struct MockSandboxProvider {
        calls: Mutex<Vec<SandboxExecRequest>>,
        output: SandboxExecOutput,
    }

    impl MockSandboxProvider {
        fn new(output: SandboxExecOutput) -> Self {
            Self {
                calls: Mutex::new(Vec::new()),
                output,
            }
        }

        fn recorded_calls(&self) -> Vec<SandboxExecRequest> {
            self.calls.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl SandboxProvider for MockSandboxProvider {
        async fn execute(&self, req: SandboxExecRequest) -> Result<SandboxExecOutput> {
            self.calls.lock().unwrap().push(req);
            Ok(self.output.clone())
        }

        fn name(&self) -> &'static str {
            "mock-sandbox"
        }

        fn is_available(&self) -> bool {
            true
        }
    }

    fn make_extra_tool(name: &str, essential: bool) -> ToolDefinition {
        ToolDefinition {
            name: name.to_string(),
            description: format!("Herramienta auxiliar {name}"),
            parameters_schema: json!({
                "type": "object",
                "properties": {
                    "input": { "type": "string" }
                },
                "required": ["input"]
            }),
            essential,
        }
    }

    #[test]
    fn context_compiler_local_compact_vs_frontier() {
        let mut tools = vec![make_extra_tool("extra_non_essential_1", false)];
        tools.extend(default_tools());
        tools.push(make_extra_tool("extra_non_essential_2", false));

        let long_memory = vec![
            "Recuerdo 1: ".to_string() + &"detalle técnico muy extenso ".repeat(40),
            "Recuerdo 2: convención de arquitectura".to_string(),
        ];

        // Generar historial que exceda el presupuesto de LocalCompact (~6144 tokens) pero quepa en Frontier.
        let mut history = vec![ChatMessage {
            role: ChatRole::User,
            content: "Objetivo inicial: corregir el parser".to_string(),
            images: Vec::new(),
            tool_call_id: None,
            tool_name: None,
        }];
        for idx in 0..16 {
            history.push(ChatMessage {
                role: ChatRole::Assistant,
                content: format!("Turno intermedio {idx}: {}", "análisis ".repeat(180)),
                images: Vec::new(),
                tool_call_id: None,
                tool_name: None,
            });
            history.push(ChatMessage {
                role: ChatRole::Tool,
                content: format!("Resultado {idx}: {}", "línea ".repeat(180)),
                images: Vec::new(),
                tool_call_id: Some(format!("c_{idx}")),
                tool_name: Some("read_file".to_string()),
            });
        }
        history.push(ChatMessage {
            role: ChatRole::User,
            content: "Última instrucción: aplica el cambio".to_string(),
            images: Vec::new(),
            tool_call_id: None,
            tool_name: None,
        });

        let compact = ContextCompiler::compile(
            "gemma4:e4b-it-qat",
            CapabilityProfile::LocalCompact,
            "Sigue las reglas estrictas del repositorio.",
            &long_memory,
            &history,
            &tools,
        );

        assert_eq!(compact.tools.len(), 5);
        assert!(compact.tools.iter().all(|t| t.essential));
        assert!(!compact.use_native_tools);
        assert_eq!(compact.max_context_tokens, 8192);

        let sys_msg = &compact.messages[0];
        assert_eq!(sys_msg.role, ChatRole::System);
        assert!(sys_msg.content.contains("<tool_call>"));
        assert!(sys_msg.content.contains("SIN usar <tool_call>"));
        assert!(sys_msg.content.contains("resumen compacto"));

        // Debe preservar el primer mensaje de usuario y resumir los mensajes omitidos.
        assert_eq!(compact.messages[1].role, ChatRole::User);
        assert!(compact.messages[1].content.contains("Objetivo inicial"));
        assert!(compact.messages.iter().any(|m| {
            m.role == ChatRole::System && m.content.contains("Contexto compactado: se omitieron")
        }));
        assert_eq!(
            compact.messages.last().unwrap().content,
            "Última instrucción: aplica el cambio"
        );
        // No deben quedar mensajes Tool huérfanos justo después de la nota de compactación.
        let note_pos = compact
            .messages
            .iter()
            .position(|m| m.content.contains("Contexto compactado"))
            .unwrap();
        assert_ne!(compact.messages[note_pos + 1].role, ChatRole::Tool);

        let frontier = ContextCompiler::compile(
            "frontier-model",
            CapabilityProfile::Frontier,
            "Sigue las reglas estrictas del repositorio.",
            &long_memory,
            &history,
            &tools,
        );

        assert_eq!(frontier.tools.len(), 7);
        assert!(frontier.use_native_tools);
        assert_eq!(frontier.max_context_tokens, 65_536);
        assert!(!frontier.messages[0].content.contains("<tool_call>"));
        // En Frontier todo el historial cabe sin compactación.
        assert_eq!(frontier.messages.len(), 1 + history.len());
    }

    #[test]
    fn parse_tool_calls_handles_multiple_formats_and_errors() {
        // 1. Llamada única válida.
        let single = r#"Voy a leer el archivo.
<tool_call>{"name": "read_file", "arguments": {"path": "src/lib.rs", "start_line": 1}}</tool_call>"#;
        let parsed = parse_tool_calls_from_text(single).unwrap();
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].name, "read_file");
        assert_eq!(parsed[0].arguments["path"], "src/lib.rs");

        // 2. Múltiples llamadas.
        let multi = r#"<tool_call>{"name": "list_files", "arguments": {}}</tool_call>
Texto intermedio
<tool_call>{"name": "git_diff"}</tool_call>"#;
        let parsed_multi = parse_tool_calls_from_text(multi).unwrap();
        assert_eq!(parsed_multi.len(), 2);
        assert_eq!(parsed_multi[0].name, "list_files");
        assert_eq!(parsed_multi[1].name, "git_diff");
        assert_eq!(parsed_multi[1].arguments, json!({}));

        // 3. Bloque cercado ```json ... ```.
        let fenced = "Aquí está la acción:\n```json\n{\"name\": \"write_file\", \"arguments\": {\"path\": \"a.txt\", \"content\": \"hola\"}}\n```";
        let parsed_fenced = parse_tool_calls_from_text(fenced).unwrap();
        assert_eq!(parsed_fenced.len(), 1);
        assert_eq!(parsed_fenced[0].name, "write_file");

        // 4. Objeto JSON raíz con "name" y "arguments".
        let root_json =
            r#"{"name": "run_in_sandbox", "arguments": {"command": "cargo", "args": ["test"]}}"#;
        let parsed_root = parse_tool_calls_from_text(root_json).unwrap();
        assert_eq!(parsed_root.len(), 1);
        assert_eq!(parsed_root[0].name, "run_in_sandbox");

        // 5. Bloque cercado normal (sin "arguments") no es falso positivo.
        let doc_json =
            "Ejemplo de config:\n```json\n{\"name\": \"corvus\", \"version\": \"0.1.0\"}\n```";
        assert!(parse_tool_calls_from_text(doc_json).unwrap().is_empty());

        // 6. Malformados en <tool_call> devuelven Err para auto-reparación.
        assert!(parse_tool_calls_from_text("<tool_call>{json_roto}</tool_call>").is_err());
        assert!(parse_tool_calls_from_text("<tool_call>{\"arguments\": {}}</tool_call>").is_err());
        assert!(parse_tool_calls_from_text("<tool_call>{\"name\": \"read_file\"}").is_err());

        // 6b. Llamadas en <tool_call> con claves aplanadas (emitidas por Gemma 4) o alias parameters/args.
        let flat_read = parse_tool_calls_from_text(
            r#"<tool_call>{"name": "read_file", "path": "src/calc.py"}</tool_call>"#,
        )
        .unwrap();
        assert_eq!(flat_read[0].name, "read_file");
        assert_eq!(flat_read[0].arguments["path"], "src/calc.py");

        let flat_sbx = parse_tool_calls_from_text(
            r#"<tool_call>{"name": "run_in_sandbox", "command": "python3", "args": ["test_calc.py"]}</tool_call>"#,
        )
        .unwrap();
        assert_eq!(flat_sbx[0].name, "run_in_sandbox");
        assert_eq!(flat_sbx[0].arguments["command"], "python3");
        assert_eq!(flat_sbx[0].arguments["args"], json!(["test_calc.py"]));

        // 7. Texto conversacional libre devuelve vector vacío.
        let free = "Todo compiló correctamente y los tests pasaron.";
        assert!(parse_tool_calls_from_text(free).unwrap().is_empty());
    }

    #[test]
    fn safe_resolve_path_blocks_escapes_git_and_symlinks() {
        let dir = TempDir::new().unwrap();
        let outside = TempDir::new().unwrap();
        let root = dir.path();

        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::write(root.join(".git/config"), "[core]\n").unwrap();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/main.rs"), "fn main() {}\n").unwrap();
        std::fs::write(outside.path().join("secret.txt"), "top-secret").unwrap();

        // Rutas inválidas / escapes.
        assert!(matches!(
            safe_resolve_path(root, ""),
            Err(CorvusError::PolicyDenied(_))
        ));
        assert!(matches!(
            safe_resolve_path(root, "../../etc/passwd"),
            Err(CorvusError::PolicyDenied(_))
        ));
        assert!(matches!(
            safe_resolve_path(root, "src/../../etc/passwd"),
            Err(CorvusError::PolicyDenied(_))
        ));
        assert!(matches!(
            safe_resolve_path(root, "/etc/shadow"),
            Err(CorvusError::PolicyDenied(_))
        ));
        assert!(matches!(
            safe_resolve_path(root, ".git"),
            Err(CorvusError::PolicyDenied(_))
        ));
        assert!(matches!(
            safe_resolve_path(root, ".git/config"),
            Err(CorvusError::PolicyDenied(_))
        ));

        // Symlink apuntando fuera del worktree.
        symlink(outside.path().join("secret.txt"), root.join("leak.txt")).unwrap();
        assert!(matches!(
            safe_resolve_path(root, "leak.txt"),
            Err(CorvusError::PolicyDenied(_))
        ));

        // Symlink de directorio hacia fuera + archivo nuevo aún inexistente.
        symlink(outside.path(), root.join("escape_dir")).unwrap();
        assert!(matches!(
            safe_resolve_path(root, "escape_dir/new_dir/pwn.txt"),
            Err(CorvusError::PolicyDenied(_))
        ));

        // Symlink roto.
        symlink(outside.path().join("nonexistent"), root.join("dangling")).unwrap();
        assert!(matches!(
            safe_resolve_path(root, "dangling"),
            Err(CorvusError::PolicyDenied(_))
        ));

        // Symlink indirecto hacia .git/config.
        symlink(root.join(".git/config"), root.join("git_alias")).unwrap();
        assert!(matches!(
            safe_resolve_path(root, "git_alias"),
            Err(CorvusError::PolicyDenied(_))
        ));

        // Rutas legítimas: existente, `.gitignore` y nuevo archivo en subdirectorio inexistente.
        let canon_root = std::fs::canonicalize(root).unwrap();
        assert_eq!(
            safe_resolve_path(root, "src/main.rs").unwrap(),
            canon_root.join("src/main.rs")
        );
        assert_eq!(
            safe_resolve_path(root, ".gitignore").unwrap(),
            canon_root.join(".gitignore")
        );
        assert_eq!(
            safe_resolve_path(root, "new_mod/sub/mod.rs").unwrap(),
            canon_root.join("new_mod/sub/mod.rs")
        );
    }

    #[tokio::test]
    async fn filesystem_tools_read_write_and_list_exclude_git() {
        let dir = TempDir::new().unwrap();
        std::fs::create_dir_all(dir.path().join(".git")).unwrap();
        std::fs::write(dir.path().join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();

        let write_call = ToolCallRequest {
            id: "w1".to_string(),
            name: "write_file".to_string(),
            arguments: json!({
                "path": "src/lib.rs",
                "content": "line1\nline2\nline3\n"
            }),
        };
        let write_out = execute_filesystem_tool(dir.path(), &write_call)
            .await
            .unwrap();
        assert!(write_out.contains("src/lib.rs"));

        let read_call = ToolCallRequest {
            id: "r1".to_string(),
            name: "read_file".to_string(),
            arguments: json!({
                "path": "src/lib.rs",
                "start_line": 2,
                "end_line": 3
            }),
        };
        let read_out = execute_filesystem_tool(dir.path(), &read_call)
            .await
            .unwrap();
        assert!(!read_out.contains("line1"));
        assert!(read_out.contains("2: line2"));
        assert!(read_out.contains("3: line3"));

        let list_call = ToolCallRequest {
            id: "l1".to_string(),
            name: "list_files".to_string(),
            arguments: json!({}),
        };
        let list_out = execute_filesystem_tool(dir.path(), &list_call)
            .await
            .unwrap();
        assert!(list_out.contains("src/lib.rs"));
        assert!(!list_out.contains(".git"));
    }

    #[tokio::test]
    async fn native_agent_loop_full_cycle_write_sandbox_and_final_response() {
        let worktree = TempDir::new().unwrap();

        let provider = Arc::new(MockLlmProvider::new(vec![
            Ok(LlmResponse {
                content: r#"<tool_call>{"name": "write_file", "arguments": {"path": "hello.txt", "content": "hola corvus"}}</tool_call>"#.to_string(),
                thinking: None,
                tool_calls: vec![],
                usage: LlmUsage {
                    prompt_tokens: 100,
                    completion_tokens: 25,
                    total_tokens: 125,
                },
                raw_finish_reason: Some("stop".to_string()),
            }),
            Ok(LlmResponse {
                content: String::new(),
                thinking: None,
                tool_calls: vec![ToolCallRequest {
                    id: "call_sbx".to_string(),
                    name: "run_in_sandbox".to_string(),
                    arguments: json!({ "command": "cat", "args": ["hello.txt"] }),
                }],
                usage: LlmUsage {
                    prompt_tokens: 140,
                    completion_tokens: 20,
                    total_tokens: 160,
                },
                raw_finish_reason: Some("tool_calls".to_string()),
            }),
            Ok(LlmResponse {
                content: "Archivo creado y verificado en sandbox.".to_string(),
                thinking: None,
                tool_calls: vec![],
                usage: LlmUsage {
                    prompt_tokens: 180,
                    completion_tokens: 15,
                    total_tokens: 195,
                },
                raw_finish_reason: Some("stop".to_string()),
            }),
        ]));

        let sandbox = Arc::new(MockSandboxProvider::new(SandboxExecOutput {
            exit_code: 0,
            stdout: "hola corvus".to_string(),
            stderr: String::new(),
            timed_out: false,
            truncated: false,
            duration_ms: 12,
        }));

        let executor = Arc::new(WorktreeToolExecutor::new(
            worktree.path(),
            sandbox.clone(),
            NetworkPolicy::DenyAll,
            ResourceLimits::default(),
        ));

        let agent = NativeAgentLoop::new(provider.clone(), executor);
        let req = AgentRunRequest {
            session_id: SessionId::new(),
            worktree_path: PathBuf::from(worktree.path()),
            model: "gemma4:e4b-it-qat".to_string(),
            profile: CapabilityProfile::LocalCompact,
            prompt: "Crea hello.txt y verifícalo".to_string(),
            network: NetworkPolicy::DenyAll,
            circuit_breaker: CircuitBreakerConfig::default(),
        };

        let (tx, mut rx) = mpsc::channel(32);
        let result = agent
            .run(
                &req,
                "Reglas del agente",
                &[],
                &[],
                &default_tools(),
                Some(&tx),
            )
            .await
            .unwrap();
        drop(tx);

        assert_eq!(
            result.final_response,
            "Archivo creado y verificado en sandbox."
        );
        assert_eq!(result.iterations, 3);
        assert_eq!(result.total_tokens, 480);
        assert!(result.tripped_breaker.is_none());

        let written = std::fs::read_to_string(worktree.path().join("hello.txt")).unwrap();
        assert_eq!(written, "hola corvus");

        let sbx_calls = sandbox.recorded_calls();
        assert_eq!(sbx_calls.len(), 1);
        assert_eq!(sbx_calls[0].command, "cat");
        assert_eq!(sbx_calls[0].args, vec!["hello.txt"]);

        let mut events = Vec::new();
        while let Some(ev) = rx.recv().await {
            events.push(ev);
        }
        assert!(matches!(
            events.first(),
            Some(AgentEvent::PromptSubmitted { .. })
        ));
        assert!(events.iter().any(|e| matches!(e, AgentEvent::ToolCallRequested { tool_name, .. } if tool_name == "write_file")));
        assert!(events.iter().any(|e| matches!(e, AgentEvent::ToolCallCompleted { tool_name, success: true, .. } if tool_name == "run_in_sandbox")));
        assert!(matches!(
            events.last(),
            Some(AgentEvent::AssistantMessage {
                tokens_used: 195,
                ..
            })
        ));
        assert_eq!(provider.take_requests().len(), 3);
    }

    #[tokio::test]
    async fn native_agent_loop_auto_repairs_malformed_tool_call() {
        let worktree = TempDir::new().unwrap();
        std::fs::write(worktree.path().join("notes.txt"), "contenido ok").unwrap();

        let provider = Arc::new(MockLlmProvider::new(vec![
            Ok(LlmResponse {
                content: "<tool_call>{malformed json}</tool_call>".to_string(),
                thinking: None,
                tool_calls: vec![],
                usage: LlmUsage {
                    prompt_tokens: 50,
                    completion_tokens: 10,
                    total_tokens: 60,
                },
                raw_finish_reason: None,
            }),
            Ok(LlmResponse {
                content: r#"<tool_call>{"name": "read_file", "arguments": {"path": "notes.txt"}}</tool_call>"#.to_string(),
                thinking: None,
                tool_calls: vec![],
                usage: LlmUsage {
                    prompt_tokens: 80,
                    completion_tokens: 15,
                    total_tokens: 95,
                },
                raw_finish_reason: None,
            }),
            Ok(LlmResponse {
                content: "Leído correctamente tras corregir el formato.".to_string(),
                thinking: None,
                tool_calls: vec![],
                usage: LlmUsage {
                    prompt_tokens: 100,
                    completion_tokens: 12,
                    total_tokens: 112,
                },
                raw_finish_reason: None,
            }),
        ]));

        let executor = Arc::new(WorktreeToolExecutor::filesystem_only(worktree.path()));
        let agent = NativeAgentLoop::new(provider.clone(), executor);
        let req = AgentRunRequest {
            session_id: SessionId::new(),
            worktree_path: PathBuf::from(worktree.path()),
            model: "gemma4:e4b-it-qat".to_string(),
            profile: CapabilityProfile::LocalCompact,
            prompt: "Lee notes.txt".to_string(),
            network: NetworkPolicy::DenyAll,
            circuit_breaker: CircuitBreakerConfig::default(),
        };

        let res = agent
            .run(&req, "rules", &[], &[], &default_tools(), None)
            .await
            .unwrap();
        assert!(res.tripped_breaker.is_none());
        assert_eq!(res.iterations, 3);
        assert_eq!(res.total_tokens, 267);

        let recorded = provider.take_requests();
        assert!(
            recorded[1]
                .messages
                .iter()
                .any(|m| m.content.contains("Error de formato en <tool_call>"))
        );
    }

    #[tokio::test]
    async fn circuit_breaker_trips_on_infinite_tool_loop_and_repeated_errors() {
        let worktree = TempDir::new().unwrap();
        std::fs::write(
            worktree.path().join("Cargo.toml"),
            "[package]\nname = \"x\"\n",
        )
        .unwrap();

        // Caso 1: bucle infinito de llamadas exitosas supera max_iterations.
        let loop_responses = (0..5)
            .map(|_| {
                Ok(LlmResponse {
                    content: r#"<tool_call>{"name": "read_file", "arguments": {"path": "Cargo.toml"}}</tool_call>"#.to_string(),
                    thinking: None,
                    tool_calls: vec![],
                    usage: LlmUsage {
                        prompt_tokens: 10,
                        completion_tokens: 10,
                        total_tokens: 20,
                    },
                    raw_finish_reason: None,
                })
            })
            .collect();
        let provider_loop = Arc::new(MockLlmProvider::new(loop_responses));
        let executor = Arc::new(WorktreeToolExecutor::filesystem_only(worktree.path()));
        let agent_loop = NativeAgentLoop::new(provider_loop, executor.clone());

        let req_loop = AgentRunRequest {
            session_id: SessionId::new(),
            worktree_path: PathBuf::from(worktree.path()),
            model: "qwen2.5:7b".to_string(),
            profile: CapabilityProfile::LocalCompact,
            prompt: "Lee Cargo.toml".to_string(),
            network: NetworkPolicy::DenyAll,
            circuit_breaker: CircuitBreakerConfig {
                max_iterations: 2,
                max_total_tokens: 10_000,
                max_wall_time_secs: 60,
                max_repeated_errors: 3,
            },
        };

        let (tx, mut rx) = mpsc::channel(16);
        let res_loop = agent_loop
            .run(&req_loop, "rules", &[], &[], &default_tools(), Some(&tx))
            .await
            .unwrap();
        drop(tx);
        assert_eq!(res_loop.iterations, 2);
        assert!(res_loop.tripped_breaker.is_some());
        let mut evs = Vec::new();
        while let Some(e) = rx.recv().await {
            evs.push(e);
        }
        assert!(
            evs.iter()
                .any(|e| matches!(e, AgentEvent::CircuitBreakerTriggered { .. }))
        );

        // Caso 2: errores repetidos por política denegada (.git/config).
        let bad_responses = (0..5)
            .map(|_| {
                Ok(LlmResponse {
                    content: r#"<tool_call>{"name": "read_file", "arguments": {"path": ".git/config"}}</tool_call>"#.to_string(),
                    thinking: None,
                    tool_calls: vec![],
                    usage: LlmUsage {
                        prompt_tokens: 10,
                        completion_tokens: 5,
                        total_tokens: 15,
                    },
                    raw_finish_reason: None,
                })
            })
            .collect();
        let provider_err = Arc::new(MockLlmProvider::new(bad_responses));
        let agent_err = NativeAgentLoop::new(provider_err, executor);
        let req_err = AgentRunRequest {
            circuit_breaker: CircuitBreakerConfig {
                max_iterations: 10,
                max_total_tokens: 10_000,
                max_wall_time_secs: 60,
                max_repeated_errors: 2,
            },
            ..req_loop
        };

        let (tx2, mut rx2) = mpsc::channel(16);
        let res_err = agent_err
            .run(&req_err, "rules", &[], &[], &default_tools(), Some(&tx2))
            .await
            .unwrap();
        drop(tx2);
        assert_eq!(res_err.iterations, 2);
        assert!(res_err.tripped_breaker.is_some());
        let mut evs2 = Vec::new();
        while let Some(e) = rx2.recv().await {
            evs2.push(e);
        }
        assert!(evs2.iter().any(|e| matches!(e, AgentEvent::ToolCallBlocked { tool_name, .. } if tool_name == "read_file")));
        assert!(
            evs2.iter()
                .any(|e| matches!(e, AgentEvent::CircuitBreakerTriggered { .. }))
        );
    }

    #[test]
    fn circuit_breaker_unit_limits_tokens_and_wall_time() {
        let mut token_breaker = CircuitBreaker::new(CircuitBreakerConfig {
            max_iterations: 10,
            max_total_tokens: 100,
            max_wall_time_secs: 60,
            max_repeated_errors: 3,
        });
        token_breaker.check_before_turn().unwrap();
        token_breaker.record_tokens(60).unwrap();
        assert!(matches!(
            token_breaker.record_tokens(41),
            Err(CorvusError::CircuitBreakerTripped(_))
        ));
        assert_eq!(token_breaker.stats(), (1, 101));

        let mut time_breaker = CircuitBreaker::new(CircuitBreakerConfig {
            max_iterations: 10,
            max_total_tokens: 1000,
            max_wall_time_secs: 0,
            max_repeated_errors: 3,
        });
        assert!(matches!(
            time_breaker.check_before_turn(),
            Err(CorvusError::CircuitBreakerTripped(_))
        ));
    }

    #[tokio::test]
    async fn ollama_provider_tags_and_chat_fallback_on_400_tools() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server_handle = tokio::spawn(async move {
            let mut chat_attempt = 0usize;
            for _ in 0..3 {
                let (mut stream, _) = listener.accept().await.unwrap();
                let req_raw = read_http_request(&mut stream).await;
                let first_line = req_raw.lines().next().unwrap_or("");

                let (status, body) = if first_line.starts_with("GET /api/tags") {
                    (
                        "200 OK",
                        json!({
                            "models": [
                                {
                                    "name": "gemma4:e4b-it-qat",
                                    "size": 5_000_000_000u64,
                                    "details": { "parameter_size": "4.5B" }
                                },
                                {
                                    "name": "qwen2.5-coder:32b",
                                    "size": 19_000_000_000u64,
                                    "details": { "parameter_size": "32B" }
                                }
                            ]
                        })
                        .to_string(),
                    )
                } else if first_line.starts_with("POST /api/chat") {
                    chat_attempt += 1;
                    if chat_attempt == 1 {
                        assert!(req_raw.contains("\"tools\""));
                        (
                            "400 Bad Request",
                            json!({ "error": "registry.ollama.ai/library/gemma:4b does not support tools" }).to_string(),
                        )
                    } else {
                        assert!(!req_raw.contains("\"tools\":["));
                        assert!(req_raw.contains("<tool_call>"));
                        (
                            "200 OK",
                            json!({
                                "model": "qwen2.5-coder:32b",
                                "message": {
                                    "role": "assistant",
                                    "content": "<tool_call>{\"name\": \"git_diff\", \"arguments\": {}}</tool_call>"
                                },
                                "done": true,
                                "done_reason": "stop",
                                "prompt_eval_count": 42,
                                "eval_count": 18
                            })
                            .to_string(),
                        )
                    }
                } else {
                    ("404 Not Found", "{}".to_string())
                };

                let http_resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(http_resp.as_bytes()).await.unwrap();
            }
        });

        let provider = OllamaProvider::new(format!("http://{addr}"));
        let models = provider.list_models().await.unwrap();
        assert_eq!(models.len(), 2);
        assert_eq!(models[0].suggested_profile, CapabilityProfile::LocalCompact);
        assert_eq!(models[1].suggested_profile, CapabilityProfile::LocalMedium);

        let compiled = ContextCompiler::compile(
            "qwen2.5-coder:32b",
            CapabilityProfile::LocalMedium,
            "Eres un asistente útil.",
            &[],
            &[ChatMessage {
                role: ChatRole::User,
                content: "Revisa el diff".to_string(),
                images: Vec::new(),
                tool_call_id: None,
                tool_name: None,
            }],
            &default_tools(),
        );
        assert!(compiled.use_native_tools);

        let resp = provider.chat(compiled).await.unwrap();
        assert_eq!(resp.tool_calls.len(), 1);
        assert_eq!(resp.tool_calls[0].name, "git_diff");
        assert_eq!(resp.usage.prompt_tokens, 42);
        assert_eq!(resp.usage.completion_tokens, 18);
        assert_eq!(resp.usage.total_tokens, 60);

        server_handle.await.unwrap();
    }

    #[tokio::test]
    async fn ollama_provider_parses_native_tool_calls_and_profile_heuristics() {
        assert_eq!(
            suggest_profile(Some("14B"), None),
            CapabilityProfile::LocalCompact
        );
        assert_eq!(
            suggest_profile(Some("27B"), None),
            CapabilityProfile::LocalMedium
        );
        assert_eq!(
            suggest_profile(None, Some(8_000_000_000)),
            CapabilityProfile::LocalCompact
        );
        assert_eq!(
            suggest_profile(None, Some(15_000_000_000)),
            CapabilityProfile::LocalMedium
        );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let _ = read_http_request(&mut stream).await;
            let body = json!({
                "model": "qwen2.5-coder:32b",
                "message": {
                    "role": "assistant",
                    "content": "",
                    "tool_calls": [
                        {
                            "function": {
                                "name": "read_file",
                                "arguments": { "path": "Cargo.toml" }
                            }
                        }
                    ]
                },
                "done": true,
                "done_reason": "stop",
                "prompt_eval_count": 20,
                "eval_count": 10
            })
            .to_string();
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(resp.as_bytes()).await.unwrap();
        });

        let provider = OllamaProvider::new(format!("http://{addr}"));
        let compiled = ContextCompiler::compile(
            "qwen2.5-coder:32b",
            CapabilityProfile::LocalMedium,
            "rules",
            &[],
            &[ChatMessage {
                role: ChatRole::User,
                content: "Lee Cargo.toml".to_string(),
                images: Vec::new(),
                tool_call_id: None,
                tool_name: None,
            }],
            &default_tools(),
        );
        let res = provider.chat(compiled).await.unwrap();
        assert_eq!(res.tool_calls.len(), 1);
        assert_eq!(res.tool_calls[0].name, "read_file");
        assert_eq!(res.tool_calls[0].arguments["path"], "Cargo.toml");
        assert_eq!(res.usage.total_tokens, 30);

        server.await.unwrap();
    }

    #[test]
    fn circuit_breaker_resets_error_streak_after_success() {
        let mut breaker = CircuitBreaker::new(CircuitBreakerConfig {
            max_iterations: 10,
            max_total_tokens: 1000,
            max_wall_time_secs: 60,
            max_repeated_errors: 3,
        });

        breaker.record_tool_outcome("err:read_file", false).unwrap();
        breaker.record_tool_outcome("err:read_file", false).unwrap();
        // Un éxito reinicia el contador consecutivo.
        breaker.record_tool_outcome("ok:read_file", true).unwrap();
        breaker.record_tool_outcome("err:read_file", false).unwrap();
        breaker.record_tool_outcome("err:read_file", false).unwrap();
        assert!(matches!(
            breaker.record_tool_outcome("err:read_file", false),
            Err(CorvusError::CircuitBreakerTripped(_))
        ));
    }

    #[tokio::test]
    async fn worktree_tool_executor_git_diff_reports_changes() {
        let dir = TempDir::new().unwrap();
        let run_git = |args: &[&str]| {
            std::process::Command::new("git")
                .arg("-C")
                .arg(dir.path())
                .args(args)
                .output()
                .unwrap()
        };

        assert!(run_git(&["init"]).status.success());
        assert!(
            run_git(&["config", "user.email", "test@corvus.local"])
                .status
                .success()
        );
        assert!(
            run_git(&["config", "user.name", "Corvus Test"])
                .status
                .success()
        );
        std::fs::write(dir.path().join("a.txt"), "inicial\n").unwrap();
        assert!(run_git(&["add", "a.txt"]).status.success());
        assert!(run_git(&["commit", "-m", "init"]).status.success());

        let executor = WorktreeToolExecutor::filesystem_only(dir.path());
        let diff_call = ToolCallRequest {
            id: "d1".to_string(),
            name: "git_diff".to_string(),
            arguments: json!({}),
        };

        let clean = executor.execute_tool(&diff_call).await.unwrap();
        assert_eq!(clean, "(sin cambios en el worktree)");

        std::fs::write(dir.path().join("a.txt"), "modificado\n").unwrap();
        let dirty = executor.execute_tool(&diff_call).await.unwrap();
        assert!(dirty.contains("a.txt"));
        assert!(dirty.contains("+modificado"));
    }

    async fn read_http_request(stream: &mut tokio::net::TcpStream) -> String {
        let mut buf = Vec::new();
        let mut tmp = [0u8; 4096];
        let mut expected_total: Option<usize> = None;

        loop {
            let n = stream.read(&mut tmp).await.unwrap();
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&tmp[..n]);

            if expected_total.is_none()
                && let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n")
            {
                let headers_end = pos + 4;
                let headers_str = String::from_utf8_lossy(&buf[..headers_end]);
                let content_len = headers_str
                    .lines()
                    .find_map(|line| {
                        let (k, v) = line.split_once(':')?;
                        if k.eq_ignore_ascii_case("content-length") {
                            v.trim().parse::<usize>().ok()
                        } else {
                            None
                        }
                    })
                    .unwrap_or(0);
                expected_total = Some(headers_end + content_len);
            }

            if let Some(total) = expected_total
                && buf.len() >= total
            {
                break;
            }
        }

        String::from_utf8_lossy(&buf).into_owned()
    }

    #[tokio::test]
    async fn ollama_provider_sends_multimodal_images_and_extracts_thinking() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let raw_req = read_http_request(&mut stream).await;
            assert!(raw_req.contains("\"images\":[\"QUJD\"]"));
            let body = json!({
                "model": "gemma4:e4b-it-qat",
                "message": {
                    "role": "assistant",
                    "thinking": "Paso 1 interno",
                    "content": "<think>Paso 2 inline</think>\nRespuesta final limpia."
                },
                "done": true,
                "done_reason": "stop",
                "prompt_eval_count": 30,
                "eval_count": 15
            })
            .to_string();
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(resp.as_bytes()).await.unwrap();
        });

        let provider = Arc::new(OllamaProvider::new(format!("http://{addr}")));
        let worktree = TempDir::new().unwrap();
        let executor = Arc::new(WorktreeToolExecutor::filesystem_only(worktree.path()));
        let agent = NativeAgentLoop::new(provider, executor);

        let req = AgentRunRequest {
            session_id: SessionId::new(),
            worktree_path: PathBuf::from(worktree.path()),
            model: "gemma4:e4b-it-qat".to_string(),
            profile: CapabilityProfile::LocalCompact,
            prompt: "Describe esta imagen".to_string(),
            network: NetworkPolicy::DenyAll,
            circuit_breaker: CircuitBreakerConfig::default(),
        };

        let (tx, mut rx) = mpsc::channel(16);
        let res = agent
            .run_with_images(
                &req,
                "rules",
                &[],
                &[],
                &[],
                &["QUJD".to_string()],
                Some(&tx),
            )
            .await
            .unwrap();
        drop(tx);
        assert_eq!(res.final_response, "Respuesta final limpia.");

        let mut events = Vec::new();
        while let Some(ev) = rx.recv().await {
            events.push(ev);
        }
        assert!(events.iter().any(|ev| matches!(
            ev,
            AgentEvent::AgentThinking { content, .. }
                if content.contains("Paso 1 interno") && content.contains("Paso 2 inline")
        )));

        server.await.unwrap();
    }

    #[tokio::test]
    async fn ollama_provider_formats_tool_results_as_merged_user_turn_and_cleans_channel_tags() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let raw_req = read_http_request(&mut stream).await;
            let (_, body_str) = raw_req.split_once("\r\n\r\n").unwrap();
            let parsed_req: serde_json::Value = serde_json::from_str(body_str).unwrap();
            let msgs = parsed_req["messages"].as_array().unwrap();
            assert!(
                msgs.iter().all(|m| m["role"] != "tool"),
                "En modo Ollama no deben enviarse roles 'tool' sueltos: {msgs:?}"
            );
            assert_eq!(msgs.len(), 4);
            assert_eq!(msgs[3]["role"], "user");
            let tool_turn = msgs[3]["content"].as_str().unwrap();
            assert!(tool_turn.contains("[Resultado de herramienta 'read_file']\ncontenido 1"));
            assert!(tool_turn.contains("[Resultado de herramienta 'git_diff']\n+diff ok"));

            let body = json!({
                "model": "gemma4:e4b-it-qat",
                "message": {
                    "role": "assistant",
                    "thinking": "<|channel>thought\nAnalizando salida limpia<channel|>",
                    "content": "<|thought|>Respuesta verificada<|/thought|>"
                },
                "done": true,
                "done_reason": "stop",
                "prompt_eval_count": 20,
                "eval_count": 10
            })
            .to_string();
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(resp.as_bytes()).await.unwrap();
        });

        let provider = OllamaProvider::new(format!("http://{addr}"));
        let history = vec![
            ChatMessage {
                role: ChatRole::User,
                content: "Lee y compara".to_string(),
                images: Vec::new(),
                tool_call_id: None,
                tool_name: None,
            },
            ChatMessage {
                role: ChatRole::Assistant,
                content: "<tool_call>{\"name\":\"read_file\",\"arguments\":{\"path\":\"a.rs\"}}</tool_call>\n<tool_call>{\"name\":\"git_diff\",\"arguments\":{}}</tool_call>".to_string(),
                images: Vec::new(),
                tool_call_id: None,
                tool_name: None,
            },
            ChatMessage {
                role: ChatRole::Tool,
                content: "contenido 1".to_string(),
                images: Vec::new(),
                tool_call_id: Some("c1".to_string()),
                tool_name: Some("read_file".to_string()),
            },
            ChatMessage {
                role: ChatRole::Tool,
                content: "+diff ok".to_string(),
                images: Vec::new(),
                tool_call_id: Some("c2".to_string()),
                tool_name: Some("git_diff".to_string()),
            },
        ];

        let compiled = ContextCompiler::compile(
            "gemma4:e4b-it-qat",
            CapabilityProfile::LocalCompact,
            "Reglas del sistema",
            &[],
            &history,
            &default_tools(),
        );
        let res = provider.chat(compiled).await.unwrap();
        assert_eq!(res.thinking.as_deref(), Some("Analizando salida limpia"));
        assert_eq!(res.content, "Respuesta verificada");

        server.await.unwrap();
    }

    #[tokio::test]
    async fn run_in_sandbox_splits_inline_command_arguments_safely() {
        assert_eq!(
            crate::tools::split_command_line("python3 test_calc.py").unwrap(),
            vec!["python3", "test_calc.py"]
        );
        assert_eq!(
            crate::tools::split_command_line("python3 -c \"assert 2 + 2 == 4\"").unwrap(),
            vec!["python3", "-c", "assert 2 + 2 == 4"]
        );
        assert_eq!(
            crate::tools::split_command_line("echo 'hola mundo'").unwrap(),
            vec!["echo", "hola mundo"]
        );
        assert!(crate::tools::split_command_line("python3 \"sin cerrar").is_err());

        let worktree = TempDir::new().unwrap();
        let sandbox = Arc::new(MockSandboxProvider::new(SandboxExecOutput {
            exit_code: 0,
            stdout: "OK".to_string(),
            stderr: String::new(),
            timed_out: false,
            truncated: false,
            duration_ms: 4,
        }));
        let executor = WorktreeToolExecutor::new(
            worktree.path(),
            sandbox.clone(),
            NetworkPolicy::DenyAll,
            ResourceLimits::default(),
        );

        let out = executor
            .execute_tool(&ToolCallRequest {
                id: "call_sbx".to_string(),
                name: "run_in_sandbox".to_string(),
                arguments: json!({
                    "command": "python3 test_calc.py",
                    "args": []
                }),
            })
            .await
            .unwrap();
        assert!(out.contains("exit_code: 0"));
        let calls = sandbox.recorded_calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].command, "python3");
        assert_eq!(calls[0].args, vec!["test_calc.py".to_string()]);
    }

    #[tokio::test]
    async fn cloud_providers_openai_anthropic_and_gemini_handle_chat_tools_images_and_models() {
        // 1. OpenAI Compatible (chat + tools + vision + list_models)
        let oai_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let oai_addr = oai_listener.local_addr().unwrap();
        let oai_srv = tokio::spawn(async move {
            for _ in 0..2 {
                let (mut stream, _) = oai_listener.accept().await.unwrap();
                let raw = read_http_request(&mut stream).await;
                assert!(
                    raw.to_ascii_lowercase()
                        .contains("authorization: bearer sk-oai-test")
                );
                let body = if raw.starts_with("GET /v1/models") {
                    json!({ "data": [{ "id": "gpt-4o" }, { "id": "o3-mini" }] }).to_string()
                } else {
                    assert!(raw.contains("\"image_url\""));
                    assert!(raw.contains("[Resultado de herramienta 'read_file']"));
                    json!({
                        "choices": [{
                            "message": {
                                "role": "assistant",
                                "reasoning_content": "Pensando en OpenAI",
                                "content": "Respuesta OpenAI",
                                "tool_calls": [{
                                    "id": "tc_1",
                                    "type": "function",
                                    "function": { "name": "git_diff", "arguments": "{}" }
                                }]
                            },
                            "finish_reason": "tool_calls"
                        }],
                        "usage": { "prompt_tokens": 11, "completion_tokens": 7, "total_tokens": 18 }
                    })
                    .to_string()
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(resp.as_bytes()).await.unwrap();
            }
        });

        let oai =
            OpenAiCompatProvider::new(format!("http://{oai_addr}/v1"), "sk-oai-test", "openai");
        let oai_models = oai.list_models().await.unwrap();
        assert_eq!(oai_models[0].name, "gpt-4o");
        let oai_req = ContextCompiler::compile(
            "gpt-4o",
            CapabilityProfile::Frontier,
            "sys",
            &[],
            &[
                ChatMessage {
                    role: ChatRole::User,
                    content: "Mira foto".to_string(),
                    images: vec!["QUJD".to_string()],
                    tool_call_id: None,
                    tool_name: None,
                },
                ChatMessage {
                    role: ChatRole::Tool,
                    content: "ok".to_string(),
                    images: vec![],
                    tool_call_id: Some("t1".to_string()),
                    tool_name: Some("read_file".to_string()),
                },
            ],
            &default_tools(),
        );
        let oai_res = oai.chat(oai_req).await.unwrap();
        assert_eq!(oai_res.content, "Respuesta OpenAI");
        assert_eq!(oai_res.thinking.as_deref(), Some("Pensando en OpenAI"));
        assert_eq!(oai_res.tool_calls[0].name, "git_diff");
        oai_srv.await.unwrap();

        // 2. Anthropic Claude (x-api-key + thinking + tool_use)
        let ant_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ant_addr = ant_listener.local_addr().unwrap();
        let ant_srv = tokio::spawn(async move {
            let (mut stream, _) = ant_listener.accept().await.unwrap();
            let raw = read_http_request(&mut stream).await;
            assert!(raw.to_ascii_lowercase().contains("x-api-key: sk-ant-test"));
            let body = json!({
                "content": [
                    { "type": "thinking", "thinking": "Analizando en Claude" },
                    { "type": "text", "text": "Listo en Claude" },
                    { "type": "tool_use", "id": "tu_1", "name": "read_file", "input": { "path": "Cargo.toml" } }
                ],
                "stop_reason": "tool_use",
                "usage": { "input_tokens": 15, "output_tokens": 9 }
            })
            .to_string();
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(resp.as_bytes()).await.unwrap();
        });
        let ant = AnthropicProvider::new(format!("http://{ant_addr}"), "sk-ant-test", false);
        let ant_req = ContextCompiler::compile(
            "claude-sonnet-4-20250514",
            CapabilityProfile::Frontier,
            "sys",
            &[],
            &[ChatMessage {
                role: ChatRole::User,
                content: "Lee Cargo.toml".to_string(),
                images: vec![],
                tool_call_id: None,
                tool_name: None,
            }],
            &default_tools(),
        );
        let ant_res = ant.chat(ant_req).await.unwrap();
        assert_eq!(ant_res.content, "Listo en Claude");
        assert_eq!(ant_res.thinking.as_deref(), Some("Analizando en Claude"));
        assert_eq!(ant_res.tool_calls[0].name, "read_file");
        assert_eq!(ant_res.usage.total_tokens, 24);
        ant_srv.await.unwrap();

        // 3. Google Gemini (Bearer OAuth + functionCall + thought + list_models)
        let gem_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let gem_addr = gem_listener.local_addr().unwrap();
        let gem_srv = tokio::spawn(async move {
            for _ in 0..2 {
                let (mut stream, _) = gem_listener.accept().await.unwrap();
                let raw = read_http_request(&mut stream).await;
                assert!(
                    raw.to_ascii_lowercase()
                        .contains("authorization: bearer ya29.test-oauth")
                );
                let body = if raw.starts_with("GET /v1beta/models") {
                    json!({ "models": [{ "name": "models/gemini-2.5-pro" }] }).to_string()
                } else {
                    json!({
                        "candidates": [{
                            "content": {
                                "parts": [
                                    { "thought": true, "text": "Razonamiento Gemini" },
                                    { "text": "Respuesta Gemini" },
                                    { "functionCall": { "name": "list_files", "args": {} } }
                                ]
                            },
                            "finishReason": "STOP"
                        }],
                        "usageMetadata": { "promptTokenCount": 10, "candidatesTokenCount": 5, "totalTokenCount": 15 }
                    })
                    .to_string()
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(resp.as_bytes()).await.unwrap();
            }
        });
        let gem = GeminiProvider::new(format!("http://{gem_addr}"), "ya29.test-oauth", true);
        let gem_models = gem.list_models().await.unwrap();
        assert_eq!(gem_models[0].name, "gemini-2.5-pro");
        let gem_req = ContextCompiler::compile(
            "gemini-2.5-pro",
            CapabilityProfile::Frontier,
            "sys",
            &[],
            &[ChatMessage {
                role: ChatRole::User,
                content: "Lista archivos".to_string(),
                images: vec![],
                tool_call_id: None,
                tool_name: None,
            }],
            &default_tools(),
        );
        let gem_res = gem.chat(gem_req).await.unwrap();
        assert_eq!(gem_res.content, "Respuesta Gemini");
        assert_eq!(gem_res.thinking.as_deref(), Some("Razonamiento Gemini"));
        assert_eq!(gem_res.tool_calls[0].name, "list_files");
        gem_srv.await.unwrap();
    }

    #[tokio::test]
    async fn cloud_providers_normalize_urls_oauth_headers_and_models_shapes() {
        // 1. OpenAI Compatible: /chat/completions stripped, {"models":[...]} parsed, keyless allowed
        let local_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let local_addr = local_listener.local_addr().unwrap();
        let local_srv = tokio::spawn(async move {
            let (mut stream, _) = local_listener.accept().await.unwrap();
            let raw = read_http_request(&mut stream).await;
            assert!(raw.starts_with("GET /v1/models"));
            assert!(!raw.to_ascii_lowercase().contains("authorization:"));
            let body =
                json!({ "models": ["local-coder", { "name": "qwen2.5-coder" }] }).to_string();
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(resp.as_bytes()).await.unwrap();
        });
        let local_prov = OpenAiCompatProvider::new(
            format!("http://{local_addr}/v1/chat/completions"),
            "",
            "local_vllm",
        );
        let listed = local_prov.list_models().await.unwrap();
        assert_eq!(listed[0].name, "local-coder");
        assert_eq!(listed[1].name, "qwen2.5-coder");
        local_srv.await.unwrap();

        // 2. Bare endpoint omitting /v1 falls back to /v1/models on 404
        let bare_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let bare_addr = bare_listener.local_addr().unwrap();
        let bare_srv = tokio::spawn(async move {
            let (mut s1, _) = bare_listener.accept().await.unwrap();
            let r1 = read_http_request(&mut s1).await;
            assert!(r1.starts_with("GET /models"));
            s1.write_all(
                b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            )
            .await
            .unwrap();

            let (mut s2, _) = bare_listener.accept().await.unwrap();
            let r2 = read_http_request(&mut s2).await;
            assert!(r2.starts_with("GET /v1/models"));
            let body = json!([{ "id": "fallback-model" }]).to_string();
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            s2.write_all(resp.as_bytes()).await.unwrap();
        });
        let bare_prov =
            OpenAiCompatProvider::new(format!("http://{bare_addr}"), "sk-test", "custom");
        let bare_models = bare_prov.list_models().await.unwrap();
        assert_eq!(bare_models[0].name, "fallback-model");
        bare_srv.await.unwrap();

        // 3. Anthropic sk-ant-oat token automatically switches to Bearer + anthropic-beta
        let ant_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ant_addr = ant_listener.local_addr().unwrap();
        let ant_srv = tokio::spawn(async move {
            let (mut stream, _) = ant_listener.accept().await.unwrap();
            let raw = read_http_request(&mut stream).await;
            let low = raw.to_ascii_lowercase();
            assert!(low.contains("authorization: bearer sk-ant-oat01-demo"));
            assert!(low.contains("anthropic-beta: oauth-2025-04-20"));
            assert!(raw.starts_with("GET /v1/models"));
            let body = json!({ "data": [{ "id": "claude-sonnet-4-5" }] }).to_string();
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(resp.as_bytes()).await.unwrap();
        });
        let ant_oat =
            AnthropicProvider::new(format!("http://{ant_addr}/v1"), "sk-ant-oat01-demo", false);
        assert_eq!(
            ant_oat.list_models().await.unwrap()[0].name,
            "claude-sonnet-4-5"
        );
        ant_srv.await.unwrap();

        // 4. Gemini strips /v1beta suffix and orders gemini-* before embedding models
        let gem_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let gem_addr = gem_listener.local_addr().unwrap();
        let gem_srv = tokio::spawn(async move {
            let (mut stream, _) = gem_listener.accept().await.unwrap();
            let raw = read_http_request(&mut stream).await;
            assert!(raw.starts_with("GET /v1beta/models"));
            let body = json!({
                "models": [
                    { "name": "models/embedding-001" },
                    { "name": "models/gemini-2.5-flash" }
                ]
            })
            .to_string();
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(resp.as_bytes()).await.unwrap();
        });
        let gem = GeminiProvider::new(format!("http://{gem_addr}/v1beta"), "AIzaTest", false);
        let gem_models = gem.list_models().await.unwrap();
        assert_eq!(gem_models[0].name, "gemini-2.5-flash");
        assert_eq!(gem_models[1].name, "embedding-001");
        gem_srv.await.unwrap();
    }
}
