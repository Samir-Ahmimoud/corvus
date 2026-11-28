# Arquitectura de `corvus`

Este documento describe la arquitectura del workspace Rust **`corvus`** (Edition `2024`, definido en [Cargo.toml](../Cargo.toml)), el aislamiento Zero-Trust del sandbox, el funcionamiento del Compilador de Contexto para modelos locales y frontier, y el encaje de los contratos ya definidos en [`crates/corvus-core/src/traits.rs`](../crates/corvus-core/src/traits.rs) para los hitos siguientes.

---

## 1. Mapa del Workspace y Crates

El proyecto está organizado en 13 crates privados (`publish = false`, D-19) dentro de [Cargo.toml](../Cargo.toml):

| Crate / Binario | Tipo | Ruta | Responsabilidad arquitectónica | Dependencias clave declaradas |
| :--- | :--- | :--- | :--- | :--- |
| **`corvus-core`** | Librería | [`crates/corvus-core/`](../crates/corvus-core/Cargo.toml) | Fuente única de verdad: errores, tipos de dominio (Hitos 1–4: CDP, Conectores, E2EE), políticas, protocolo IPC (`default_skills_dir`, `default_vault_path`) y `traits` portables | `serde`, `serde_json`, `toml`, `thiserror`, `uuid`, `chrono`, `async-trait`, `libc` |
| **`corvus-git`** | Librería | [`crates/corvus-git/`](../crates/corvus-git/Cargo.toml) | Creación y limpieza de Git *worktrees* aislados (`WorktreeInfo`), *checkpoints* sombra (`CheckpointInfo`), cálculo de *diffs* (`DiffSummary`) y *rollback* sin ensuciar `git log` | `corvus-core`, `tokio`, `thiserror`, `tracing`, `uuid`, `chrono` |
| **`corvus-sandbox`** | Librería | [`crates/corvus-sandbox/`](../crates/corvus-sandbox/Cargo.toml) | Implementación Linux-first de `SandboxProvider` (`bwrap`/namespaces + `build_bwrap_argv` reutilizable), proxy HTTP *allowlist* y bóveda *Secretless* (`zeroize`) | `corvus-core`, `tokio`, `serde`, `serde_json`, `zeroize`, `async-trait`, `libc`, `thiserror` |
| **`corvus-llm`** | Librería | [`crates/corvus-llm/`](../crates/corvus-llm/Cargo.toml) | Compilador de Contexto por `CapabilityProfile`, adaptador de `LlmProvider` para Ollama (`gemma4:e4b-it-qat`, etc.) y runtime nativo de agente en Rust | `corvus-core`, `tokio`, `reqwest`, `serde`, `serde_json`, `async-trait`, `thiserror` |
| **`corvus-graph`** | Librería | [`crates/corvus-graph/`](../crates/corvus-graph/Cargo.toml) | Context Graph Temporal embebido (SQLite FTS5 + `petgraph`/PPR), 4 vistas `Jev-Mem`, invalidación temporal, evolución A-MEM, aislamiento 2 capas (`MemoryScope`), sanitizador y bóveda Obsidian bidireccional | `corvus-core`, `rusqlite`, `petgraph`, `sha2`, `serde`, `serde_json`, `chrono`, `uuid`, `thiserror`, `tokio`, `async-trait` |
| **`corvus-system1`** | Librería | [`crates/corvus-system1/`](../crates/corvus-system1/Cargo.toml) | Plano `DecisionPlane` 100% local y offline entrenable (Feature Hashing FNV-1a + SGD + Brier Score) para enrutamiento de memoria, triaje de Inbox y seguridad | `corvus-core`, `rusqlite`, `serde`, `serde_json`, `chrono`, `uuid`, `thiserror`, `async-trait` |
| **`corvus-skills`** | Librería | [`crates/corvus-skills/`](../crates/corvus-skills/Cargo.toml) | Registro Zero-Trust (`LocalSkillRegistry`), formato `skill.toml`+`SKILL.md`, descarga con pinning SHA-256, escáner anti-*prompt-injection*, generador desde grafo y runtime WASM `wasmtime` con *fuel metering* | `corvus-core`, `corvus-graph`, `corvus-system1`, `wasmtime`, `rusqlite`, `sha2`, `reqwest`, `toml`, `serde`, `tempfile`, `tokio` |
| **`corvus-orchestrator`** | Librería | [`crates/corvus-orchestrator/`](../crates/corvus-orchestrator/Cargo.toml) | Adaptadores BYOA vía PTY + `bwrap` (`ByoaAgentBackend`), servidor MCP JSON-RPC 2.0 (`McpServer`), carreras paralelas Fan-Out (`FanOutRunner`), pipelines DAG TOML (`DagEngine`) y revisión agrupada (`format_review_prompt`) | `corvus-core`, `corvus-git`, `corvus-sandbox`, `corvus-llm`, `corvus-graph`, `corvus-system1`, `corvus-skills`, `portable-pty`, `petgraph`, `tokio`, `toml`, `serde_json` |
| **`corvus-integrations`** | Librería | [`crates/corvus-integrations/`](../crates/corvus-integrations/Cargo.toml) | Design Mode CDP (`CdpClient`, política *loopback-first* sobre HTTP `/json/list` y WebSocket) y conectores externos gobernados (`GitHubConnector`, `LinearConnector`) vía `SecretVault` + `EgressProxy` | `corvus-core`, `corvus-sandbox`, `tokio`, `tokio-tungstenite`, `futures-util`, `reqwest`, `serde_json`, `chrono`, `tracing` |
| **`corvus-remote`** | Librería | [`crates/corvus-remote/`](../crates/corvus-remote/Cargo.toml) | Acceso remoto y alertas móviles cifradas E2EE (`X25519` + `HKDF-SHA256` + `ChaCha20-Poly1305` con AAD), almacén `RemoteManager` en SQLite WAL (`0o600`, anti-replay `seq > last_seq`) y `RemoteGateway` (`POST /v1/e2ee/command`) | `corvus-core`, `x25519-dalek`, `chacha20poly1305`, `rusqlite`, `sha2`, `zeroize`, `tokio`, `uuid`, `chrono`, `async-trait` |
| **`corvus-desktop`** | Binario | [`crates/corvus-desktop/`](../crates/corvus-desktop/Cargo.toml) | App de escritorio nativa 100% Rust (ventana GTK3 + WebKit2GTK 4.1, PWA/Web endurecido en `web.rs`/`web_security.rs`/`studio_ui.html` con sistema Bohemian [`DESIGN.md`](../DESIGN.md) y modo `--native` `eframe 0.37`/`egui 0.37` sobre IPC Unix) | `corvus-core`, `eframe`, `egui`, `tokio`, `serde_json`, `clap`, `anyhow`, `chrono`, `tracing` |
| **`corvus-daemon`** (`corvusd`) | Binario | [`crates/corvus-daemon/`](../crates/corvus-daemon/Cargo.toml) | Daemon persistente: Unix Domain Socket (`SO_PEERCRED`), SQLite (`corvusd.db`, `graph.db`, `system1.db`, `skills.db`, `remote.db`), bóveda Obsidian, MCP/BYOA, Fan-Out, DAGs, CDP, Conectores *secretless*, alertas automáticas de Inbox y gateway E2EE *opt-in* (`--remote-bind`) | `corvus-core`, `corvus-git`, `corvus-sandbox`, `corvus-llm`, `corvus-graph`, `corvus-system1`, `corvus-skills`, `corvus-orchestrator`, `corvus-integrations`, `corvus-remote`, `tokio`, `rusqlite`, `toml`, `anyhow`, `libc`, `clap` |
| **`corvus-cli`** (`corvus`) | Binario | [`crates/corvus-cli/`](../crates/corvus-cli/Cargo.toml) | Cliente CLI (`skill`, `byoa`, `fanout`, `dag`, `diff`, `mcp stdio`, `memory`, `inbox`, `system1`, `design`, `connector`, `remote`, `desktop`) + TUI `ratatui` | `corvus-core`, `tokio`, `clap`, `ratatui`, `crossterm`, `serde_json`, `anyhow`, `reqwest` |

