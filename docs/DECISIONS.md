# Registro Maestro de Decisiones Arquitectónicas (`DECISIONS.md`)

Este documento recoge las decisiones de diseño e ingeniería validadas para **`corvus`** (**D-01 a D-27**). Funciona como la fuente única de verdad sobre *qué* se decidió, *por qué* se descartaron otras alternativas y *cómo* impacta cada decisión en el workspace de Rust y en la hoja de ruta por *vertical slices*.

> **Convenciones de trazabilidad**: cada decisión enlaza con los contratos y manifiestos reales del repositorio, principalmente [Cargo.toml](../Cargo.toml), el crate núcleo [`corvus-core`](../crates/corvus-core/src/lib.rs), la especificación visual [`DESIGN.md`](../DESIGN.md) y el estudio comparativo [`ORCA_ADE_STUDY.md`](./ORCA_ADE_STUDY.md).

---

## Índice tabular de decisiones (D-01 a D-27)

| ID | Título | Categoría | Estado | Impacto principal y artefactos clave |
| :--- | :--- | :--- | :--- | :--- |
| **D-01** | 100% Rust puro | Stack / Lenguaje | Validada | Workspace Cargo Edition 2024 (`Cargo.toml`), seguridad de memoria, binarios nativos sin runtime externo |
| **D-02** | Memoria agéntica basada en grafos (Context Graph) con vista estilo Obsidian | Memoria / UX | Validada | Supera RAG plano; proyección legible en Markdown enlazado; contrato `MemoryGraph` |
| **D-03** | Estructura única agnóstica adaptable a cualquier modelo (incluidos locales Ollama) | LLM / Portabilidad | Validada | Soporte nativo para modelos locales como `gemma4:e4b-it-qat` y modelos cloud bajo `LlmProvider` |
| **D-04** | Aprendizaje multi-proyecto y descarga segura de skills | Capacidades / Seguridad | Validada | Reutilización segura de conocimiento y habilidades entre repositorios bajo verificación estricta |
| **D-05** | Dinámica de trabajo asistida + apuntes Rust + log + prompt de continuidad | Metodología | Validada | El usuario valida arquitectura/código; el asistente implementa y mantiene `docs/` actualizado |
| **D-06** | Daemon `corvusd` 100% Rust + Fase 1 CLI/TUI (`ratatui`) -> Fase 2 Desktop Rust | Arquitectura / UI | Validada | Binarios `corvusd` (`corvus-daemon`) y `corvus` (`corvus-cli`) con `ratatui` + `crossterm` sobre Unix Socket |
| **D-07** | Linux-first con `traits` portables | Plataforma | Validada | Primitivas Linux reales hoy (`bwrap`, `SO_PEERCRED`), abstraídas tras `SandboxProvider` y `corvus-core::traits` |
| **D-08** | Motor Híbrido Dual (Runtime propio Rust primero + Adaptador BYOA vía MCP/PTY) | Runtime de Agentes | Validada | Contrato unificado `AgentBackend` en `corvus-core::traits` para runtime nativo y futuros agentes externos |
| **D-09** | Estructura Única + Compilador de Contexto por Perfiles de Capacidad | Context Engineering | Validada | `CapabilityProfile` (`LocalCompact`, `LocalMedium`, `Frontier`), `CompiledLlmRequest`, `ToolDefinition.essential` |
| **D-10** | Context Graph Temporal SQLite + `petgraph`/PPR + 4 vistas `Jev-Mem` + A-MEM + Obsidian | Memoria (Hito 2) | Validada | `GraphView` (`Semantic`, `Temporal`, `Causal`, `Entity`), `MemoryNodeSummary` con validez temporal (`valid_from`/`valid_to`) |
| **D-11** | Plano System-One 100% local y offline entrenable | Ruteo / Decisión (Hito 2) | Validada | Contrato `DecisionPlane`, `TypedDecisionQuery` -> `CalibratedChoice` (sin generación libre ni fuga de datos) |
| **D-12** | 2 Capas de aislamiento multi-proyecto (Grafo Global + Grafos por Proyecto) | Aislamiento de Memoria | Validada | `MemoryScope::Project(ProjectId)` vs `MemoryScope::Global` con promoción sanitizada |
| **D-13** | Autonomía escalonada por riesgo (Inbox con 1 tecla entrena System-One) | UX / Gobernanza | Validada | Flujo de aprobación humana de baja fricción en TUI (`ratatui`) que retroalimenta `DecisionPlane` |
| **D-14** | Sandbox nativo Linux (`bwrap` + Landlock + seccomp) + Proxy allowlist + Secretless (`zeroize`) | Seguridad / Sandbox | Validada | `NetworkPolicy` (`DenyAll`, `Allowlist`), `ResourceLimits`, `SecretMetadata`, `zeroize` en `corvus-sandbox` |
| **D-15** | Skills Zero-Trust en 2 niveles (`skill.toml`, SHA-256, cuarentena, WASM `wasmtime`/Sandbox) | Extensibilidad (Hito 3) | Validada | `SkillStatus` (`Quarantined`, `Active`, `Rejected`, `Superseded`), `SkillDescriptor`, `SkillRegistry` |
| **D-16** | Orquestador basado en eventos (Interactivo + Fan-Out + DAG) + Checkpoints Git Sombra + Circuit Breakers | Orquestación | Validada | `AgentEventEnvelope`, `AgentEvent`, `CheckpointInfo`, `WorktreeInfo`, `CircuitBreakerConfig` |
| **D-17** | Hoja de Ruta por Vertical Slices (Hito 1 -> Hito 4) | Planificación | Validada | Cada hito entrega valor verificable de extremo a extremo sin bloqueos entre fases |
| **D-18** | Nombre del proyecto: `corvus` (`corvus`, `corvusd`) | Identidad | Validada | Crates `corvus-*`, binario CLI/TUI `corvus`, binario daemon `corvusd`, política `.corvus-policy.toml` |
| **D-19** | Proyecto privado por ahora (`publish = false`) | Distribución / Licencia | Validada | Todos los manifiestos `crates/*/Cargo.toml` declaran `publish = false` |
| **D-20** | Runtime WASM puro (`wasmtime`) sin WASI/imports + *fuel metering* y `StoreLimits` | Seguridad Skills (Hito 3) | Validada | `WasmSkillRunner` (`consume_fuel`, límite duro de memoria/instancias, ABI memoria UTF-8 e `i32`) |
| **D-21** | Servidor MCP JSON-RPC 2.0 unificado en `corvusd` (`corvus mcp stdio`) + BYOA PTY+`bwrap` | Interoperabilidad (Hito 3) | Validada | `McpServer`, `ByoaAgentBackend`, `build_bwrap_argv(..., extra_ro_binds)` con `validate_extra_ro_bind` |
| **D-22** | Orquestación Fan-Out híbrida + DAG TOML validado con `toposort` + Diff Annotations en SQLite | Orquestación (Hito 3) | Validada | `FanOutRunner`, `DagEngine`, `format_review_prompt`, tabla `diff_annotations` en `EventStore` |
| **D-23** | App Desktop Nativa 100% Rust con `eframe 0.37` / `egui 0.37` (`glow`) sobre IPC Unix | Desktop UI (Hito 4) | Validada | [`crates/corvus-desktop/`](../crates/corvus-desktop/Cargo.toml), `CorvusDesktopApp`, `DesktopBridge`, 7 pestañas y tests *headless* |
| **D-24** | Design Mode CDP *loopback-first* + Conectores GitHub/Linear *secretless* vía `EgressProxy` | Integraciones (Hito 4) | Validada | [`crates/corvus-integrations/`](../crates/corvus-integrations/Cargo.toml), `CdpClient`, `GitHubConnector`, `LinearConnector` |
| **D-25** | Acceso remoto y alertas móviles E2EE *opt-in* (`X25519` + `HKDF-SHA256` + `ChaCha20-Poly1305`) | Seguridad Remota (Hito 4) | Validada | [`crates/corvus-remote/`](../crates/corvus-remote/Cargo.toml), `RemoteManager` (`0o600`), anti-replay y `RemoteGateway` (`--remote-bind`) |
| **D-26** | Sistema de Diseño Bohemian (6 tonalidades) y Logo Artesanal Corvus | Diseño / UX Desktop | Validada | [`DESIGN.md`](../DESIGN.md), [`corvus-logo.svg`](../crates/corvus-desktop/assets/corvus-logo.svg), [`theme.rs`](../crates/corvus-desktop/src/theme.rs) (`ThemePreset` + alias serde, fuentes serif y `contrasting_fg`) |
| **D-27** | Arquitectura Dual Corvus + Fork `corvus-orca` y Paridad de Patrones ADE de Orca | Arquitectura Dual / Paridad | Validada | [`ORCA_ADE_STUDY.md`](./ORCA_ADE_STUDY.md), `feat/bohemian-orca-ade` (`corvus`), `feat/corvus-bohemian` (`corvus-orca`), `corvus mcp stdio`, Worktree Fleet/Needs-You, Jump Palette (`Ctrl+K`), Chat↔Terminal, AI Commit/PR |

