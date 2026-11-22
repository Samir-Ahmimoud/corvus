# Prompt de Continuidad (`HANDOFF.md`)

Este documento permite retomar el desarrollo de **`corvus`** en cualquier nueva sesión o cambio de modelo sin perder contexto arquitectónico, reglas de seguridad ni convenciones del repositorio.

---

## 1. Estado actual de los Hitos (Hoja de Ruta D-17)

| Hito | Alcance | Estado | Notas clave |
| :--- | :--- | :--- | :--- |
| **Hito 1** | Base segura ejecutable (Vertical Slice 1 / v0.1): Workspace Rust Edition 2024, `corvus-core`, `corvus-git` (worktrees + checkpoints sombra), `corvus-sandbox` (`bwrap` + proxy allowlist + bóveda `zeroize`), `corvus-llm` (`ContextCompiler` + Ollama `gemma4:e4b-it-qat` + runtime nativo), `corvus-daemon`, `corvus-cli` y `docs/` | **Completado y verificado** | Smoke test E2E real con `bwrap` + `gemma4:e4b-it-qat` (`5/5` en `corvus doctor`, checkpoint `0002-pre-write_file`, rollback a `0001-init`) |
| **Hito 2** | Memoria y Decisión Local (v0.2): `corvus-graph` (Context Graph Temporal SQLite + FTS5 + `petgraph`/PPR, 4 vistas `Jev-Mem`, invalidación temporal, evolución A-MEM, aislamiento 2 capas `MemoryScope`, sanitizador y bóveda Obsidian bidireccional), `corvus-system1` (Plano System-One 100% local/offline entrenable con Feature Hashing + SGD + Brier Score), `corvus memory`/`inbox`/`system1` y TUI Inbox con `[a]`/`[x]` en 1 tecla | **Completado y verificado** | `cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings` (0 warnings), `cargo test --workspace` (**88/88 tests OK**: core 5, git 7, sandbox 13, llm 12, graph 11, system1 8, daemon 12, cli 20) y E2E real con bóveda Obsidian + `gemma4:e4b-it-qat` + Inbox + System-One |
| **Hito 3** | Flota, Skills Zero-Trust y BYOA/MCP (v0.3): `corvus-skills` (`skill.toml` + `SKILL.md`, pinning SHA-256, escáner anti-injection, cuarentena + Inbox/System-One, generador desde grafo, runtime `wasmtime` fuel/memory limits), `corvus-orchestrator` (`ByoaAgentBackend` sobre `portable-pty`+`bwrap`, servidor MCP JSON-RPC 2.0 `corvus mcp stdio`, `FanOutRunner`, `DagEngine` TOML, `DiffAnnotation`), integración CLI/TUI de 4 pestañas (`Skills` + anotaciones Diff) | **Completado y verificado** | `cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings` (0 warnings), `cargo test --workspace` (**123/123 tests OK** en 10 crates) y E2E real con `wasmtime`, `bwrap`+PTY, MCP stdio, DAG TOML y `gemma4:e4b-it-qat` (Fan-Out + Diff Review) |
| **Hito 4** | App Desktop 100% Rust (Fase 2 UI), Design Mode sobre CDP (Chrome DevTools Protocol), conectores GitHub/Linear y acceso remoto E2EE sobre el Event Log y `corvusd` | **Siguiente paso** | Toda la base de backend (`corvusd`, Context Graph, System-One, Skills WASM, MCP, Fan-Out, DAG, Diff Annotations) ya está operativa por IPC Unix |

---

## 2. Comandos esenciales de Build, Test y Entorno

En este entorno, `cargo` y `rustc` viven en `$HOME/.cargo/bin`, por lo que conviene anteponer `PATH` en cada invocación de shell:

```bash
# 1. Compilar todo el workspace
export PATH="$HOME/.cargo/bin:$PATH" && cd /home/sami/Escritorio/proyectos/corvus && cargo build --workspace

# 2. Ejecutar todos los tests del workspace (123 tests en 10 crates)
export PATH="$HOME/.cargo/bin:$PATH" && cd /home/sami/Escritorio/proyectos/corvus && cargo test -j 4 --workspace

# 3. Verificar Clippy estricto (sin warnings) y formato
export PATH="$HOME/.cargo/bin:$PATH" && cd /home/sami/Escritorio/proyectos/corvus && cargo fmt --all --check && cargo clippy --workspace --all-targets -- -D warnings

# 4. Comprobar dependencias externas del runtime Linux
which bwrap git ollama
ollama list
```