### Estructura interna de `corvus-core`

El núcleo [`crates/corvus-core/src/lib.rs`](../crates/corvus-core/src/lib.rs) organiza y re-exporta cuatro módulos:

- [`error.rs`](../crates/corvus-core/src/error.rs): enum unificado `CorvusError` con variantes tipadas (`Git`, `Sandbox`, `PolicyDenied`, `Llm`, `CircuitBreakerTripped`, `Ipc`, `Storage`, `Io`, `Config`, `NotFound`) y el alias `pub type Result<T> = std::result::Result<T, CorvusError>;`.
- [`types.rs`](../crates/corvus-core/src/types.rs): identificadores fuertemente tipados (`ProjectId`, `SessionId`, `TaskId`, `CheckpointId`), estructuras Git (`WorktreeInfo`, `CheckpointInfo`, `DiffSummary`), perfiles (`CapabilityProfile`, `ProfileCapabilities`), políticas (`CircuitBreakerConfig`, `NetworkPolicy`, `ResourceLimits`, `SandboxPolicy`, `ProjectPolicy`), sesión/bóveda (`SessionStatus`, `SessionSummary`, `SecretMetadata`) y eventos del orquestador (`AgentEventEnvelope`, `AgentEvent`).
- [`traits.rs`](../crates/corvus-core/src/traits.rs): contratos asíncronos portables (`SandboxProvider`, `LlmProvider`, `AgentBackend`, `MemoryGraph`, `DecisionPlane`, `SkillRegistry`) y sus DTOs agnósticos (`CompiledLlmRequest`, `ToolDefinition`, `MemoryQuery`, `TypedDecisionQuery`, `SkillDescriptor`, etc.).
- [`ipc.rs`](../crates/corvus-core/src/ipc.rs): protocolo JSON-lines (`IpcRequest`, `IpcResponse`, `IpcPayload`, `HealthStatus`) y resolución segura de rutas (`default_runtime_dir()`, `default_socket_path()`, `default_db_path()`).

---

## 2. Diagrama de Arquitectura del Workspace