---

## Detalle de decisiones

### D-01: 100% Rust puro
- **Contexto**: Se buscaba construir un orquestador local de agentes autónomos seguro, rápido, con bajo consumo de RAM y capaz de convivir con modelos locales en la misma máquina sin saturar recursos.
- **Opciones y pros/contras evaluados**:
  - *Python / TypeScript (Node/Bun)*: Mayor velocidad inicial de prototipado para SDKs de IA, pero dependencias pesadas en runtime, mayor consumo de memoria, tipado débil o en tiempo de ejecución, y fricción al interactuar con syscalls Linux (`namespaces`, `Landlock`, `seccomp`, `SO_PEERCRED`).
  - *Go*: Buen soporte para daemons y concurrencia, pero carece de garantías de *ownership* sin recolector de basura y de herramientas como `zeroize` con control determinístico de memoria para bóvedas de secretos.
  - *Rust puro*: Curva de aprendizaje más exigente al inicio, pero seguridad de memoria en compilación, manejo explícito de errores (`Result<T, E>`), control fino de procesos y memoria (`zeroize`), rendimiento nativo y compilación a binarios estáticos/autocontenidos.
- **Decisión tomada**: Implementar todo el ecosistema `corvus` en **100% Rust puro** (Edition `2024`, definido en [Cargo.toml](../Cargo.toml)).
- **Impacto arquitectónico**: Workspace Cargo unificado con 6 crates (`corvus-core`, `corvus-git`, `corvus-sandbox`, `corvus-llm`, `corvus-daemon`, `corvus-cli`), lints estrictos de `clippy` (`all = "warn"` en workspace) y aprendizaje progresivo documentado en `docs/rust-notes/`.

---

### D-02: Memoria agéntica basada en grafos (Context Graph) con vista estilo Obsidian
- **Contexto**: La memoria basada únicamente en fragmentos planos (*chunks* vectoriales tradicionales / RAG ingenuo) pierde las relaciones causales, la evolución temporal de los hechos y la trazabilidad legible por humanos.
- **Opciones y pros/contras evaluados**:
  - *RAG vectorial puro*: Fácil de montar, pero opaco para el usuario, propenso a recuperar hechos obsoletos o contradictorios sin saber cuál prevalece.
  - *Archivos Markdown sueltos sin grafo*: Muy legibles para humanos (estilo Obsidian), pero lentos e imprecisos para recuperación multi-salto por el agente.
  - *Context Graph con proyección estilo Obsidian*: Combina consultas estructurales/temporales rápidas en grafo con una representación Markdown con wikilinks auditable y editable por el usuario.
- **Decisión tomada**: Adoptar una memoria agéntica basada en **Context Graph** acompañada de una vista legible y bidireccional estilo **Obsidian**.
- **Impacto arquitectónico**: En [`crates/corvus-core/src/traits.rs`](../crates/corvus-core/src/traits.rs) queda definido el contrato `MemoryGraph` y la estructura `MemoryNodeSummary` desde el Hito 1 para que la implementación completa entre en el Hito 2 sin romper la arquitectura.

---

### D-03: Estructura única agnóstica adaptable a cualquier modelo (incluidos locales Ollama)
- **Contexto**: El proyecto debe funcionar tanto offline con modelos locales compactos (por ejemplo, `gemma4:e4b-it-qat` corriendo en Ollama) como con modelos medianos o *frontier* cuando el usuario decida usarlos, sin reescribir prompts ni lógica de agente por cada proveedor.
- **Opciones y pros/contras evaluados**:
  - *Prompts y flujo acoplados a un único modelo/API (p. ej. solo OpenAI/Anthropic)*: Sencillo al principio, pero inutilizable en local o cuando el modelo tiene ventana de 8K tokens y tool calling limitado.
  - *Un flujo distinto por cada proveedor*: Duplicación masiva de código y bugs divergentes.
  - *Estructura interna única + capa de adaptación*: Una sola definición de mensajes, herramientas y sesiones que se compila según las capacidades del modelo destino.
- **Decisión tomada**: Mantener una estructura única agnóstica de modelo, con soporte prioritario para **Ollama local** (modelo de referencia `gemma4:e4b-it-qat`) y apertura total a otros proveedores detrás del mismo contrato.
- **Impacto arquitectónico**: Se definen `ChatMessage`, `ChatRole`, `ToolDefinition`, `ToolCallRequest`, `ModelInfo`, `LlmResponse` y el trait `LlmProvider` en [`crates/corvus-core/src/traits.rs`](../crates/corvus-core/src/traits.rs), junto al crate dedicado `corvus-llm`.

---

### D-04: Aprendizaje multi-proyecto y descarga segura de skills
- **Contexto**: El usuario trabaja en múltiples repositorios y desea que el asistente reutilice patrones aprendidos, genere agentes o skills reutilizables y pueda incorporar skills externas desde internet sin comprometer su máquina ni mezclar secretos entre proyectos.
- **Opciones y pros/contras evaluados**:
  - *Memoria totalmente aislada sin transferencia*: Segura, pero obliga a re-enseñar lo mismo en cada proyecto nuevo.
  - *Memoria compartida globalmente sin filtros y descarga directa de scripts*: Peligroso (exfiltración de secretos entre proyectos y ejecución remota arbitraria / *prompt injection*).
  - *Aprendizaje multi-proyecto gobernado + descarga con cuarentena Zero-Trust*: Permite transferir conocimiento generalizable y habilidades verificadas bajo controles estrictos.
- **Decisión tomada**: Habilitar el aprendizaje multi-proyecto y la generación/descarga de skills bajo aislamiento de memoria en 2 capas (D-12) y pipeline Zero-Trust (D-15).
- **Impacto arquitectónico**: Impacta en `ProjectId` y `MemoryScope` ([`traits.rs`](../crates/corvus-core/src/traits.rs)), en la política por proyecto `ProjectPolicy` ([`types.rs`](../crates/corvus-core/src/types.rs)) y en el futuro registro `SkillRegistry`.

---

### D-05: Dinámica de trabajo (usuario valida, asistente programa + apuntes Rust + log + prompt de continuidad)
- **Contexto**: El usuario tiene perfil técnico, valida decisiones arquitectónicas, pero está aprendiendo Rust desde cero y necesita continuidad robusta entre sesiones o cambios de modelo de asistencia.
- **Opciones y pros/contras evaluados**:
  - *Delegación opaca sin documentación*: Rápida a corto plazo, pero deja al usuario sin comprensión del código ni trazabilidad de decisiones.
  - *Trabajo colaborativo con documentación viva*: El asistente programa de forma modular, explica los conceptos reales de Rust usados en el proyecto, registra decisiones y mantiene un *handoff* listo para copiar/pegar.
- **Decisión tomada**: Establecer como estándar del repositorio mantener sincronizados:
  1. `docs/DECISIONS.md` (log de decisiones),
  2. `docs/ARCHITECTURE.md` (arquitectura actual y contratos),
  3. `docs/HANDOFF.md` (prompt de continuidad entre modelos/sesiones),
  4. `docs/rust-notes/` (apuntes didácticos basados en el código real de `corvus`).
- **Impacto arquitectónico**: La documentación forma parte explícita de cada hito (*Definition of Done*), no es un anexo opcional.

---

### D-06: Daemon `corvusd` 100% Rust + Fase 1 CLI/TUI (`ratatui`) -> Fase 2 App Desktop 100% Rust
- **Contexto**: Los agentes autónomos necesitan procesos persistentes en segundo plano (mantener sesiones, sandbox, proxy, event log, checkpoints, grafos), independientemente de si la interfaz está abierta o cerrada.
- **Opciones y pros/contras evaluados**:
  - *Monolito CLI sin daemon*: Impide tareas en segundo plano, monitoreo continuo o reconexión de interfaces sin matar los procesos hijos.
  - *App web/Electron como backend UI*: Rompe D-01 (100% Rust puro) y añade consumo elevado de RAM y superficie de ataque web innecesaria.
  - *Arquitectura cliente-servidor local (`corvusd` + `corvus` CLI/TUI, y en Fase 2 UI Desktop Rust)*: Desacopla el motor de ejecución de la presentación.
