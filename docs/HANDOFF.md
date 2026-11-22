# Prompt de Continuidad (`HANDOFF.md`)

Este documento permite retomar el desarrollo de **`corvus`** en cualquier nueva sesión o cambio de modelo sin perder contexto arquitectónico, reglas de seguridad ni convenciones del repositorio.

---

## 1. Estado actual de los Hitos (Hoja de Ruta D-17)

| Hito | Alcance | Estado | Notas clave |
| :--- | :--- | :--- | :--- |
| **Hito 1** | Base segura ejecutable (Vertical Slice 1 / v0.1): Workspace Rust Edition 2024, `corvus-core`, `corvus-git` (worktrees + checkpoints sombra), `corvus-sandbox` (`bwrap` + proxy allowlist + bóveda `zeroize`), `corvus-llm` (`ContextCompiler` + Ollama `gemma4:e4b-it-qat` + runtime nativo), `corvus-daemon` (`corvusd` SQLite + Unix Socket `SO_PEERCRED`), `corvus-cli` (`corvus` CLI + TUI `ratatui`) y documentación en `docs/` | **Completado y verificado** | `cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings` (0 warnings), `cargo test --workspace` (**57/57 tests OK**: core 3, git 7, sandbox 13, llm 12, daemon 9, cli 13) y smoke test E2E real con `bwrap` + `gemma4:e4b-it-qat` (`5/5` en `corvus doctor`, creación de archivo por tool call, checkpoint `0002-pre-write_file`, rollback a `0001-init` y apagado limpio) |
| **Hito 2** | Memoria y Decisión Local: Context Graph Temporal (`MemoryGraph`: SQLite + `petgraph`/PPR, 4 vistas `Jev-Mem`, evolución A-MEM, proyección bidireccional Markdown estilo Obsidian), aislamiento en 2 capas (`MemoryScope`), Plano System-One (`DecisionPlane`) local entrenable y TUI Inbox con aprobación por 1 tecla | **Siguiente paso** | Contratos `MemoryGraph`, `GraphView`, `MemoryScope`, `DecisionPlane`, `TypedDecisionQuery` y `CalibratedChoice` ya preparados en `corvus-core::traits` |
| **Hito 3** | Skills Zero-Trust en 2 niveles (`SkillRegistry`, `skill.toml`, SHA-256, cuarentena anti-injection, WASM `wasmtime`/Sandbox) y adaptadores BYOA vía MCP/PTY (`AgentBackend`) | **Pendiente** | Contratos `SkillRegistry`, `SkillDescriptor`, `SkillStatus` y `AgentBackend` ya preparados en `corvus-core::traits` |
| **Hito 4** | Orquestador multi-agente Fan-Out + DAG sobre Event Log y Fase 2 App Desktop 100% Rust | **Pendiente** | `TaskId` y `AgentEventEnvelope`/`AgentEvent` ya modelados en `corvus-core::types` |

---

## 2. Comandos esenciales de Build, Test y Entorno

En este entorno, `cargo` y `rustc` viven en `$HOME/.cargo/bin`, por lo que conviene anteponer `PATH` en cada invocación de shell:

```bash
# 1. Compilar todo el workspace
export PATH="$HOME/.cargo/bin:$PATH" && cd /home/sami/Escritorio/proyectos/corvus && cargo build --workspace

# 2. Ejecutar todos los tests del workspace
export PATH="$HOME/.cargo/bin:$PATH" && cd /home/sami/Escritorio/proyectos/corvus && cargo test --workspace

# 3. Verificar Clippy estricto (sin warnings) y formato
export PATH="$HOME/.cargo/bin:$PATH" && cd /home/sami/Escritorio/proyectos/corvus && cargo clippy --all-targets -- -D warnings && cargo fmt --check

# 4. Comprobar dependencias externas del runtime Linux (para pruebas manuales/E2E)
which bwrap git ollama
ollama list
```

> **Nota sobre tests**: respetar la regla estricta de **no mutar variables de entorno globales** en tests (`std::env::set_var` es `unsafe` en Rust Edition 2024 y provoca condiciones de carrera entre tests paralelos).