```mermaid
flowchart TD
    User["Usuario"] --> CLI["corvus (crates/corvus-cli - CLI clap y TUI ratatui)"]
    User --> Desktop["corvus-desktop (crates/corvus-desktop - App nativa eframe/egui + glow)"]
    Mobile["Dispositivo Movil E2EE"] -->|"POST /v1/e2ee/command (ChaCha20-Poly1305)"| RemoteGw["RemoteGateway opt-in (--remote-bind)"]
    CLI -->|"JSON-lines por Unix Domain Socket (SO_PEERCRED)"| Daemon["corvusd (crates/corvus-daemon - Orquestador y Event Log)"]
    Desktop -->|"DesktopBridge Tokio por Unix Socket (SO_PEERCRED)"| Daemon
    RemoteGw --> Daemon

    Daemon --> Core["corvus-core (Contratos, tipos, errores e IPC)"]
    Daemon --> Db["SQLite embebido (rusqlite - corvusd.db)"]
    Daemon --> Git["corvus-git (Worktrees aislados y Checkpoints sombra)"]
    Daemon --> Llm["corvus-llm (ContextCompiler y LlmProvider)"]
    Daemon --> Sandbox["corvus-sandbox (SandboxProvider bwrap y Proxy)"]
    Daemon --> Graph["corvus-graph (Context Graph FTS5 y petgraph PPR)"]
    Daemon --> Sys1["corvus-system1 (DecisionPlane local entrenable offline)"]
    Daemon --> Skills["corvus-skills (SHA-256, escaner, cuarentena y wasmtime)"]
    Daemon --> Orch["corvus-orchestrator (FanOut, DAG TOML, BYOA PTY y MCP)"]
    Daemon --> Integ["corvus-integrations (CDP WebSocket y Conectores GitHub/Linear)"]
    Daemon --> Remote["corvus-remote (X25519, HKDF, AEAD y SQLite 0o600)"]

    Graph -->|"2 capas sanitizadas y Markdown bidireccional"| VaultObsidian["Boveda Obsidian (global y projects)"]
    Git -->|"opera en host fuera del sandbox"| Repo["Repositorio Git padre y .corvus-worktrees"]
    Llm -->|"HTTP local (reqwest)"| Ollama["Ollama local (gemma4:e4b-it-qat) u otros LLM"]
    Sandbox -->|"bwrap sin .git padre y con ResourceLimits"| Worktree["Worktree de sesion aislado"]
    Sandbox --> Vault["Boveda Secretless (zeroize en RAM)"]
    Sandbox -->|"NetworkPolicy Allowlist"| Proxy["Proxy HTTP Allowlist (inyecta secretos)"]
    Integ -->|"placeholders CORVUS_SECRET_*"| Proxy
    Integ -->|"Loopback HTTP/WS CDP"| Browser["Preview local / DevTools CDP"]
    Proxy -->|"Solo hosts permitidos"| ExtNet["GitHub / Linear / Hosts externos"]
    Orch -->|"portable-pty + build_bwrap_argv"| BYOA["Agentes CLI externos (Claude, Codex, Gemini, OpenCode)"]
    CLI -->|"corvus mcp stdio sobre JSON-RPC 2.0"| Daemon
```

---

## 3. Flujo de Ejecución de un Prompt (Secuencia)

```mermaid
sequenceDiagram
    participant U as Usuario
    participant CLI as corvus CLI-TUI
    participant D as corvusd Daemon
    participant G as corvus-git
    participant C as corvus-llm y Ollama
    participant S as corvus-sandbox y Proxy

    U->>CLI: Envia prompt para modificar codigo
    CLI->>D: IpcRequest SendPrompt por Unix Socket y SO_PEERCRED
    D->>G: Crear Checkpoint sombra pre-ejecucion
    G-->>D: CheckpointInfo sin ensuciar git log
    D->>C: Compilar prompt y tools segun CapabilityProfile
    C->>C: Ajustar tokens y max_tools segun perfil LocalCompact
    C->>S: Sin secretos reales, solo placeholders SecretMetadata
    C->>C: LlmProvider chat hacia gemma4:e4b-it-qat
    C-->>D: LlmResponse con ToolCallRequest
    D->>S: SandboxProvider execute en worktree sin .git padre
    alt NetworkPolicy DenyAll
        S->>S: bwrap con --unshare-net sin red
    else NetworkPolicy Allowlist
        S->>S: Trafico redirigido al Proxy Allowlist
        S->>S: Proxy valida host y reemplaza placeholder en vuelo
    end
    S-->>D: SandboxExecOutput con stdout, stderr, exit_code y timed_out
    D->>G: Calcular DiffSummary del worktree
    G-->>D: DiffSummary actualizado
    D-->>CLI: IpcPayload PromptCompleted con diff y metricas
    CLI-->>U: Muestra respuesta, diff y opcion de Rollback
```

---

## 4. Seguridad Zero-Trust y Modelo de Amenazas (D-14)

La seguridad de `corvus` asume que **un modelo LLM puede alucinar, equivocarse o ser manipulado mediante *prompt injection*** presente en archivos de código, dependencias o salidas de herramientas. Por ello, las restricciones críticas se aplican en el sistema operativo y en el daemon host, nunca confiando solo en instrucciones del prompt.

### 4.1. Por qué NO se monta `.git` del repositorio padre en `bwrap`

Cuando Git crea un *worktree* (`WorktreeInfo`), el directorio de trabajo del *worktree* no contiene la base de objetos completa, sino un archivo `.git` que apunta hacia el repositorio principal (por ejemplo, `gitdir: /ruta/repo/.git/worktrees/<id>`).

Si el sandbox `bwrap` montara el directorio `.git` del repositorio padre dentro del contenedor aislado:
1. **Ejecución de código en el host vía Git Hooks**: cualquier proceso dentro del sandbox podría escribir o modificar `.git/hooks/*`. La siguiente vez que el usuario ejecutara `git commit` o `git checkout` en su terminal normal del host, ese *hook* malicioso se ejecutaría fuera del sandbox con todos los privilegios del usuario.
2. **Corrupción transversal del historial y otras ramas**: el proceso aislado podría reescribir referencias (`refs/heads/*`), borrar objetos, alterar `.git/config` (por ejemplo, `core.fsmonitor` o alias ejecutables) o afectar a sesiones concurrentes.
3. **Exposición de metadatos o secretos**: `.git` padre puede contener credenciales en configuraciones antiguas, *reflogs* de otras ramas o archivos ajenos al *worktree* de la sesión.

**Regla arquitectónica de `corvus`**:
- Dentro de `bwrap` se monta **únicamente** lo imprescindible (el directorio del *worktree* como espacio de trabajo writable y las rutas de sistema/toolchains en solo lectura, ocultando o evitando el montaje del `.git` del repositorio padre).
- Todas las operaciones Git reales (`git worktree`, creación de *checkpoints* sombra en refs internas, cálculo de `DiffSummary` y `Rollback`) se ejecutan exclusivamente en el proceso host desde **`corvus-git`** bajo control de **`corvusd`**.