- **Decisión tomada**: Separar un daemon persistente **`corvusd`** (`crates/corvus-daemon`) y un cliente **`corvus`** (`crates/corvus-cli`) con CLI + TUI en **`ratatui`** (`0.29`) y `crossterm` (`0.28`) para la Fase 1, dejando preparado el protocolo IPC para una futura app de escritorio 100% Rust en Fase 2.
- **Impacto arquitectónico**: Contrato IPC explícito (`IpcRequest`, `IpcResponse`, `IpcPayload`, `HealthStatus`) en [`crates/corvus-core/src/ipc.rs`](../crates/corvus-core/src/ipc.rs) sobre Unix Domain Socket.

---

### D-07: Linux-first con `traits` portables
- **Contexto**: La seguridad real del sandbox y el IPC local dependen de primitivas del sistema operativo (en Linux: `bwrap`, namespaces, Landlock, `seccomp`, `SO_PEERCRED`). Intentar abstraer el mínimo común denominador de todos los SO desde el día 1 degradaría la seguridad o retrasaría meses el Hito 1.
- **Opciones y pros/contras evaluados**:
  - *Multiplataforma inmediata con sandbox débil o simulado*: Falsa sensación de seguridad.
  - *Acoplamiento total a Linux en todo el código*: Impediría portar `corvus` a macOS/Windows más adelante.
  - *Linux-first tras `traits` portables*: Máxima seguridad real en Linux desde el Hito 1, aislando las llamadas de sistema detrás de interfaces Rust limpias.
- **Decisión tomada**: Desarrollar **Linux-first** con implementación real sobre primitivas del kernel Linux, encapsulada detrás de `traits` portables en `corvus-core`.
- **Impacto arquitectónico**: `SandboxProvider` en [`traits.rs`](../crates/corvus-core/src/traits.rs) y aislamiento de `libc` dentro de los puntos mínimos necesarios (`default_runtime_dir()` en [`ipc.rs`](../crates/corvus-core/src/ipc.rs), autenticación socket en `corvus-daemon`, y `corvus-sandbox`).

---

### D-08: Motor Híbrido Dual (Runtime propio Rust primero + Adaptador BYOA vía MCP/PTY)
- **Contexto**: Existen herramientas externas y agentes CLI populares (*Bring Your Own Agent*), pero depender exclusivamente de ellos nos ataría a sus limitaciones de contexto, seguridad y modelo. Por otro lado, cerrarse por completo a BYOA impediría orquestar agentes externos cuando aporten valor.
- **Opciones y pros/contras evaluados**:
  - *Solo envolver agentes CLI externos (PTY wrapper puro)*: Sin control fino del loop, tokens ni compilación de contexto para modelos locales pequeños.
  - *Solo runtime propio cerrado*: Impide integrar herramientas o agentes especializados de terceros.
  - *Motor Híbrido Dual*: Runtime nativo Rust como ciudadano de primera clase desde Hito 1, más un trait unificado para conectar adaptadores BYOA (MCP/PTY) en Hito 3.
- **Decisión tomada**: Construir primero el **Runtime propio en Rust** (`corvus-llm` + `corvus-sandbox` + `corvus-daemon`) y modelar desde el inicio el contrato común `AgentBackend` para añadir adaptadores BYOA vía MCP/PTY posteriormente.
- **Impacto arquitectónico**: Trait `AgentBackend` (`run(&self, req: AgentRunRequest) -> Result<AgentRunResult>`) ya preparado en [`crates/corvus-core/src/traits.rs`](../crates/corvus-core/src/traits.rs).

---

### D-09: Estructura Única + Compilador de Contexto por Perfiles de Capacidad
- **Contexto**: Un modelo local cuantizado como `gemma4:e4b-it-qat` (perfil `LocalCompact`) no tolera 50 definiciones de herramientas JSON ni historiales de 64K tokens sin degradar gravemente su precisión, mientras que un modelo `Frontier` sí aprovecha ventanas grandes y tool calling nativo complejo.
- **Opciones y pros/contras evaluados**:
  - *Enviar el mismo prompt gigante a todos los modelos*: Falla o alucina en modelos 4B–14B locales.
  - *Mantener lógicas de agente separadas por tamaño de modelo*: Rompe D-03.
  - *Compilador de Contexto (`ContextCompiler`)*: Transforma una petición estándar en una `CompiledLlmRequest` ajustada al `CapabilityProfile`.
- **Decisión tomada**: Adoptar una estructura única compilada dinámicamente según 3 perfiles en `CapabilityProfile`:
  - `LocalCompact` (`8192` tokens efectivos, máx. `5` herramientas expuestas, `prefer_native_tool_calling: false`, `summary_only_memory: true`).
  - `LocalMedium` (`16_384` tokens efectivos, máx. `12` herramientas, `prefer_native_tool_calling: true`, `summary_only_memory: true`).
  - `Frontier` (`65_536` tokens efectivos, máx. `64` herramientas, `prefer_native_tool_calling: true`, `summary_only_memory: false`).
- **Impacto arquitectónico**: Implementado en `CapabilityProfile`, `ProfileCapabilities` ([`types.rs`](../crates/corvus-core/src/types.rs)) y `ToolDefinition.essential` + `CompiledLlmRequest` ([`traits.rs`](../crates/corvus-core/src/traits.rs)). Verificado en pruebas unitarias de [`lib.rs`](../crates/corvus-core/src/lib.rs).

---

### D-10: Context Graph Temporal SQLite + `petgraph`/PPR + 4 vistas `Jev-Mem` + A-MEM + Obsidian
- **Contexto**: Se necesita un diseño concreto para la memoria de largo plazo del Hito 2 que combine rapidez en Rust embebido, baja complejidad operativa (cero servidores externos de bases de datos vectoriales/grafos) y alta precisión temporal/causal.
- **Opciones y pros/contras evaluados**:
  - *Servicios externos (Neo4j + Qdrant)*: Violan la filosofía local ligera y complican instalación y backups.
  - *SQLite puro sin grafo en memoria*: Difícil realizar recorridos tipo *Personalized PageRank* (PPR) multi-salto eficientemente.
  - *SQLite embebido (`rusqlite`) + `petgraph` en memoria + 4 vistas + evolución A-MEM + proyección Markdown*: 100% local, transaccional y auditable.
- **Decisión tomada**: Implementar el Context Graph Temporal (Hito 2) sobre **SQLite + `petgraph`/PPR** con las **4 vistas `Jev-Mem`** (`Semantic`, `Temporal`, `Causal`, `Entity`), evolución de enlaces estilo **A-MEM** (consolidación/actualización de nodos y caducidad temporal) y **proyección bidireccional en Markdown estilo Obsidian**.
- **Impacto arquitectónico**: `rusqlite` ya forma parte del workspace en [`Cargo.toml`](../Cargo.toml), y `GraphView`, `MemoryNodeSummary` (`valid_from`, `valid_to`), `MemoryQuery` y `MemoryGraph` ya existen en [`traits.rs`](../crates/corvus-core/src/traits.rs).

---

### D-11: Plano System-One 100% local y offline entrenable
- **Contexto**: Muchas micro-decisiones del orquestador (clasificar riesgo, elegir si pedir confirmación, enrutar a perfil compacto o modelo superior, seleccionar vista de memoria) no deberían depender de llamadas lentas y costosas a un LLM generativo ni enviar telemetría a la nube.
- **Opciones y pros/contras evaluados**:
  - *Usar el LLM principal para cada decisión de control*: Lento, caro en tokens e impredecible por generación libre de texto.
  - *Heurísticas estáticas rígidas*: No aprenden de las preferencias del usuario.
  - *Plano System-One local y offline entrenable*: Clasificación/decisión rápida con salidas calibradas y tipadas entrenada con el feedback del usuario.
- **Decisión tomada**: Crear el **Plano System-One** 100% local y offline, que responde únicamente selecciones estructuradas y calibradas (sin generación libre de texto).
- **Impacto arquitectónico**: Contrato `DecisionPlane`, `TypedDecisionQuery` y `CalibratedChoice` (`choice_index`, `choice`, `confidence`) ya definidos en [`crates/corvus-core/src/traits.rs`](../crates/corvus-core/src/traits.rs) para su implementación en el Hito 2.