---

## 3. Rutas clave del repositorio

| Ruta | Propósito |
| :--- | :--- |
| [`Cargo.toml`](../Cargo.toml) | Manifiesto raíz del workspace (`edition = "2024"`, dependencias y lints compartidos) |
| [`crates/corvus-core/src/lib.rs`](../crates/corvus-core/src/lib.rs) | Re-exportaciones públicas y pruebas base de `corvus-core` |
| [`crates/corvus-core/src/error.rs`](../crates/corvus-core/src/error.rs) | `CorvusError` (`thiserror`) y `Result<T>` |
| [`crates/corvus-core/src/types.rs`](../crates/corvus-core/src/types.rs) | IDs (`ProjectId`, `SessionId`, `TaskId`, `CheckpointId`), `CapabilityProfile`, `ProjectPolicy`, `NetworkPolicy`, `CircuitBreakerConfig`, `AgentEvent`, `SecretMetadata` |
| [`crates/corvus-core/src/traits.rs`](../crates/corvus-core/src/traits.rs) | Traits portables (`SandboxProvider`, `LlmProvider`, `AgentBackend`, `MemoryGraph`, `DecisionPlane`, `SkillRegistry`) |
| [`crates/corvus-core/src/ipc.rs`](../crates/corvus-core/src/ipc.rs) | Protocolo JSON-lines (`IpcRequest`, `IpcResponse`, `IpcPayload`, `HealthStatus`) y rutas (`default_socket_path`, `default_db_path`) |
| [`crates/corvus-git/`](../crates/corvus-git/Cargo.toml) | Gestión de Git *worktrees*, *checkpoints* sombra y *diffs* |
| [`crates/corvus-sandbox/`](../crates/corvus-sandbox/Cargo.toml) | Sandbox Linux (`bwrap`), proxy HTTP *allowlist* y bóveda *Secretless* (`zeroize`) |
| [`crates/corvus-llm/`](../crates/corvus-llm/Cargo.toml) | Compilador de Contexto (`CapabilityProfile`), proveedor Ollama (`gemma4:e4b-it-qat`) y runtime nativo |
| [`crates/corvus-daemon/`](../crates/corvus-daemon/Cargo.toml) | Binario `corvusd` (Unix Socket `SO_PEERCRED`, SQLite, gestor de sesiones y event bus) |
| [`crates/corvus-cli/`](../crates/corvus-cli/Cargo.toml) | Binario `corvus` (CLI `clap` + TUI `ratatui`/`crossterm`) |
| [`docs/DECISIONS.md`](./DECISIONS.md) | Log maestro de decisiones validadas (D-01 a D-19) |
| [`docs/ARCHITECTURE.md`](./ARCHITECTURE.md) | Arquitectura, diagramas Mermaid y modelo de seguridad Zero-Trust |
| [`docs/rust-notes/`](./rust-notes/00-workspace-y-fundamentos.md) | Apuntes didácticos de Rust desde cero aplicados al código de `corvus` |

---

## 4. Prompt listo para copiar y pegar (Cambio de modelo / Nueva sesión)

Copia y pega el siguiente bloque completo al comenzar una nueva conversación para continuar hacia el **Hito 2**:

````markdown
Estamos desarrollando **`corvus`** en `/home/sami/Escritorio/proyectos/corvus`, un orquestador local de agentes autónomos **100% Rust puro** (Rust Edition `2024`, `publish = false` en todos los crates, decisiones D-01 a D-19).

### Contexto obligatorio que debes leer primero
Antes de proponer o editar código, lee:
1. `Cargo.toml`
2. `docs/DECISIONS.md` (decisiones D-01 a D-19)
3. `docs/ARCHITECTURE.md`
4. `crates/corvus-core/src/lib.rs`, `error.rs`, `types.rs`, `traits.rs`, `ipc.rs`
5. El estado actual de `crates/corvus-git/`, `crates/corvus-sandbox/`, `crates/corvus-llm/`, `crates/corvus-daemon/` y `crates/corvus-cli/`.