### 4.2. Proxy HTTP *Allowlist* y Bóveda *Secretless* (`zeroize`)

El acceso a red y credenciales se gobierna mediante `ProjectPolicy` (cargado desde `.corvus-policy.toml` en [`crates/corvus-core/src/types.rs`](../crates/corvus-core/src/types.rs)):

```toml
allowed_secret_names = ["GITHUB_TOKEN"]

[sandbox.network]
mode = "allowlist"
hosts = ["crates.io", "github.com"]

[sandbox.limits]
timeout_secs = 90
max_output_bytes = 524288
max_memory_mb = 2048

[circuit_breaker]
max_iterations = 10
max_total_tokens = 32000
```

Funcionamiento en tres capas:
1. **Red cerrada por defecto (`NetworkPolicy::DenyAll`)**: es el valor `#[default]` en `types.rs`. En Linux se traduce en aislamiento de namespace de red (`--unshare-net` en `bwrap`), de modo que el comando no puede abrir sockets externos ni hacer exfiltración por DNS/HTTP.
2. **Proxy *Allowlist* (`NetworkPolicy::Allowlist(Vec<String>)`)**: cuando una sesión habilita hosts explícitos, el sandbox no recibe acceso directo a internet, sino acceso restringido a un proxy local gestionado en el host por `corvus-sandbox`. Toda petición hacia un host fuera de la lista blanca es rechazada y auditada.
3. **Agentes *Secretless* y `zeroize`**:
   - Los secretos reales se registran mediante `IpcRequest::VaultSet { name, value, allowed_hosts }` en `corvusd` y nunca se envían al LLM ni se inyectan como variables de entorno reales dentro de `bwrap`.
   - El sistema expone únicamente `SecretMetadata { name, placeholder, allowed_hosts }`.
   - El agente y el código en el sandbox solo ven el `placeholder` opaco. Si una herramienta realiza una petición saliente a través del proxy hacia uno de los `allowed_hosts` autorizados para ese secreto y habilitados en `ProjectPolicy.allowed_secret_names`, el proxy sustituye el `placeholder` por el valor real **en tránsito**. Si el destino es otro dominio, la sustitución no ocurre y la petición se bloquea.
   - En memoria del host (`corvus-sandbox`), las estructuras que almacenan valores secretos utilizan el crate `zeroize` (declarado en [`Cargo.toml`](../Cargo.toml) y [`crates/corvus-sandbox/Cargo.toml`](../crates/corvus-sandbox/Cargo.toml)) para sobrescribir la RAM con ceros al hacer `drop`, evitando que queden restos en memoria libre o volcados.

### 4.3. Autenticación del canal IPC (`SO_PEERCRED`)

El daemon `corvusd` escucha en un Unix Domain Socket resuelto por `default_socket_path()` ([`crates/corvus-core/src/ipc.rs`](../crates/corvus-core/src/ipc.rs)):
- Prioriza `$XDG_RUNTIME_DIR/corvus/corvusd.sock` (directorio privado de usuario con permisos de sesión).
- Si `XDG_RUNTIME_DIR` no existe, usa `/tmp/corvus-{uid}/corvusd.sock` consultando `libc::geteuid()`.

Cada línea del socket transporta un `IpcRequest` o `IpcResponse` en formato **JSON-lines** (`\n`). En Linux, `corvusd` utiliza la llamada de sistema `SO_PEERCRED` (a través de `libc`, enlazado en [`crates/corvus-daemon/Cargo.toml`](../crates/corvus-daemon/Cargo.toml)) para obtener el `uid`, `gid` y `pid` reales del proceso cliente proporcionados directamente por el kernel, rechazando cualquier conexión de otro usuario sin necesidad de gestionar tokens locales en disco.

---

## 5. Compilador de Contexto y Perfiles de Capacidad (D-03 y D-09)

Para cumplir D-03 (estructura única agnóstica capaz de operar con modelos locales pequeños como `gemma4:e4b-it-qat` en Ollama) y D-09, `corvus` separa la representación interna de la petición de su forma compilada para el proveedor.

En [`crates/corvus-core/src/types.rs`](../crates/corvus-core/src/types.rs), `CapabilityProfile` define tres perfiles con parámetros verificados:

| Perfil (`CapabilityProfile`) | Cadena CLI/TOML | `effective_context_tokens` | `max_tools_exposed` | `prefer_native_tool_calling` | `summary_only_memory` | Uso típico |
| :--- | :--- | :---: | :---: | :---: | :---: | :--- |
| **`LocalCompact`** *(default)* | `local-compact` | `8192` | `5` | `false` | `true` | Modelos locales 4B–14B cuantizados (p. ej. `gemma4:e4b-it-qat`) |
| **`LocalMedium`** | `local-medium` | `16384` | `12` | `true` | `true` | Modelos locales 14B–32B o contextos medianos |
| **`Frontier`** | `frontier` | `65536` | `64` | `true` | `false` | Modelos de frontera con amplia ventana y *tool calling* nativo |

### Qué transforma el Compilador de Contexto hacia `CompiledLlmRequest`

1. **Presupuesto estricto de tokens (`effective_context_tokens`)**: recorta o compacta mensajes históricos (`Vec<ChatMessage>`) manteniendo siempre las instrucciones base y los turnos recientes sin desbordar la ventana efectiva del modelo compacto.
2. **Selección de herramientas (`max_tools_exposed` + `ToolDefinition.essential`)**: en `LocalCompact`, solo expone hasta `5` herramientas priorizando las marcadas con `essential: true` para evitar que un modelo 4B se confunda con decenas de esquemas JSON.
3. **Estrategia de *tool calling* (`use_native_tool_calling`)**: si `prefer_native_tool_calling` es `false` (como en `LocalCompact`), el compilador y el adaptador Ollama en `corvus-llm` emplean un formato de llamada estructurado robusto y tolerante en texto/JSON cuando el modelo no emite *tool calls* nativas fiables, normalizando siempre la salida a `LlmResponse { content, tool_calls, usage, raw_finish_reason }`.
4. **Compresión de memoria (`summary_only_memory`)**: para `LocalCompact` y `LocalMedium`, al consultar memoria (`MemoryGraph` en Hito 2) se inyectan únicamente resúmenes breves (`MemoryNodeSummary.short_summary`) en lugar de nodos extensos completos.