---

### D-12: 2 Capas de aislamiento multi-proyecto (Grafo Global + Grafos por Proyecto con Promoción Sanitizada)
- **Contexto**: El aprendizaje multi-proyecto (D-04) crea el riesgo de que detalles confidenciales, rutas internas, nombres de clientes o fragmentos de código propietario de un proyecto A se filtren al proyecto B.
- **Opciones y pros/contras evaluados**:
  - *Un único grafo compartido*: Riesgo grave de contaminación cruzada y fuga de confidencialidad.
  - *Grafos totalmente incomunicados*: Impide aprovechar aprendizajes generales (p. ej. patrones de Rust o convenciones del usuario).
  - *Arquitectura de 2 capas con promoción sanitizada*: Cada proyecto tiene su grafo aislado y solo patrones abstractos y sanitizados pueden promoverse al grafo global.
- **Decisión tomada**: Separar la memoria en **2 capas estrictas**: `MemoryScope::Project(ProjectId)` (aislado por proyecto) y `MemoryScope::Global` (solo conocimiento abstracto tras sanitización y validación).
- **Impacto arquitectónico**: `ProjectId` en [`types.rs`](../crates/corvus-core/src/types.rs) y `MemoryScope` + `MemoryQuery.include_global` en [`traits.rs`](../crates/corvus-core/src/traits.rs).

---

### D-13: Autonomía escalonada por riesgo (Inbox con 1 tecla entrena System-One)
- **Contexto**: Ni la autonomía ciega (peligrosa) ni pedir confirmación para cada `ls` o `cargo check` (agotadora) ofrecen buena experiencia. Además, las aprobaciones/rechazos humanos son la mejor señal de entrenamiento para System-One (D-11).
- **Opciones y pros/contras evaluados**:
  - *Modo YOLO permanente*: Inaceptable ante comandos destructivos o acceso a red.
  - *Confirmación bloqueante para absolutamente todo*: Frustra el flujo asíncrono de múltiples agentes.
  - *Autonomía escalonada + Inbox de 1 tecla*: Acciones seguras se ejecutan autónomamente; acciones sensibles/ambiguas llegan al Inbox donde aprobar/rechazar con 1 tecla ejecuta y entrena al modelo local de decisión.
- **Decisión tomada**: Implementar niveles de autonomía según riesgo de la acción y un **Inbox interactivo en TUI** (`ratatui`) donde responder con 1 tecla desbloquea la tarea y genera ejemplos de entrenamiento para System-One (Hito 2).
- **Impacto arquitectónico**: Base en `AgentEvent::ToolCallBlocked`, `AgentEvent::ToolCallRequested` ([`types.rs`](../crates/corvus-core/src/types.rs)) y el contrato `DecisionPlane` ([`traits.rs`](../crates/corvus-core/src/traits.rs)).

---

### D-14: Sandbox nativo Linux (`bwrap` + Landlock + seccomp) + Proxy allowlist + Agentes *Secretless* (`zeroize`)
- **Contexto**: Un agente de código puede cometer errores, sufrir *prompt injection* al leer código/dependencias o intentar comandos peligrosos. Los secretos nunca deben entrar en el contexto del LLM ni en variables de entorno visibles dentro del proceso aislado.
- **Opciones y pros/contras evaluados**:
  - *Confiar únicamente en restricciones del prompt*: Trivialmente eludible.
  - *Contenedores Docker pesados por cada comando*: Latencia alta y dependencia obligatoria del daemon Docker.
  - *Sandbox nativo Linux ligero (`bwrap`/namespaces + defensa en profundidad Landlock/`seccomp`) + Proxy HTTP allowlist + Bóveda Secretless con `zeroize`*: Aislamiento rápido por comando sobre el worktree, red bloqueada por defecto (`DenyAll`), sin montaje del `.git` padre y secretos inyectados solo en tránsito por el proxy.
- **Decisión tomada**: Blindar cada ejecución de herramienta mediante:
  1. Sandbox nativo Linux (`bwrap`/namespaces en Hito 1, endurecimiento Landlock/`seccomp` progresivo), sin acceso al `.git` del repo padre.
  2. Política de red `NetworkPolicy::DenyAll` (`--unshare-net`) por defecto o `NetworkPolicy::Allowlist(hosts)` vía proxy local controlado por el host.
  3. Agentes **Secretless**: el agente solo ve placeholders (`SecretMetadata.placeholder`), el proxy verifica `allowed_hosts` y sustituye el secreto real solo en la petición permitida, y la bóveda borra secretos de RAM con `zeroize`.
- **Impacto arquitectónico**: `NetworkPolicy`, `ResourceLimits`, `SandboxPolicy`, `ProjectPolicy`, `SecretMetadata` en [`types.rs`](../crates/corvus-core/src/types.rs), `SandboxProvider` en [`traits.rs`](../crates/corvus-core/src/traits.rs), e implementación en `corvus-sandbox` (`zeroize.workspace = true`).

---

### D-15: Skills Zero-Trust en 2 niveles (`skill.toml`, SHA-256, cuarentena/escáner anti-injection, WASM `wasmtime`/Sandbox)
- **Contexto**: Descargar o generar skills reutilizables (D-04) introduce el riesgo clásico de cadena de suministro: código malicioso, alteración silenciosa o instrucciones ocultas de *prompt injection*.
- **Opciones y pros/contras evaluados**:
  - *Cargar scripts externos directamente al PATH*: Vulnerabilidad crítica inmediata.
  - *Solo revisión manual sin manifiesto ni verificación criptográfica*: Propenso a errores humanos y *tampering*.
  - *Modelo Zero-Trust en 2 niveles*: Manifiesto declarativo + integridad + cuarentena/análisis previo antes de activar, y ejecución confinada en WASM (`wasmtime`) o sandbox estricto.
- **Decisión tomada**: Diseñar para el Hito 3 un sistema de skills en **2 niveles de confianza**:
  1. **Admisión**: manifiesto `skill.toml`, verificación de digest **SHA-256**, estado inicial en **cuarentena** (`SkillStatus::Quarantined`) y escáner anti-injection antes de pasar a `Active`.
  2. **Ejecución**: aislamiento en runtime **WASM (`wasmtime`)** para lógica pura portable o sandbox Linux con capacidades mínimas declaradas.
- **Impacto arquitectónico**: `SkillStatus` (`Quarantined`, `Active`, `Rejected`, `Superseded`), `SkillDescriptor` (`name`, `version`, `sha256`, `status`, `source_url`) y `SkillRegistry` ya reservados en [`crates/corvus-core/src/traits.rs`](../crates/corvus-core/src/traits.rs).

---

### D-16: Orquestador basado en eventos (Interactivo + Fan-Out + DAG) + Checkpoints Git Sombra + Circuit Breakers
- **Contexto**: Los flujos agénticos fallan en bucle infinito, corrompen archivos tras varios intentos o requieren coordinar subtareas paralelas (fan-out / DAG) sin ensuciar la historia de `git log` del usuario ni perder trazabilidad.
- **Opciones y pros/contras evaluados**:
  - *Bucle imperativo ad-hoc haciendo `git commit` temporales en la rama*: Ensucia el historial Git del proyecto y dificulta auditar por qué falló un agente.
  - *Orquestador orientado a eventos + Checkpoints sombra + Circuit Breakers*: Cada paso emite eventos inmutables persistibles, los snapshots viven en refs Git sombra (sin tocar `git log` visible) y existen topes duros automáticos.
- **Decisión tomada**: Construir un orquestador basado en **Event Log** (empezando por modo interactivo en Hito 1 y escalando a Fan-Out y DAG con `TaskId` en Hito 4), respaldado por:
  - **Git Worktrees** dedicados (`WorktreeInfo`) + **Checkpoints Git Sombra** (`CheckpointId`, `CheckpointInfo` con `tree_hash`, `commit_hash`, `ref_name`) para rollback instantáneo.
  - **Circuit Breakers** (`CircuitBreakerConfig`: `max_iterations`, `max_total_tokens`, `max_wall_time_secs`, `max_repeated_errors`).
- **Impacto arquitectónico**: `TaskId`, `WorktreeInfo`, `CheckpointInfo`, `CircuitBreakerConfig`, `AgentEventEnvelope`, `AgentEvent` ([`types.rs`](../crates/corvus-core/src/types.rs)) y errores `CorvusError::CircuitBreakerTripped` ([`error.rs`](../crates/corvus-core/src/error.rs)).

---

