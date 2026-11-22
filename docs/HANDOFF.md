# Prompt de Continuidad (`HANDOFF.md`)

Este documento permite retomar el desarrollo de **`corvus`** en cualquier nueva sesión o cambio de modelo sin perder contexto arquitectónico, reglas de seguridad ni convenciones del repositorio.

---

## 1. Estado actual de los Hitos (Hoja de Ruta D-17)

| Hito | Alcance | Estado | Notas clave |
| :--- | :--- | :--- | :--- |
| **Hito 1** | Base segura ejecutable (Vertical Slice 1 / v0.1): Workspace Rust Edition 2024, `corvus-core`, `corvus-git` (worktrees + checkpoints sombra), `corvus-sandbox` (`bwrap` + proxy allowlist + bóveda `zeroize`), `corvus-llm` (`ContextCompiler` + Ollama `gemma4:e4b-it-qat` + runtime nativo), `corvus-daemon`, `corvus-cli` y `docs/` | **Completado y verificado** | Smoke test E2E real con `bwrap` + `gemma4:e4b-it-qat` (`5/5` en `corvus doctor`, checkpoint `0002-pre-write_file`, rollback a `0001-init`) |
| **Hito 2** | Memoria y Decisión Local (v0.2): `corvus-graph` (Context Graph Temporal SQLite + FTS5 + `petgraph`/PPR, 4 vistas `Jev-Mem`, invalidación temporal, evolución A-MEM, aislamiento 2 capas `MemoryScope`, sanitizador y bóveda Obsidian bidireccional), `corvus-system1` (Plano System-One 100% local/offline entrenable con Feature Hashing + SGD + Brier Score), `corvus memory`/`inbox`/`system1` y TUI Inbox con `[a]`/`[x]` en 1 tecla | **Completado y verificado** | `cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings` (0 warnings), `cargo test --workspace` (**88/88 tests OK**: core 5, git 7, sandbox 13, llm 12, graph 11, system1 8, daemon 12, cli 20) y E2E real con bóveda Obsidian + `gemma4:e4b-it-qat` + Inbox + System-One |
| **Hito 3** | Skills Zero-Trust en 2 niveles (`SkillRegistry`, `skill.toml`, SHA-256, cuarentena/escáner anti-injection, runtime `wasmtime`/Sandbox) y adaptadores BYOA vía MCP/PTY (`AgentBackend`) | **Siguiente paso** | Contratos `SkillRegistry`, `SkillDescriptor`, `SkillStatus` y `AgentBackend` ya preparados en `corvus-core::traits` |
| **Hito 4** | Orquestador multi-agente Fan-Out + DAG sobre Event Log y Fase 2 App Desktop 100% Rust | **Pendiente** | `TaskId` y `AgentEventEnvelope`/`AgentEvent` ya modelados en `corvus-core::types` |

---

## 2. Comandos esenciales de Build, Test y Entorno

En este entorno, `cargo` y `rustc` viven en `$HOME/.cargo/bin`, por lo que conviene anteponer `PATH` en cada invocación de shell:

```bash
# 1. Compilar todo el workspace
export PATH="$HOME/.cargo/bin:$PATH" && cd /home/sami/Escritorio/proyectos/corvus && cargo build --workspace

# 2. Ejecutar todos los tests del workspace (88 tests en 8 crates)
export PATH="$HOME/.cargo/bin:$PATH" && cd /home/sami/Escritorio/proyectos/corvus && cargo test --workspace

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
| [`Cargo.toml`](../Cargo.toml) | Manifiesto raíz del workspace (`edition = "2024"`, 8 crates, dependencias y lints compartidos) |
| [`crates/corvus-core/`](../crates/corvus-core/Cargo.toml) | Errores, tipos, políticas, protocolo IPC (`default_vault_path`) y `traits` portables |
| [`crates/corvus-git/`](../crates/corvus-git/Cargo.toml) | Gestión de Git *worktrees*, *checkpoints* sombra y *diffs* |
| [`crates/corvus-sandbox/`](../crates/corvus-sandbox/Cargo.toml) | Sandbox Linux (`bwrap`), proxy HTTP *allowlist* y bóveda *Secretless* (`zeroize`) |
| [`crates/corvus-llm/`](../crates/corvus-llm/Cargo.toml) | Compilador de Contexto (`CapabilityProfile`), proveedor Ollama (`gemma4:e4b-it-qat`) y runtime nativo |
| [`crates/corvus-graph/`](../crates/corvus-graph/Cargo.toml) | Context Graph Temporal SQLite + FTS5 + `petgraph`/PPR, 4 vistas `Jev-Mem`, sanitizador 2 capas y bóveda Obsidian |
| [`crates/corvus-system1/`](../crates/corvus-system1/Cargo.toml) | Plano System-One 100% local y offline entrenable (Feature Hashing + SGD + Brier Score) |
| [`crates/corvus-daemon/`](../crates/corvus-daemon/Cargo.toml) | Binario `corvusd` (Unix Socket `SO_PEERCRED`, SQLite, gestor de sesiones, Context Graph y System-One) |
| [`crates/corvus-cli/`](../crates/corvus-cli/Cargo.toml) | Binario `corvus` (CLI `clap` + TUI `ratatui` con Diff/Checkpoints/Inbox 1-tecla) |
| [`docs/DECISIONS.md`](./DECISIONS.md) | Log maestro de decisiones validadas (D-01 a D-19) y registro de verificación |
| [`docs/ARCHITECTURE.md`](./ARCHITECTURE.md) | Arquitectura, diagramas Mermaid y modelo de seguridad Zero-Trust |
| [`docs/rust-notes/00-workspace-y-fundamentos.md`](./rust-notes/00-workspace-y-fundamentos.md) | Apuntes didácticos 00: Cargo, workspace, `struct`, `enum`, `Result`, `trait` |
| [`docs/rust-notes/01-ownership-sandbox-async.md`](./rust-notes/01-ownership-sandbox-async.md) | Apuntes didácticos 01: ownership, `Arc<RwLock>`, `tokio`, `zeroize`, `SO_PEERCRED` |
| [`docs/rust-notes/02-grafos-sqlite-fts5-system1.md`](./rust-notes/02-grafos-sqlite-fts5-system1.md) | Apuntes didácticos 02: `petgraph`, FTS5, sanitización 2 capas, System-One y `PartialEq` vs `Eq` |

---

## 4. Prompt listo para copiar y pegar (Cambio de modelo / Nueva sesión — Hito 3)

Copia y pega el siguiente bloque completo al comenzar una nueva conversación para continuar hacia el **Hito 3**:

````markdown
Estamos desarrollando **`corvus`** en `/home/sami/Escritorio/proyectos/corvus`, un ADE (Agentic Development Environment) **100% Rust puro** (Rust Edition `2024`, `publish = false` en todos los crates, decisiones D-01 a D-19).

### Contexto obligatorio que debes leer primero
Antes de proponer o editar código, lee:
1. `Cargo.toml`
2. `docs/DECISIONS.md` (decisiones D-01 a D-19)
3. `docs/ARCHITECTURE.md`
4. `crates/corvus-core/src/{lib.rs,error.rs,types.rs,traits.rs,ipc.rs}`
5. `crates/corvus-graph/src/lib.rs`, `crates/corvus-system1/src/lib.rs`, `crates/corvus-daemon/src/session.rs` y `crates/corvus-cli/src/{main.rs,tui.rs}`.

### Estado verificado actual (Hito 1 + Hito 2 / v0.2 completados)
- 8 crates compilando y verificados:
  ```bash
  export PATH="$HOME/.cargo/bin:$PATH" && cd /home/sami/Escritorio/proyectos/corvus && cargo fmt --all --check && cargo clippy --workspace --all-targets -- -D warnings && cargo test --workspace
  ```
- **88/88 tests aprobados** (`corvus-core` 5, `corvus-git` 7, `corvus-sandbox` 13, `corvus-llm` 12, `corvus-graph` 11, `corvus-system1` 8, `corvus-daemon` 12, `corvus-cli` 20), `clippy -D warnings` con 0 advertencias.
- Smoke tests E2E reales verificados con `corvusd` + `corvus` + `bwrap` + `gemma4:e4b-it-qat` en Ollama + bóveda Markdown estilo Obsidian + entrenamiento local de System-One.

### Siguiente objetivo: Hito 3 ("Flota, Skills Zero-Trust y BYOA/MCP")
Implementar sobre los contratos en `crates/corvus-core/src/traits.rs`:
1. **`crates/corvus-skills` (`SkillRegistry`)** (D-04, D-13, D-15):
   - Formato único `skill.toml` + `SKILL.md` (skills declarativas y con código).
   - Descarga controlada desde fuentes confiables con pinning inmutable **SHA-256**.
   - Pipeline de cuarentena + escáner estático anti-*prompt injection* (Unicode oculto, URLs no autorizadas, patrones maliciosos) + triage rápido con `corvus-system1` + aprobación explícita obligatoria en el Inbox (`InboxProposalKind::CandidateSkill`).
   - Generación automática de borradores de skills y agentes desde patrones exitosos del Context Graph.
   - Ejecución aislada de código de skills con **WebAssembly (`wasmtime` / WASI)** con capacidades mínimas o sandbox Linux.
2. **Servidor MCP interno + Adaptadores BYOA (`AgentBackend`)** (D-08):
   - Exponer el Context Graph, skills activas e índice de trabajo vía servidor MCP local de `corvusd`.
   - Adaptador BYOA vía PTY para orquestar CLIs externos (Claude Code, Codex, Gemini CLI, OpenCode) dentro del mismo sandbox `bwrap` + proxy secretless.
3. **Orquestación multi-agente y revisión rica** (D-16):
   - Fan-Out ("Best-of-N") paralelo en worktrees aislados + Pipelines DAG reproducibles en TOML + anotaciones en línea sobre diffs para reenviar feedback al agente.

### Reglas estrictas de trabajo (D-05 y calidad Rust)
- Mantener la arquitectura 100% Rust puro (D-01) y `publish = false` (D-19).
- Conservar intactos los invariantes Zero-Trust (D-14/D-15): nunca montar `.git` padre en `bwrap`, nunca exponer secretos reales al LLM o sandbox (solo placeholders + Proxy allowlist + `zeroize`), y `corvus-system1` siempre 100% offline.
- No usar `unsafe` salvo justificación explícita imprescindible ni mutar variables de entorno globales en tests (`std::env::set_var`).
- Pasar `cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings` y `cargo test --workspace`.
- Actualizar `docs/DECISIONS.md`, `docs/ARCHITECTURE.md`, `docs/HANDOFF.md` y añadir el siguiente cuaderno en `docs/rust-notes/` explicando en español los conceptos nuevos del Hito 3 (`wasmtime`, MCP, PTYs, paralelismo Tokio/Fan-Out).
````