---

## 6. Contratos de `corvus-core::traits` (Implementados en Hito 2 y preparados para Hito 3)

Para cumplir la hoja de ruta por *vertical slices* (D-17) sin tener que rediseñar el núcleo ni romper el protocolo entre crates, [`crates/corvus-core/src/traits.rs`](../crates/corvus-core/src/traits.rs) define los contratos asíncronos (`Send + Sync`):

### Hito 2 (Implementado): Memoria en Grafo (`corvus-graph`) y Plano System-One (`corvus-system1`)

1. **`MemoryGraph`** (D-02, D-10, D-12):
   ```rust
   #[async_trait]
   pub trait MemoryGraph: Send + Sync {
       async fn retrieve(&self, query: MemoryQuery) -> Result<Vec<MemoryNodeSummary>>;
   }
   ```
   - `GraphView` modela las **4 vistas `Jev-Mem`**: `Semantic`, `Temporal`, `Causal` y `Entity`.
   - `MemoryScope` modela el **aislamiento en 2 capas**: `MemoryScope::Project(ProjectId)` (grafo por proyecto) y `MemoryScope::Global` (conocimiento general promovido y sanitizado), controlado en consulta mediante `MemoryQuery.include_global`.
   - `MemoryNodeSummary` incluye `valid_from: DateTime<Utc>` y `valid_to: Option<DateTime<Utc>>` para soportar hechos con validez temporal (Context Graph Temporal + evolución A-MEM) y `score: f32` para ranking híbrido (`petgraph`/PPR sobre SQLite).

2. **`DecisionPlane`** (D-11, D-13):
   ```rust
   #[async_trait]
   pub trait DecisionPlane: Send + Sync {
       async fn decide(&self, query: TypedDecisionQuery) -> Result<CalibratedChoice>;
   }
   ```
   - Diseñado para el clasificador local offline (**System-One**): recibe un `TypedDecisionQuery { state_summary, question, choices }` y devuelve únicamente una elección tipada y calibrada `CalibratedChoice { choice_index, choice, confidence }`, evitando generación libre de texto y entrenándose con las respuestas de 1 tecla del Inbox TUI.

### Hito 3 (Implementado): Skills Zero-Trust (`corvus-skills`), BYOA PTY/MCP y Orquestación (`corvus-orchestrator`)

3. **`SkillRegistry`** (D-04, D-15, D-20):
   ```rust
   #[async_trait]
   pub trait SkillRegistry: Send + Sync {
       async fn list_skills(&self) -> Result<Vec<SkillDescriptor>>;
   }
   ```
   - Implementado en [`crates/corvus-skills/src/registry.rs`](../crates/corvus-skills/src/registry.rs) (`LocalSkillRegistry` sobre SQLite WAL + almacenamiento aislado en `default_skills_dir()`).
   - Formato único declarativo `skill.toml` + `SKILL.md` con verificación criptográfica determinista **SHA-256** del paquete completo y descarga controlada exclusivamente con pinning SHA-256 (sin etiquetas mutables como `latest`).
   - Escáner estático anti-*prompt-injection* (`UNICODE_HIDDEN_BIDI`, `PROMPT_INJECTION`, `SECRET_EXFILTRATION_OR_RCE`, `UNDECLARED_URL`, `WILDCARD_NETWORK`, límites de memoria/fuel) y cuarentena obligatoria (`SkillStatus::Quarantined`) conectada al Inbox (`InboxProposalKind::CandidateSkill`) + System-One antes de pasar a `Active`.
   - Ejecución confinada en tres modos (`SkillExecutionMode`): `PromptOnly` (inyectado al compilador de contexto), `Wasm` en `wasmtime` (`consume_fuel(true)`, `StoreLimits` de memoria/instancias/tablas, cero *imports* de host, ABI memoria UTF-8 o fallback `i32`), y `SandboxCommand` sobre `LinuxBwrapSandbox`.
   - Generador automático de borradores (`draft_skill_from_graph`) sanitizado con `corvus_graph::sanitize_for_global` antes de entrar en cuarentena.

4. **`AgentBackend`** (D-08, D-21):
   ```rust
   #[async_trait]
   pub trait AgentBackend: Send + Sync {
       async fn run(&self, req: AgentRunRequest) -> Result<AgentRunResult>;
       fn backend_name(&self) -> &'static str;
   }
   ```
   - Implementado en [`crates/corvus-orchestrator/src/byoa.rs`](../crates/corvus-orchestrator/src/byoa.rs) (`ByoaAgentBackend`) para orquestar `ClaudeCode`, `Codex`, `GeminiCli`, `OpenCode` o binarios `Custom` sobre un **PTY real (`portable-pty`)** envuelto dentro de **`bwrap`** (`corvus_sandbox::build_bwrap_argv` + `EgressProxy` secretless), soltando `pair.slave` inmediatamente tras `spawn_command` para garantizar lectura limpia hasta `EOF` y matando procesos por timeout con `clone_killer()`.

---

## 7. Arquitectura Hito 3: Servidor MCP Interno, Fan-Out, DAG TOML y Revisión de Diffs