### D-17: Hoja de Ruta por Vertical Slices (Hito 1 -> Hito 4)
- **Contexto**: Intentar construir a la vez grafo temporal, System-One, WASM, BYOA, DAG multi-agente y UI Desktop impediría tener un sistema usable y testeable durante meses.
- **Opciones y pros/contras evaluados**:
  - *Construcción horizontal capa por capa*: Ninguna funcionalidad funciona de extremo a extremo hasta el final del proyecto.
  - *Vertical Slices incrementales*: Cada hito entrega un sistema completo, compilable, testeable y útil desde el primer momento.
- **Decisión tomada**: Estructurar el desarrollo en **4 Hitos (Vertical Slices)**:
  - **Hito 1 (Base segura ejecutable)**: Workspace Rust, contratos `corvus-core`, worktrees + checkpoints sombra (`corvus-git`), sandbox `bwrap` + proxy allowlist + bóveda `zeroize` (`corvus-sandbox`), compilador de contexto + Ollama `gemma4:e4b-it-qat` + runtime nativo (`corvus-llm`), daemon `corvusd` con SQLite/IPC (`corvus-daemon`) y cliente CLI/TUI `corvus` (`corvus-cli`), más documentación inicial en `docs/`.
  - **Hito 2 (Memoria + Decisión local + Inbox)**: Context Graph Temporal SQLite + `petgraph`/PPR (`MemoryGraph`), 4 vistas `Jev-Mem`, evolución A-MEM, proyección Obsidian, aislamiento 2 capas (`MemoryScope`), Plano System-One (`DecisionPlane`) y entrenamiento por 1 tecla desde el Inbox TUI.
  - **Hito 3 (Extensibilidad y BYOA)**: Sistema Zero-Trust de skills (`SkillRegistry`, `skill.toml`, SHA-256, cuarentena, `wasmtime`) y adaptadores BYOA vía MCP/PTY bajo `AgentBackend`.
  - **Hito 4 (Orquestación avanzada y Fase 2 UI)**: Fan-Out / DAG multi-agente sobre el bus de eventos y evolución hacia la App Desktop 100% Rust.
- **Impacto arquitectónico**: Los traits de Hito 2 y Hito 3 ya viven en `corvus-core::traits` para evitar refactorizaciones disruptivas entre hitos.

---

### D-18: Nombre `corvus` (`corvus`, `corvusd`)
- **Contexto**: Se requería un nombre breve, distintivo, fácil de teclear en terminal y coherente entre crates, binarios y rutas de runtime.
- **Opciones y pros/contras evaluados**:
  - *Nombres genéricos (`agent-rs`, `local-orch`)*: Poco memorables y propensos a colisiones.
  - *`corvus`*: Corto, evocador (inteligencia/memoria de córvidos) y limpio en convenciones UNIX (`corvus` cliente, `corvusd` daemon).
- **Decisión tomada**: Nombrar el proyecto **`corvus`**, con binario de usuario **`corvus`** (`crates/corvus-cli`) y daemon **`corvusd`** (`crates/corvus-daemon`).
- **Impacto arquitectónico**: Reflejado en todos los nombres de crates (`corvus-*`), rutas en [`ipc.rs`](../crates/corvus-core/src/ipc.rs) (`corvusd.sock`, `corvusd.db`), archivo de política `.corvus-policy.toml` (`ProjectPolicy`) y `.gitignore` (`.corvus-runtime/`, `.corvus-worktrees/`).

---

### D-19: Privado por ahora (`publish = false`)
- **Contexto**: El proyecto se encuentra en fase fundacional y experimental; publicar accidentalmente crates en `crates.io` o exponer paquetes prematuramente no aporta valor en esta etapa.
- **Opciones y pros/contras evaluados**:
  - *Dejar publicación habilitada por defecto en `Cargo.toml`*: Riesgo de `cargo publish` accidental y exigencia innecesaria de metadatos de registro público.
  - *`publish = false` explícito en cada crate*: Protección estricta y foco total en la arquitectura interna.
- **Decisión tomada**: Marcar **`publish = false`** en todos los manifiestos de paquete del workspace (`crates/*/Cargo.toml`).
- **Impacto arquitectónico**: Verificable en los 6 archivos `crates/*/Cargo.toml` (`corvus-core`, `corvus-git`, `corvus-sandbox`, `corvus-llm`, `corvus-daemon`, `corvus-cli`).

---

## Registro de verificación de hitos

- **Hito 1 / v0.1 (Fase 1 CLI + TUI):** Completado y verificado el 2026-11-22:
  - `cargo fmt --all --check`: OK (`0` diferencias).
  - `cargo clippy --workspace --all-targets -- -D warnings`: OK (`0` advertencias).
  - `cargo test --workspace`: **57/57 tests aprobados** (`corvus-core`: 3, `corvus-git`: 7, `corvus-sandbox`: 13, `corvus-llm`: 12, `corvus-daemon`: 9, `corvus-cli`: 13).
  - Smoke test E2E real sobre binarios compilados (`corvusd` + `corvus`): `corvus doctor` **5/5** (Linux 7.0.0, `git` 2.53.0, `bwrap` 0.11.1, Ollama `gemma4:e4b-it-qat`, `corvusd` activo), flujo completo `vault set/list` -> `session create` -> `session prompt` contra `gemma4:e4b-it-qat` (2 iteraciones, 889 tokens, `0002-pre-write_file`) -> `session diff` -> `session rollback 0001-init` -> `session close` -> `daemon stop`.

- **Hito 2 / v0.2 (Context Graph Temporal + System-One Local + Inbox TUI):** Completado y verificado el 2026-11-22:
  - Workspace ampliado a 8 crates con [`crates/corvus-graph/`](../crates/corvus-graph/Cargo.toml) y [`crates/corvus-system1/`](../crates/corvus-system1/Cargo.toml) (100% offline).
  - `cargo fmt --all --check`: OK (`0` diferencias).
  - `cargo clippy --workspace --all-targets -- -D warnings`: OK (`0` advertencias).
  - `cargo test --workspace`: **88/88 tests aprobados** (`corvus-core`: 5, `corvus-git`: 7, `corvus-sandbox`: 13, `corvus-llm`: 12, `corvus-graph`: 11, `corvus-system1`: 8, `corvus-daemon`: 12, `corvus-cli`: 20).
  - Smoke test E2E real sobre binarios compilados (`corvusd --vault` + `corvus`): `memory add` -> `memory sync` (bóveda Markdown Obsidian) -> edición manual en `.md` y re-importación (`1` actualización importada) -> `memory correct` (invalidación temporal `1` activo / `1` invalidado) -> `memory query` -> sesión real con `gemma4:e4b-it-qat` (`MemoryRetrieved`, `MemoryRecorded`, `InboxProposalCreated`) -> `inbox approve` (promoción sanitizada a `Global` + entrenamiento local de `System-One` a `v1`, `accuracy = 100.0%`, `brier = 0.000`) -> `system1 status/train` (`v2`) -> limpieza y apagado.

---

### D-20: Runtime WASM puro (`wasmtime`) sin WASI ni *imports* + *fuel metering* y `StoreLimits`
- **Contexto**: Al ejecutar código de skills descargadas o generadas (D-15), exponer WASI completo o permitir *imports* hacia el sistema operativo ampliaría la superficie de ataque innecesariamente y complicaría el determinismo en compilación.
- **Decisión tomada**: Compilar `wasmtime` (`51`) con features mínimos (`cranelift`, `runtime`, `std`), **prohibir todo *import* del host** (`module.imports().next().is_some()` devuelve `PolicyDenied`), exigir `consume_fuel(true)` (`max_fuel`) para abortar bucles infinitos, aplicar `StoreLimits` de memoria/instancias/tablas y ofrecer una ABI mínima dual (`memory`+`alloc`+`run(i32,i32)->i64` UTF-8 y fallback `run(i32)->i32`).
- **Impacto arquitectónico**: Implementado en [`crates/corvus-skills/src/wasm_runner.rs`](../crates/corvus-skills/src/wasm_runner.rs) y testeado con módulos WAT reales (transformación UTF-8, `fuel` agotado en bucle infinito y límite de `memory.grow`).