> **Nota sobre tests**: respetar la regla estricta de **no mutar variables de entorno globales** en tests (`std::env::set_var` es `unsafe` en Rust Edition 2024 y provoca condiciones de carrera entre tests paralelos).

---

## 3. Rutas clave del repositorio

| Ruta | Propósito |
| :--- | :--- |
| [`Cargo.toml`](../Cargo.toml) | Manifiesto raíz del workspace (`edition = "2024"`, 10 crates, dependencias y lints compartidos) |
| [`crates/corvus-core/`](../crates/corvus-core/Cargo.toml) | Errores, tipos, políticas, protocolo IPC (`default_vault_path`, `default_skills_dir`) y `traits` portables |
| [`crates/corvus-git/`](../crates/corvus-git/Cargo.toml) | Gestión de Git *worktrees*, *checkpoints* sombra y *diffs* |
| [`crates/corvus-sandbox/`](../crates/corvus-sandbox/Cargo.toml) | Sandbox Linux (`bwrap` + `build_bwrap_argv`), proxy HTTP *allowlist* y bóveda *Secretless* (`zeroize`) |
| [`crates/corvus-llm/`](../crates/corvus-llm/Cargo.toml) | Compilador de Contexto (`CapabilityProfile`), proveedor Ollama (`gemma4:e4b-it-qat`) y runtime nativo |
| [`crates/corvus-graph/`](../crates/corvus-graph/Cargo.toml) | Context Graph Temporal SQLite + FTS5 + `petgraph`/PPR, 4 vistas `Jev-Mem`, sanitizador 2 capas y bóveda Obsidian |
| [`crates/corvus-system1/`](../crates/corvus-system1/Cargo.toml) | Plano System-One 100% local y offline entrenable (Feature Hashing + SGD + Brier Score) |
| [`crates/corvus-skills/`](../crates/corvus-skills/Cargo.toml) | Registro Zero-Trust (`LocalSkillRegistry`), formato `skill.toml`+`SKILL.md`, pinning SHA-256, escáner anti-injection y sandbox `wasmtime` |
| [`crates/corvus-orchestrator/`](../crates/corvus-orchestrator/Cargo.toml) | Adaptadores BYOA PTY+`bwrap`, servidor MCP JSON-RPC 2.0, `FanOutRunner`, `DagEngine` TOML y `format_review_prompt` |
| [`crates/corvus-daemon/`](../crates/corvus-daemon/Cargo.toml) | Binario `corvusd` (Unix Socket `SO_PEERCRED`, SQLite + `diff_annotations`, gestor de sesiones, Context Graph, System-One, Skills, MCP/BYOA y Orquestación) |
| [`crates/corvus-cli/`](../crates/corvus-cli/Cargo.toml) | Binario `corvus` (CLI `skill`/`byoa`/`fanout`/`dag`/`diff`/`mcp stdio` + TUI `ratatui` 4 pestañas) |
| [`docs/DECISIONS.md`](./DECISIONS.md) | Log maestro de decisiones validadas (D-01 a D-22) y registro de verificación |
| [`docs/ARCHITECTURE.md`](./ARCHITECTURE.md) | Arquitectura, diagramas Mermaid y modelo de seguridad Zero-Trust |
| [`docs/rust-notes/00-workspace-y-fundamentos.md`](./rust-notes/00-workspace-y-fundamentos.md) | Apuntes didácticos 00: Cargo, workspace, `struct`, `enum`, `Result`, `trait` |
| [`docs/rust-notes/01-ownership-sandbox-async.md`](./rust-notes/01-ownership-sandbox-async.md) | Apuntes didácticos 01: ownership, `Arc<RwLock>`, `tokio`, `zeroize`, `SO_PEERCRED` |
| [`docs/rust-notes/02-grafos-sqlite-fts5-system1.md`](./rust-notes/02-grafos-sqlite-fts5-system1.md) | Apuntes didácticos 02: `petgraph`, FTS5, sanitización 2 capas, System-One y `PartialEq` vs `Eq` |
| [`docs/rust-notes/03-wasm-mcp-pty-orquestacion.md`](./rust-notes/03-wasm-mcp-pty-orquestacion.md) | Apuntes didácticos 03: `wasmtime` (*fuel*/`StoreLimits`), `portable-pty` + `bwrap`, MCP JSON-RPC 2.0, `JoinSet` y `toposort` |