1. **Servidor MCP JSON-RPC 2.0 (`McpServer` + `corvus mcp stdio`)**:
   - [`crates/corvus-orchestrator/src/mcp.rs`](../crates/corvus-orchestrator/src/mcp.rs) implementa `McpServer<B: McpBackend>` (versión de protocolo `"2024-11-05"`), conectado en `corvusd` mediante `DaemonMcpBackend`.
   - Expone **6 herramientas** (`corvus_memory_query`, `corvus_memory_add`, `corvus_skill_list`, `corvus_skill_run`, `corvus_diff_get`, `corvus_checkpoint_create`) y **2 recursos** (`corvus://memory/stats`, `corvus://skills/active`) para que tanto agentes BYOA externos como herramientas del usuario operen sobre el mismo Context Graph y skills activas.
   - `corvus mcp stdio` actúa como puente puro `stdin`/`stdout` (trazas enviadas siempre a `stderr` para no contaminar JSON-RPC).

2. **Fan-Out Paralelo ("Best-of-N") (`FanOutRunner`)**:
   - [`crates/corvus-orchestrator/src/fanout.rs`](../crates/corvus-orchestrator/src/fanout.rs) prepara hasta 8 worktrees de manera secuencial (evitando carreras sobre `.git/*.lock` en el repo padre), ejecuta en paralelo todos los candidatos nativos o BYOA mediante `tokio::task::JoinSet` junto a un comando opcional `verify_command` en `LinuxBwrapSandbox`, puntúa por éxito/verificación/diff/tokens, selecciona determinísticamente `winner_label` y limpia los worktrees temporalmente de forma secuencial si `cleanup_worktrees = true`.

3. **Pipelines DAG en TOML (`DagEngine`) y Anotaciones de Diff (`DiffAnnotation`)**:
   - [`crates/corvus-orchestrator/src/dag.rs`](../crates/corvus-orchestrator/src/dag.rs) valida dependencias en `DagPipelineSpec` con `petgraph::algo::toposort` (rechazando ciclos e IDs faltantes antes de ejecutar), crea shadow Git checkpoints `dag-<step_id>` antes de cada paso, soporta interpolación `{{prev.<step_id>.output}}` entre pasos `agent`, `sandbox_command` y `skill`, y propaga `Skipped` si falla un paso padre.
   - [`crates/corvus-daemon/src/storage.rs`](../crates/corvus-daemon/src/storage.rs) persiste anotaciones en línea (`diff_annotations`) y [`crates/corvus-orchestrator/src/annotations.rs`](../crates/corvus-orchestrator/src/annotations.rs) compila el feedback agrupado por archivo y línea (`format_review_prompt`) para reenviarlo en lote al agente desde CLI (`corvus diff review`) o TUI (`[c]`/`[v]`).

---

## 8. Arquitectura Hito 4: App Desktop Ejecutable Nativa + Sistema Bohemian, Paridad Orca ADE, Design Mode CDP, Conectores Secretless y Remoto E2EE