### D-21: Servidor MCP JSON-RPC 2.0 unificado (`corvus mcp stdio`) + BYOA sobre PTY y `bwrap`
- **Contexto**: Los agentes CLI externos (Claude Code, Codex, Gemini CLI, OpenCode) requieren un terminal interactivo (PTY) para emitir salida limpia y acceder al contexto compartido sin romper el aislamiento del sandbox ni exponer la base de datos SQLite directamente.
- **Decisión tomada**: Exponer un servidor MCP JSON-RPC 2.0 (`protocolVersion: "2024-11-05"`) dentro de `corvusd` servido por IPC y adaptado a clientes MCP estándar mediante `corvus mcp stdio` (trazas exclusivamente en `stderr`). Para ejecutar agentes BYOA, reutilizar `corvus_sandbox::build_bwrap_argv` con `validate_extra_ro_bind` (permite toolchains/binarios explícitos tipo `~/.local/bin` rechazando `.git`, `.ssh`, `.gnupg`, `.aws`, `/etc/shadow`, `/home/<user>` raíz) dentro de un PTY `portable-pty`, soltando `pair.slave` inmediatamente tras `spawn_command` para evitar bloqueos de `EOF`.
- **Impacto arquitectónico**: [`crates/corvus-sandbox/src/linux.rs`](../crates/corvus-sandbox/src/linux.rs) expone `build_bwrap_argv`; [`crates/corvus-orchestrator/src/{byoa.rs,mcp.rs}`](../crates/corvus-orchestrator/src/mcp.rs) y [`crates/corvus-cli/src/main.rs`](../crates/corvus-cli/src/main.rs) conectan ambos flujos bajo `corvusd`.

### D-22: Fan-Out híbrido (worktrees secuenciales + agentes paralelos) + DAG TOML + Diff Annotations
- **Contexto**: Al lanzar múltiples worktrees en paralelo desde `tokio::task::JoinSet`, comandos simultáneos `git worktree add`/`remove` compiten por ficheros `.lock` dentro del `.git` padre. Asimismo, se necesitaban flujos reproducibles encadenados y revisión de código en lote.
- **Decisión tomada**: En `FanOutRunner`, crear y limpiar los Git worktrees de manera secuencial sobre el `.git` padre, manteniendo la ejecución paralela de los agentes, verificación en sandbox y cálculo de `diff` dentro del `JoinSet`. Modelar pipelines reproducibles en TOML validados por `petgraph::algo::toposort` (con shadow checkpoints por paso e interpolación `{{prev.<step_id>.output}}`) y persistir anotaciones en línea (`diff_annotations`) en SQLite para enviar revisiones agrupadas.
- **Impacto arquitectónico**: Implementado en [`crates/corvus-orchestrator/src/{fanout.rs,dag.rs,annotations.rs}`](../crates/corvus-orchestrator/src/lib.rs) y [`crates/corvus-daemon/src/storage.rs`](../crates/corvus-daemon/src/storage.rs).

---

- **Hito 3 / v0.3 (Flota, Skills Zero-Trust WASM y BYOA/MCP):** Completado y verificado el 2026-11-22:
  - Workspace ampliado a 10 crates con [`crates/corvus-skills/`](../crates/corvus-skills/Cargo.toml) y [`crates/corvus-orchestrator/`](../crates/corvus-orchestrator/Cargo.toml).
  - `cargo fmt --all --check`: OK (`0` diferencias).
  - `cargo clippy --workspace --all-targets -- -D warnings`: OK (`0` advertencias).
  - `cargo test --workspace`: **123/123 tests aprobados** (`corvus-core`: 6, `corvus-git`: 7, `corvus-sandbox`: 14, `corvus-llm`: 12, `corvus-graph`: 11, `corvus-system1`: 8, `corvus-skills`: 9, `corvus-orchestrator`: 9, `corvus-daemon`: 17, `corvus-cli`: 30).
  - `cargo build --workspace`: OK.
  - Smoke test E2E real con `set -euo pipefail` sobre `corvusd` + `corvus` + `bwrap` + `wasmtime` + `gemma4:e4b-it-qat`: rechazo de skill con prompt injection/Unicode oculto (`UNICODE_HIDDEN_BIDI` U+200B + `PROMPT_INJECTION`, riesgo `100`), ciclo completo de skill WASM real `double-num` (`install` -> `inbox approve` -> `System-One v1` -> `Active` -> `skill run --input 21` = `42`, `fuel=4`, `6 ms`), auto-generación `skill draft` desde grafo en cuarentena, servidor `corvus mcp stdio` (`initialize`, notificación silenciosa `notifications/initialized`, `tools/list` 6 tools, `tools/call` de skills y memoria), `byoa run` sobre PTY+`bwrap` (`BYOA_PTY_OK`, `exit=0`), pipeline `dag run` con interpolación `from=step1_ok` y shadow checkpoints `0002-dag-s1`/`0003-dag-s2`, `diff annotate`/`annotations`/`review` marcando `[RESUELTA]` la anotación, y `fanout run` paralelo con `gemma4:e4b-it-qat` (2 candidatos `OK`, `417 tok`, `--verify /bin/sh --verify-arg -c --verify-arg "test -f README.md"` con `verify=0`, `score=2000`, ganador `c1` y `--cleanup` limpiando los worktrees temporales).

---

### D-23: App Desktop Nativa 100% Rust con `eframe 0.37` / `egui 0.37` (`glow`) sobre IPC Unix
- **Contexto**: Cumplir la Fase 2 de D-06 sin introducir Node, Electron, WebViews ni dependencias C con `pkg-config` faltantes en entornos Linux minimalistas, reutilizando exactamente el protocolo IPC sobre Unix Socket con `corvusd`.
- **Decisión tomada**: Construir [`crates/corvus-desktop/`](../crates/corvus-desktop/Cargo.toml) usando `eframe 0.37` / `egui 0.37` con features mínimos (`glow`, `default_fonts`, `x11`, `wayland`), aislando el runtime Tokio en `DesktopBridge` (hilo `"corvus-desktop-ipc"` + canales + `Context::request_repaint()`) y verificando las 7 pestañas y atajos `A`/`X` con tests *headless* mediante `egui::Context::run_ui` (`drop_without_applying_deltas()`).
- **Impacto arquitectónico**: Compila binarios nativos ligeros (`corvus-desktop`), lanzables también vía `corvus desktop`, sin tocar ni duplicar lógica del daemon.

### D-24: Design Mode CDP *loopback-first* y Conectores GitHub/Linear *secretless* vía `EgressProxy`
- **Contexto**: Inspeccionar el DOM/CSS de vistas previas locales sin exponer puertos CDP remotos por error, e integrar GitHub/Linear respetando estrictamente la arquitectura *secretless* (D-14) para que ningún token real llegue al LLM ni a salidas CLI/IPC.
- **Decisión tomada**: En [`crates/corvus-integrations/`](../crates/corvus-integrations/Cargo.toml), `CdpClient` exige hosts *loopback* (`127.0.0.1`, `localhost`, `::1`) salvo autorización explícita y maneja WebSocket CDP JSON-RPC ignorando eventos asíncronos sin `id`. `GitHubConnector` y `LinearConnector` validan el host en `SecretVault`, levantan `EgressProxy` por petición enviando solo placeholders `CORVUS_SECRET_*` y sanean cualquier aparición residual antes de devolver resultados o errores.
- **Impacto arquitectónico**: Añade `corvus design targets|inspect` y `corvus connector list|fetch|comment` manteniendo intacto el perímetro *secretless*.

### D-25: Acceso remoto y alertas móviles E2EE *opt-in* (`X25519` + `HKDF-SHA256` + `ChaCha20-Poly1305`)
- **Contexto**: Permitir notificaciones de propuestas Inbox y aprobaciones remotas sin abrir endpoints sin autenticar ni exponer secretos locales en tránsito o reposo.
- **Decisión tomada**: En [`crates/corvus-remote/`](../crates/corvus-remote/Cargo.toml), `RemoteManager` persiste identidad `X25519` (`ZeroizeOnDrop`) en SQLite WAL `0o600` (`remote.db`), genera códigos de emparejamiento CSPRNG de un solo uso con TTL bajo `TransactionBehavior::Immediate`, deriva claves de sesión con `HKDF-SHA256`, cifra sobres con `ChaCha20-Poly1305` ligando `device_id` y `seq` en AAD, exige avance monótono `seq > last_seq` tras autenticar AEAD y solo arranca `RemoteGateway` (`POST /v1/e2ee/command`) cuando se indica `--remote-bind`.
- **Impacto arquitectónico**: `corvusd` registra automáticamente alertas sanitizadas al crear propuestas en Inbox (`run_prompt_on_session`, `propose_skill_record`, `handle_memory_correct`) y audita decisiones remotas mediante `AgentEvent::RemoteInboxDecided`.