---

## 4. Prompt listo para copiar y pegar (Cambio de modelo / Nueva sesión — Hito 4)

Copia y pega el siguiente bloque completo al comenzar una nueva conversación para continuar hacia el **Hito 4**:

````markdown
Estamos desarrollando **`corvus`** en `/home/sami/Escritorio/proyectos/corvus`, un ADE (Agentic Development Environment) **100% Rust puro** (Rust Edition `2024`, `publish = false` en todos los crates, decisiones D-01 a D-22).

### Contexto obligatorio que debes leer primero
Antes de proponer o editar código, lee:
1. `Cargo.toml`
2. `docs/DECISIONS.md` (decisiones D-01 a D-22) y `docs/ARCHITECTURE.md`
3. `crates/corvus-core/src/{lib.rs,error.rs,types.rs,traits.rs,ipc.rs}`
4. `crates/corvus-skills/src/lib.rs`, `crates/corvus-orchestrator/src/lib.rs`, `crates/corvus-daemon/src/session.rs` y `crates/corvus-cli/src/{main.rs,tui.rs}`.

### Estado verificado actual (Hitos 1, 2 y 3 / v0.3 completados)
- 10 crates compilando y verificados:
  ```bash
  export PATH="$HOME/.cargo/bin:$PATH" && cd /home/sami/Escritorio/proyectos/corvus && cargo fmt --all --check && cargo clippy --workspace --all-targets -- -D warnings && cargo test -j 4 --workspace
  ```
- **123/123 tests aprobados** (`corvus-core` 6, `corvus-git` 7, `corvus-sandbox` 14, `corvus-llm` 12, `corvus-graph` 11, `corvus-system1` 8, `corvus-skills` 9, `corvus-orchestrator` 9, `corvus-daemon` 17, `corvus-cli` 30), `clippy -D warnings` con 0 advertencias.
- Smoke tests E2E reales verificados con `corvusd` + `corvus` + `bwrap` + `wasmtime` + Ollama (`gemma4:e4b-it-qat`): bloqueo anti-injection en cuarentena, skill WASM ejecutada tras Inbox/System-One, `skill draft` desde Context Graph, `corvus mcp stdio` JSON-RPC 2.0, `byoa run` en PTY+`bwrap`, `dag run` TOML con shadow checkpoints, `diff annotate/review` y `fanout run` paralelo.

### Siguiente objetivo: Hito 4 ("Desktop Nativa Rust, Design Mode CDP, Integraciones y Acceso Remoto E2EE")
1. **App Desktop 100% Rust (Fase 2 UI, D-06)** (`crates/corvus-desktop` u otro crate dedicado en pure Rust p. ej. `egui`/`eframe` o `iced` evaluando compilación sin Node/Electron): conectada a `corvusd` por el protocolo IPC Unix existente (sesiones, diff visual con anotaciones en línea, Inbox de 1 tecla, visor de Skills, lanzador Fan-Out y editor/ejecutor DAG, y visor del Context Graph).
2. **Design Mode sobre CDP (Chrome DevTools Protocol)**: cliente WebSocket CDP en Rust puro + inspección de DOM/estilos de previews locales con envío directo de contexto estructurado al agente.
3. **Conectores externos gobernados (GitHub / Linear / Issues)**: integración usando la bóveda *Secretless* (`SecretVault`) y `EgressProxy` *allowlist* sin exponer tokens al LLM.
4. **Acceso remoto / alertas móviles cifradas E2EE** (aprobaciones Inbox remotas sin abrir puertos sin autenticar).

### Reglas estrictas de trabajo (D-05 y calidad Rust)
- Mantener 100% Rust puro (D-01), `publish = false` (D-19) y Linux-first detrás de `traits`.
- Conservar intactos todos los invariantes Zero-Trust (D-14/D-15/D-20/D-21): nunca montar `.git` padre en `bwrap`, nunca exponer secretos reales, `corvus-system1` 100% offline, y skills externas confinadas en `wasmtime`/sandbox tras cuarentena.
- No mutar variables de entorno globales en tests (`std::env::set_var` es unsafe en Edition 2024).
- Verificar `cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace`, E2E reales y actualizar `docs/{DECISIONS,ARCHITECTURE,HANDOFF}.md` + el cuaderno correspondiente en `docs/rust-notes/`.
````