1. **App Desktop Ejecutable Nativa & Workbench Adaptativo Bohemian 100% Rust (`crates/corvus-desktop`)**:
   - [`crates/corvus-desktop/src/main.rs`](../crates/corvus-desktop/src/main.rs), [`webview_gtk.rs`](../crates/corvus-desktop/src/webview_gtk.rs), [`web_security.rs`](../crates/corvus-desktop/src/web_security.rs), [`assets/corvus-logo.svg`](../crates/corvus-desktop/assets/corvus-logo.svg) + `corvus-logo-{48,128,256,512}.png`, [`terminal.rs`](../crates/corvus-desktop/src/terminal.rs), [`web.rs`](../crates/corvus-desktop/src/web.rs), [`studio_ui.html`](../crates/corvus-desktop/src/studio_ui.html), [`daemon.rs`](../crates/corvus-desktop/src/daemon.rs), [`theme.rs`](../crates/corvus-desktop/src/theme.rs), [`voice.rs`](../crates/corvus-desktop/src/voice.rs), [`workspace.rs`](../crates/corvus-desktop/src/workspace.rs), [`ipc.rs`](../crates/corvus-desktop/src/ipc.rs), [`state.rs`](../crates/corvus-desktop/src/state.rs) y [`views/`](../crates/corvus-desktop/src/views/mod.rs) (`views/terminal.rs` incluido) implementan la **aplicación ejecutable nativa en ventana propia GTK3 + WebKit2GTK 4.1 (`dlopen`)**, el modo navegador/PWA (`--web`), el modo servidor remoto (`--bind 0.0.0.0:7878 --token <CLAVE>`) y la ventana ligera `eframe`/`egui` (`--native`).
   - **Logo Vectorial Bohemian, Suite PNG Multi-resolución e Instalador Desktop/PWA (`corvus-logo.svg`, `corvus-logo-{48,128,256,512}.png`, `webview_gtk.rs`, `web.rs`)**: `corvus desktop [PATH]` y `corvus-desktop [PATH]` abren cualquier carpeta o archivo (`corvus desktop .`) dentro de una ventana ejecutiva independiente (GTK3 + WebKit2GTK con permiso local de micrófono y puerto efímero `127.0.0.1` + token CSPRNG de 256 bits) sin abrir pestañas en el navegador. El emblema [`corvus-logo.svg`](../crates/corvus-desktop/assets/corvus-logo.svg) adopta la estética artesanal Bohemian (mosaico espresso `#1c1512`, trazo latón `#d9a452`, halo solar terracota/ocre y cuervo en crema `#f7eedc` con ala terracota `#d97248`, conservando `#corvus-bg`, `#corvus-wing` y `#corvus-sheen`), servido junto con `/icon-{256,512}.png`, `/sw.js`, `/manifest.json` (`PWA_MANIFEST`) e instalador `.desktop` (`--install-desktop` y `POST /api/desktop/install` con `StartupWMClass=corvus-ade`, `MimeType=text/markdown;text/html;text/plain;`, iconos `hicolor` SVG + `{48,128,256,512} PNG` y caché `gtk-update-icon-cache` / `update-desktop-database`).
   - **Terminal PTY Nativa en Pestaña y Previews Nativos (`Markdown`, `HTML`, `URL`) ([`terminal.rs`](../crates/corvus-desktop/src/terminal.rs), [`views/terminal.rs`](../crates/corvus-desktop/src/views/terminal.rs), `web.rs`, `studio_ui.html`)**: pestañas interactivas con `portable-pty` (`bash` en Linux/macOS, `pwsh`/`powershell.exe` en Windows, tope `MAX_TERMINALS = 8`, búfer circular de `256 KiB`, endpoints loopback `/api/terminal/{list,spawn,poll,input,resize,close}` y renderizador ANSI en web + `egui`); apertura nativa de Markdown (con botón `👁` por fila, `👁 Vista previa` y `◫ Split MD`, además de `/api/preview/asset` para imágenes locales), HTML en documento aislado `/preview-doc/<grant>` (*grant* CSPRNG de 256 bits y `CSP: sandbox` sin `allow-same-origin`) y URLs (`http://`/`https://`) integradas en pestaña o en el navegador del sistema (`/api/system/open-url` solo loopback).
   - **Sistema de Diseño Bohemian (6 Tonalidades) y Tipografías Dinámicas ([`DESIGN.md`](../DESIGN.md), `theme.rs`, `studio_ui.html`)**: reemplaza las paletas anteriores por **6 tonalidades Bohemian** —3 oscuras (`BohemianEspresso` por defecto, `BohemianTerracottaDusk`, `BohemianVelvetIndigo`) y 3 claras (`BohemianParchment`, `BohemianSageStudio`, `BohemianOchreSun`)— con alias `serde` de retrocompatibilidad para configuraciones previas (`OrcaDark`, `OrcaMidnight`, `CarbonMono`, `NordicFrost`, `PaperLight`, `WarmSand`), guardrails de contraste WCAG AA (`contrasting_fg` con umbral de luminancia `> 130.0` para tinta oscura `(23, 18, 15)` sobre botones de acento en temas oscuros), radios orgánicos (`10px`/`12px` en `egui`; `6px`/`10px`/`14px`/`999px` en CSS), tipografías editoriales serif (`UiFontPreset::LiberationSerif`, `DejaVuSerif` y `--font-display`) junto a UI sans (`Noto Sans`, `Lato`) y monospace (`DejaVu Sans Mono`, `JetBrains Mono`), escala base `14.5`/`13.5` y 3 densidades (`Compact`, `Comfortable`, `Spacious`) persistidas en `~/.config/corvus/desktop.toml` (`0o600`).
   - **Patrones de Paridad ADE de Orca sobre Zero-Trust ([`docs/ORCA_ADE_STUDY.md`](./ORCA_ADE_STUDY.md), `studio_ui.html`, `web.rs`)**:
     - **Worktree Fleet + Cola "Needs You"**: la barra lateral prioriza en cabecera un bloque plegable *Needs You* (propuestas pendientes del Inbox de `System-One` y sesiones en espera/bloqueadas) y distingue explícitamente *Git Worktrees* frente a *Folder Workspaces* (`workspaceIsGit`) sin relajar la exigencia de aislamiento `bwrap` sin `.git` padre.
     - **Jump Palette Filtrable (`Ctrl+K`)**: búsqueda difusa con filtros por ámbito (*Todo / Worktrees / Sesiones / Diffs / Temas y Diseño*), navegación por teclado y cambio instantáneo entre sesiones, los 6 temas Bohemian y las 3 densidades.
     - **Conmutación Rápida Chat ↔ Terminal/Sandbox**: selector directo en cabecera que alterna o revela el dock de consola Sandbox/BYOA preservando `session_id` y contexto de diff activo.
     - **Diff Review + AI Commit / Draft PR Composer**: parser multi-archivo con anotaciones en línea (`diff_annotations`), conmutador unificado/dividido y compositor compacto para redactar mensaje de commit o borrador de PR enrutado explícitamente por `GitHubConnector` (*secretless*, sin *auto-push*).
     - **Design Mode Toolbar Cues**: controles flotantes compactos integrados sobre el cliente CDP *loopback-first*.
   - **Endurecimiento Zero-Trust Web & Privacidad en Disco (`web.rs`, `web_security.rs`, [`docs/SECURITY_AUDIT.md`](./SECURITY_AUDIT.md))**: confinamiento estricto al workspace con `canonicalize` y bloqueo de `.git`/`.ssh`/`.gnupg`/`.aws`/`*.db*` y rutas del sistema (`/etc`, `/proc`, `/sys`, `/dev`, `/boot`), límite de lectura/escritura (`2 MiB`), autenticación obligatoria por token CSPRNG comparada en tiempo constante, rechazo *fail-closed* al exponer fuera de loopback sin `--token`, validación anti-DNS-Rebinding (`Host`) y anti-CSRF (`Origin`), cabeceras `CSP` / `X-Frame-Options: DENY` / `nosniff`, bloqueo remoto de rutas ejecutables en `POST /api/settings`, delegación DOM sin `onclick=`/`alert()`/`prompt()` en `studio_ui.html` (flujo conversacional plano `.chat-turn`), limpieza de `?token=` hacia `sessionStorage` y permisos `0o700`/`0o600` sobre SQLite DBs, `desktop.toml` y WAVs temporales.
   - **Workbench Combinable & Modo Servidor Linux ↔ Cliente Windows (`studio_ui.html`, `web.rs`, `corvus-llm`, `corvus-daemon`)**: Activity Bar lateral, árbol de archivos colapsable estrictamente confinado al `workspace_root` (`GET /api/fs/children` + `POST /api/workspace/open`), Split Panes horizontales/verticales/único con Drag & Drop de pestañas entre grupos, Panel Inferior acoplable (`Ctrl+J`), editor con `Tab` y `Ln, Col` más botón **Adjuntar al Chat** tipo VS Code (`file_ref` con `archivo + líneas`), chat multimodal con imágenes base64 (Ollama `ChatMessage::images`) y archivos adjuntos, selector de herramientas por turno validado en `CheckpointToolExecutor` (`IpcRequest::SendPromptAdvanced`), modos **Agente Único**, **Multiagente Colaborativo (Plan → Exec → QA)** y **Multiagente Paralelo (Fan-Out)**, traza en vivo del razonamiento (`AgentEvent::AgentThinking`, `<think>`) + Markdown enriquecido y puente Web Audio API (`16 kHz` WAV ↔ Whisper/Piper).
   - **Auto-arranque de `corvusd` (`daemon.rs`), Menú Superior y Voz STT/TTS (`voice.rs`)**: `ensure_corvusd_running` verifica el socket Unix con `IpcRequest::Ping` y arranca `corvusd` si es necesario (`--no-autostart` disponible). Barra superior completa (`Archivo`, `Pestañas`, `Estilos`, `Diseño`, `Voz`, `Configuración`, `Ayuda`), selector nativo de proyecto/archivo (`POST /api/dialog/open`) y captura de micrófono (`pw-record`/`arecord` → Whisper) + síntesis Piper TTS.
   - **Integración Dual con `corvus-orca` (`feat/corvus-bohemian` vía `corvus mcp stdio`)**: el fork paralelo Electron/React/Tailwind v4 en `/home/sami/Escritorio/proyectos/corvus-orca` adopta el Sistema de Diseño Bohemian (`main.css` + plugin `stablyai.orca-corvus-bohemian-themes` de 6 temas App/Terminal + `private: true`), integra `linux-dev-sandbox.mjs` para arranque de desarrollo en Linux bajo restricciones AppArmor/SUID sin relajar producción y `--ozone-platform=x11` para E2E headless sobre Wayland, y se conecta opcionalmente al daemon `corvusd` mediante `corvus mcp stdio` (`.mcp.json` / `ORCA_MCP_SERVERS=1` / `mcpServers.add` con `sharedProcess: true`) para reutilizar Context Graph, skills WASM en cuarentena, diffs y checkpoints sombra sin duplicar lógica de seguridad.
   - **Cobertura verificada de `corvus-desktop`**: **58/58 tests** (`terminal.rs`, `theme.rs`, `web.rs`, `web_security.rs`, `studio_ui_and_backend_coherence_validator` con cobertura 100% `data-act` y cero `onclick=`/`alert()`/`confirm()`/`prompt()`, tests de commit local sin push y probe GTK3/WebKit2GTK + headless), sintaxis JS (`node --check` clean) y prueba en vivo Playwright Chromium headless (`1440×900`) sobre Terminal `bash`, Markdown + Split MD e imagen local, HTML sandboxed en `/preview-doc/<grant>`, URL en pestaña, `/`, `/icon.svg` y `/manifest.json`.