---

- **Hito 4 / v0.4 (Desktop Nativa Rust, Design Mode CDP, Conectores Secretless y Remoto E2EE):** Completado y verificado el 2026-11-22:
  - Workspace ampliado a **13 crates** con [`crates/corvus-integrations/`](../crates/corvus-integrations/Cargo.toml), [`crates/corvus-remote/`](../crates/corvus-remote/Cargo.toml) y [`crates/corvus-desktop/`](../crates/corvus-desktop/Cargo.toml), además del cuaderno [`04-desktop-egui-cdp-conectores-e2ee.md`](./rust-notes/04-desktop-egui-cdp-conectores-e2ee.md).
  - `cargo fmt --all --check`: OK (`0` diferencias).
  - `cargo clippy --workspace --all-targets -- -D warnings`: OK (`0` advertencias en los 13 crates).
  - `cargo test --workspace`: **156/156 tests aprobados** (`corvus-core`: 7, `corvus-git`: 7, `corvus-sandbox`: 14, `corvus-llm`: 12, `corvus-graph`: 11, `corvus-system1`: 8, `corvus-skills`: 9, `corvus-orchestrator`: 9, `corvus-integrations`: 8, `corvus-remote`: 8, `corvus-desktop`: 8, `corvus-daemon`: 21, `corvus-cli`: 34).
  - `cargo build --workspace`: OK (`corvus`, `corvusd`, `corvus-desktop`).
  - Smoke test E2E real sobre binarios compilados (`corvus-desktop`, `corvusd --remote-bind`, `corvus`): `corvus-desktop --help` válido (`--socket`, `--model`), `corvus design targets` + `design inspect --selector "#hero"` sobre HTTP `/json/list` + WebSocket CDP real, `vault set GITHUB_TOKEN` + `corvus connector list|fetch|comment` pasando por `EgressProxy` (`3/3 auth_ok: true` en mock GitHub y cero fugas de secreto ni placeholder en CLI), alerta automática de Inbox tras `memory add` + `memory correct`, `remote status|pair-start|pair-complete|devices|alerts|revoke`, verificación HTTP `403` ante sobre no autenticado en `RemoteGateway` y apagado limpio con `corvus daemon stop`.

---

### D-26: Sistema de Diseño Bohemian (6 tonalidades) y Logo Artesanal Corvus
- **Contexto**: Tras consolidar la app ejecutable `corvus-desktop` (GTK3/WebKit2GTK + PWA + `--native` `egui`), la estética inicial heredada de acentos azul neón (`#38bdf8` / `#090c14`) resultaba fría en sesiones largas de revisión y carecía de un sistema de diseño unificado entre el runtime nativo Rust (`theme.rs`), `studio_ui.html` y el fork paralelo `corvus-orca` (Tailwind v4). Además, el logotipo SVG requería una identidad artesanal propia que mantuviera legibilidad tanto en `16×16` como en `1024×1024` y en modos claro/oscuro sin inversiones de color destructivas.
- **Opciones y pros/contras evaluados**:
  - *Mantener dos paletas independientes en Rust (`egui`) y CSS/Tailwind*: Derivaría rápidamente en inconsistencias de contraste y nombres de tema incompatibles en `desktop.toml`.
  - *Introducir tokens Bohemian nuevos rompiendo nombres antiguos en `desktop.toml`*: Rompería configuraciones existentes (`OrcaDark`, `PaperLight`, etc.) al actualizar.
  - *Especificación única [`DESIGN.md`](../DESIGN.md) + 6 tonalidades Bohemian con alias `serde` + emblema SVG autocontenido*: Garantiza paridad cromática, compatibilidad hacia atrás y cumplimiento WCAG AA verificable.
- **Decisión tomada**: Adoptar el **Sistema de Diseño Bohemian** documentado en [`DESIGN.md`](../DESIGN.md) y materializado en:
  1. **6 tonalidades calibradas** (`ThemePreset` en [`crates/corvus-desktop/src/theme.rs`](../crates/corvus-desktop/src/theme.rs)): 3 oscuras (`BohemianEspresso` por defecto, `BohemianTerracottaDusk`, `BohemianVelvetIndigo`, con brillo percibido de `bg_canvas` `< 60.0`: `19.15`, `22.65`, `21.55`) y 3 claras (`BohemianParchment`, `BohemianSageStudio`, `BohemianOchreSun`, con brillo percibido `> 200.0`: `240.50`, `238.89`, `235.44`).
  2. **Retrocompatibilidad con configuraciones previas**: alias `#[serde(alias = ...)]` en `ThemePreset` (`OrcaDark` → `BohemianEspresso`, `OrcaMidnight` → `BohemianTerracottaDusk`, `CarbonMono`/`NordicFrost` → `BohemianVelvetIndigo`, `PaperLight` → `BohemianParchment`, `WarmSand` → `BohemianOchreSun`) y normalización equivalente en `studio_ui.html`.
  3. **Tipografía editorial y geometría cálida**: adición de `UiFontPreset::LiberationSerif` y `DejaVuSerif` para cabeceras editoriales `--font-display`, escala base `ui_font_size = 14.5` / `code_font_size = 13.5`, radios orgánicos (`CornerRadius::same(10)` en tarjetas/ventanas/botones y `12` en píldoras; `6px`/`10px`/`14px`/`999px` en CSS/Tailwind) y flujos conversacionales planos `.chat-turn`.
  4. **Guardrails WCAG AA**: `contrasting_fg` en `theme.rs` ajusta el umbral de luminancia a `> 130.0` para emplear tinta espresso oscura `(23, 18, 15)` sobre botones de acento luminosos en temas oscuros (`#d97248`, `#e8a845`, `#d9a452`) y crema cálida `(247, 238, 220)` en temas claros; en `corvus-orca` los JSON de temas garantizan `>= 4.5:1` frente a `safePluginThemeTokens`.
  5. **Logo Artesanal Corvus Raven**: [`crates/corvus-desktop/assets/corvus-logo.svg`](../crates/corvus-desktop/assets/corvus-logo.svg) (`viewBox="0 0 64 64"`, cero referencias externas, mosaico espresso `#1c1512`, borde latón `#d9a452`, halo solar terracota/ocre, silueta córvida en crema `#f7eedc` con ala terracota `#d97248` y pico dorado, preservando los IDs `#corvus-bg`, `#corvus-wing` y `#corvus-sheen` para `web.rs`).
- **Impacto arquitectónico**: Unifica la experiencia visual en `corvus-desktop` (`theme.rs` + `studio_ui.html` + `PWA_MANIFEST`) y `corvus-orca`, respaldado por tests unitarios, coherencia UI/backend y renderizado headless en `corvus-desktop` (**48/48** verificados junto con la suite completa del workspace).

### D-27: Arquitectura Dual Corvus + Fork `corvus-orca` y Paridad de Patrones ADE de Orca
- **Contexto**: El estudio sistemático de `stablyai/orca` (commit upstream `f0ddb491f81ec33df18f5ce62e294e8463ec3e55`, detallado en [`docs/ORCA_ADE_STUDY.md`](./ORCA_ADE_STUDY.md)) evidenció flujos de productividad ADE muy maduros (flota paralela de *worktrees* con grupo fijado *Needs You*, reconocimiento de *Folder Workspaces*, conmutación directa Chat ↔ Terminal, *Jump Palette* `Ctrl+K`, compositor de revisión Diff + AI Commit/PR y barra flotante de Design Mode), al tiempo que confirmó que Orca ejecuta comandos/Git directamente en host y carece del modelo Zero-Trust de `corvus` (D-14/D-15/D-20/D-24/D-25).
- **Opciones y pros/contras evaluados**:
  - *Reemplazar `corvus` por Electron (`stablyai/orca`)*: Rompería D-01 (100% Rust), D-14 (`bwrap` sin `.git` padre y bóveda `zeroize`), D-10/D-11 (Context Graph + System-One) y D-20 (`wasmtime`).
  - *Ignorar el ecosistema Orca*: Obligaría a diseñar desde cero patrones UX ya probados y cerraría interoperabilidad con agentes del catálogo de Orca.
  - *Arquitectura Dual Convergente (`feat/bohemian-orca-ade` en `corvus` + `feat/corvus-bohemian` en `corvus-orca`)*: Mantener `corvus` como núcleo ADE 100% Rust Zero-Trust incorporando los patrones UX de Orca, y alinear el fork privado `corvus-orca` conectado a `corvusd` mediante `corvus mcp stdio`.