### Estado y checklist inicial (Hito 1 / v0.1 completado)
Hito 1 quedó implementado y verificado (`57/57` tests en el workspace: `corvus-core` 3, `corvus-git` 7, `corvus-sandbox` 13, `corvus-llm` 12, `corvus-daemon` 9, `corvus-cli` 13; `clippy` sin advertencias; smoke test E2E real con `corvus doctor` 5/5 y `gemma4:e4b-it-qat`).

1. Antes de editar código nuevo, re-valida la base ejecutando:
   ```bash
   export PATH="$HOME/.cargo/bin:$PATH" && cd /home/sami/Escritorio/proyectos/corvus && cargo fmt --all --check && cargo clippy --workspace --all-targets -- -D warnings && cargo test --workspace
   ```
2. Consulta qué puedes inspeccionar y probar ya mismo con `target/debug/corvus doctor`, `corvus daemon start` y `corvus tui`.

### Siguiente objetivo: Hito 2 (Memoria en Grafo + Plano System-One + Inbox TUI)
Implementar de forma modular y siguiendo los contratos ya definidos en `crates/corvus-core/src/traits.rs`:
1. **Context Graph Temporal (`MemoryGraph`)** (D-02, D-10, D-12):
   - Persistencia embebida en SQLite (`rusqlite`) + grafo en memoria con `petgraph` y recuperación mediante *Personalized PageRank* (PPR).
   - Soportar las **4 vistas `Jev-Mem`** (`GraphView`: `Semantic`, `Temporal`, `Causal`, `Entity`) y validez temporal (`valid_from`, `valid_to` en `MemoryNodeSummary`).
   - Consolidación/evolución de memoria estilo **A-MEM**.
   - Proyección bidireccional en Markdown estilo **Obsidian** (legible y editable por el usuario).
   - **Aislamiento en 2 capas** (`MemoryScope::Project(ProjectId)` y `MemoryScope::Global`) con promoción explícita y sanitizada para evitar fugas entre proyectos.
2. **Plano System-One local (`DecisionPlane`)** (D-11, D-13):
   - Motor local 100% offline que recibe `TypedDecisionQuery` y devuelve `CalibratedChoice` (sin generación libre de texto).
   - Entrenable a partir del feedback del usuario.
3. **Autonomía escalonada + Inbox de 1 tecla en `corvus-cli` (`ratatui`)** (D-13):
   - Cola/Inbox interactiva en TUI para aprobar o rechazar acciones según riesgo con una sola tecla, retroalimentando el entrenamiento local de System-One.
4. **Integración con el Compilador de Contexto (`corvus-llm`)**:
   - Usar `summary_only_memory` en `CapabilityProfile` (`LocalCompact` / `LocalMedium`, p. ej. `gemma4:e4b-it-qat`) para inyectar solo `MemoryNodeSummary.short_summary` sin saturar la ventana de 8K/16K tokens.

### Reglas estrictas de trabajo (D-05 y calidad Rust)
- Mantener la arquitectura 100% Rust puro (D-01) y `publish = false` (D-19).
- No romper los invariantes Zero-Trust (D-14): nunca montar `.git` padre en `bwrap`, nunca exponer secretos reales dentro del sandbox ni al LLM (solo placeholders + Proxy allowlist + `zeroize`).
- No usar `unsafe` salvo justificación explícita imprescindible ni mutar variables de entorno globales en tests (`std::env::set_var`).
- Pasar `cargo test --workspace` y `cargo clippy --all-targets -- -D warnings`.
- Actualizar `docs/DECISIONS.md` (si hay nuevas decisiones D-20+), `docs/ARCHITECTURE.md`, `docs/HANDOFF.md` y añadir nuevos apuntes didácticos en `docs/rust-notes/` explicando en español los conceptos nuevos de Rust introducidos en Hito 2 (`petgraph`, `rusqlite`, concurrencia o algoritmos nuevos).
````