2. **Design Mode sobre CDP y Conectores Externos *Secretless* (`crates/corvus-integrations`)**:
   - [`crates/corvus-integrations/src/cdp.rs`](../crates/corvus-integrations/src/cdp.rs) (`CdpClient`): valida URLs con política *loopback-first* (`127.0.0.1`, `localhost`, `::1`), descubre objetivos en `/json/list`, abre WebSocket CDP (`tokio-tungstenite`), filtra eventos asíncronos sin `id` y captura HTML/estilos computados/`DOM.getBoxModel` formateados con `format_design_prompt` hacia la sesión activa (`AgentEvent::DesignContextCaptured`).
   - [`crates/corvus-integrations/src/connectors.rs`](../crates/corvus-integrations/src/connectors.rs) (`GitHubConnector`, `LinearConnector`): verifican autorización de host y existencia previa en `SecretVault`, inyectan únicamente el *placeholder* `CORVUS_SECRET_*` en la cabecera `Authorization: Bearer` pasando por `EgressProxy`, sanean cualquier fuga antes de responder y convierten listados, incidencias y comentarios en DTOs tipados (`ExternalIssue`, `ExternalCommentResult`).

3. **Acceso Remoto y Alertas Móviles Cifradas E2EE (`crates/corvus-remote`)**:
   - [`crates/corvus-remote/src/crypto.rs`](../crates/corvus-remote/src/crypto.rs): par de claves `X25519` (`IdentityKeypair` con `ZeroizeOnDrop`), derivación `HKDF-SHA256` (`corvus-remote-e2ee-v1`) y cifrado autenticado `ChaCha20-Poly1305` con AAD `corvus-e2ee-v1:{device_id}:{seq}`.
   - [`crates/corvus-remote/src/store.rs`](../crates/corvus-remote/src/store.rs) (`RemoteManager`): SQLite WAL con permisos `0o600` (`remote.db`), tickets de emparejamiento CSPRNG de un solo uso con TTL y `TransactionBehavior::Immediate`, contador monótono anti-replay (`seq > last_seq`), revocación inmediata de dispositivos y alertas sanitizadas emitidas de forma automática al crear propuestas en Inbox.
   - [`crates/corvus-remote/src/gateway.rs`](../crates/corvus-remote/src/gateway.rs) (`RemoteGateway`): servidor HTTP *opt-in* (`corvusd --remote-bind <ADDR>`) que expone únicamente `POST /v1/e2ee/command`, delegando acciones de Inbox a `DaemonRemoteHandler` y dejando registro `AgentEvent::RemoteInboxDecided` en el `EventStore`.