- **Decisión tomada**: Adoptar una **Arquitectura Dual** sobre dos ramas locales dedicadas (sin *push* automático a remotos):
  1. **Track `corvus` (`feat/bohemian-orca-ade`)**: incorporar en `corvus-desktop` (`studio_ui.html` y `web.rs`) los patrones de paridad ADE de Orca sin relajar ningún invariante **D-01..D-25**:
     - Barra lateral **Worktree Fleet + cola fijada "Needs You"** (alimentada por propuestas Inbox / `System-One` y sesiones en espera/bloqueadas), distinguiendo *Git Worktrees* vs *Folder Workspaces* (`workspaceIsGit`).
     - **Conmutador rápido Chat ↔ Terminal/Sandbox** manteniendo `session_id` y contexto de diff activo.
     - **Diff Review + compositor AI Commit / Draft PR** (generación asistida de mensaje/cuerpo y creación de PR borrador únicamente bajo confirmación explícita vía `GitHubConnector` *secretless*, sin *auto-push*).
     - **Jump Palette filtrable (`Ctrl+K`)** con búsqueda difusa por worktrees, sesiones, diffs, temas Bohemian y densidades.
     - **Design Mode Toolbar Cues** integrado con `CdpClient` *loopback-first* (D-24).
  2. **Track `corvus-orca` (`feat/corvus-bohemian` en `/home/sami/Escritorio/proyectos/corvus-orca`)**: mantener `"private": true` en `package.json` (alineado con D-19, preservando `@orca/*` y `publisher: "stablyai"` para plugins internos), aplicar la estética Bohemian (`main.css`, plugin de 6 temas App+Terminal `stablyai.orca-corvus-bohemian-themes`, logo Raven sin `filter: invert(1)`), registrar `"corvus": { "type": "stdio", "command": "corvus", "args": ["mcp", "stdio"] }` en `.mcp.json` y documentar la metodología Zero-Trust (`ORCA_MCP_SERVERS=1`, `mcpServers.add`, precondición de `corvusd` activo).
- **Impacto arquitectónico**: Preserva intactos todos los controles **D-01 a D-25** (`bwrap` sin `.git` padre, `SecretVault` `zeroize` + `EgressProxy`, Context Graph + Obsidian, `System-One` offline, skills `wasmtime` en cuarentena y `RemoteGateway` E2EE opt-in), mientras habilita interoperabilidad inmediata por MCP JSON-RPC 2.0 (`corvus mcp stdio`) y paridad UX moderna en `corvus-desktop`.

---

- **Fase Bohemian + Paridad Orca ADE (Rama `feat/bohemian-orca-ade` en `corvus`):** Verificado de forma independiente el 2026-11-27:
  - `cargo fmt --all --check`: OK (`0` diferencias).
  - `cargo clippy --workspace --all-targets -- -D warnings`: OK (`0` advertencias en los 13 crates).
  - `cargo build -j 4 --workspace`: OK (`corvus`, `corvusd`, `corvus-desktop`).
  - `cargo test -j 4 --workspace`: **209/209 tests aprobados** (`corvus-core`: 8, `corvus-git`: 7, `corvus-sandbox`: 14, `corvus-llm`: 17, `corvus-graph`: 11, `corvus-system1`: 8, `corvus-skills`: 9, `corvus-orchestrator`: 10, `corvus-integrations`: 8, `corvus-remote`: 8, `corvus-desktop`: 48, `corvus-daemon`: 27, `corvus-cli`: 34).
  - Verificación en vivo de `corvus-desktop --web` + Playwright Chromium headless (`1440×900`): HTTP `200` en `/`, `/icon.svg` (Bohemian Raven SVG) y `/manifest.json` (`#17120f` / `#d97248`), `0` errores de página/consola/red, carga inicial en `BohemianEspresso`, filtrado y navegación en Jump Palette (`Ctrl+K`, `29` elementos) y cambio en caliente hacia `BohemianParchment`.

---

### D-28: Terminal Interactiva PTY en Pestaña, Previews Nativos Aislados (Markdown/HTML/URL) e Iconos XDG Bohemian
- **Contexto**: `corvus-desktop` requería convertir la terminal en una pestaña de acceso de primera clase ejecutando la *shell* nativa del sistema operativo (`bash` en Linux/macOS; `pwsh`/`powershell.exe` en Windows), incorporar visores nativos integrados para archivos **Markdown** (incluido modo *Split MD* e imágenes locales), **HTML** y **URLs** externas, y actualizar el icono de Corvus a nivel de escritorio (`hicolor` multi-resolución + lanzador `.desktop`). Adicionalmente, durante la verificación en Chromium bajo nuestra CSP estricta (`script-src 'self' 'nonce-...'` sin `'unsafe-inline'`), se comprobó que `iframe[srcdoc]` hereda la CSP del documento padre y bloquea `<script>` inline legítimo dentro de HTMLs previsualizados.
- **Opciones y pros/contras evaluados**:
  - *Renderizar HTML mediante `iframe[srcdoc]`*: Bloqueado por herencia CSP o inseguro si se abriera `script-src` con `'unsafe-inline'`, además de riesgo de fuga de `sessionStorage.corvus_studio_token` si compartiera origen con Studio.
  - *Servir previews HTML en `/preview-doc/<grant>` con origen opaco (`CSP: sandbox` sin `allow-same-origin`)*: Permite ejecutar interactividad JS de la página previsualizada en su propio documento sin acceso alguno al DOM padre, cookies, `sessionStorage` ni endpoints `/api/*`.
  - *Reusar `portable-pty` y `xdg-icon-resource`/hicolor estático*: Mantiene 100% Rust puro (D-01) y cero dependencias de runtime externas.
- **Decisión tomada**:
  1. **Terminal PTY Nativa en Pestaña ([`terminal.rs`](../crates/corvus-desktop/src/terminal.rs), [`views/terminal.rs`](../crates/corvus-desktop/src/views/terminal.rs))**: gestión de sesiones PTY vía `portable-pty` con resolución multiplataforma (`resolve_default_shell`: `bash` en Unix y `pwsh`/`powershell.exe` en Windows), tope de `8` terminales concurrentes (`MAX_TERMINALS`), anillo acotado de `256 KiB` y endpoints estrictamente *loopback-only* (`/api/terminal/{list,spawn,poll,input,resize,close}`) con renderizador ANSI completo en `studio_ui.html` y modo `--native`.
  2. **Visores Nativos (`Markdown`, `HTML`, `URL`)**: pulsar un archivo en Explorador abre Editor (`👁 Vista previa` y `◫ Split MD`), mientras que el botón `👁` por fila abre `Preview` directamente; el HTML se publica con `POST /api/preview/html` (emitiendo un `grant` CSPRNG de 256 bits en `preview_docs`, máximo `16`) servido en `GET /preview-doc/<grant>` con `X-Frame-Options: SAMEORIGIN` y `Content-Security-Policy: sandbox allow-scripts allow-forms allow-modals allow-popups; ... frame-ancestors 'self'` (sin `allow-same-origin`), `/api/preview/asset` con *allowlist* de imágenes y `sandbox` para SVG, y pestaña URL + `POST /api/system/open-url` *loopback-only* (`http://`/`https://`).
  3. **Suite de Iconos de Escritorio XDG/hicolor Bohemian**: generación e incrustación de `corvus-logo-{48,128,256,512}.png` junto a `corvus-logo.svg` en [`web.rs`](../crates/corvus-desktop/src/web.rs), `main.rs` (`ViewportBuilder::with_icon`) y [`webview_gtk.rs`](../crates/corvus-desktop/src/webview_gtk.rs) (`gtk_window_set_icon_name("corvus-ade")` y fondo `#17120f`), instalando lanzador (`StartupWMClass=corvus-ade`, `MimeType=text/markdown;text/html;text/plain;`) + iconos en `~/.local/share/icons/hicolor/` con actualización de caché `gtk-update-icon-cache` y `update-desktop-database`.
- **Impacto arquitectónico**: Amplía la paridad ADE de `corvus-desktop` con terminal interactiva multiplataforma, previsualización segura sin debilitar la CSP principal ni exponer `corvus_studio_token`, e integración completa en el escritorio Linux, verificado con **236/236 tests** en los **13 crates** (`corvus-desktop` **58/58**), Playwright en vivo sobre `/preview-doc/<grant>` (confirmando `SecurityError` al leer `window.parent.sessionStorage`) y `corvus-desktop --install-desktop`.
