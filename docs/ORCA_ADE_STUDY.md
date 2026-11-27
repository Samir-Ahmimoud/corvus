# Estudio Arquitectónico Comparativo: `stablyai/orca` vs `corvus` (`ORCA_ADE_STUDY.md`)

> **Commit de referencia analizado en `stablyai/orca`:** `f0ddb491f81ec33df18f5ce62e294e8463ec3e55` (*Show owning chats for idle items in Look around (#50089)*)
> **Repositorios paralelos:**
> - **`corvus`** (`/home/sami/Escritorio/proyectos/corvus`, rama `feat/bohemian-orca-ade`) — ADE 100% Rust Zero-Trust (`D-01`..`D-27`)
> - **`corvus-orca`** (`/home/sami/Escritorio/proyectos/corvus-orca`, rama `feat/corvus-bohemian`) — Fork experimental Electron/React/Tailwind v4 alineado con la estética Bohemian y puenteado por MCP a `corvusd`

Este estudio sintetiza la arquitectura interna de **`stablyai/orca`** frente a **`corvus`**, documentando tanto las capacidades de experiencia ADE que `corvus` adopta en su interfaz y flujo de trabajo como los invariantes Zero-Trust que `corvus` mantiene como ventaja estructural irrenunciable.

---

## 1. Mapa Estructural de `stablyai/orca`

`stablyai/orca` es un IDE/ADE de escritorio basado en **Electron 45 (`45.4.1`)**, **React + Tailwind CSS v4**, **Node `v24.22.3` / Bun `1.4.4` / pnpm `12.18.0`** y un daemon de procesos PTY propio (`@orca/process-host` + `orcad`).

| Capa en `corvus-orca` | Directorios clave | Responsabilidad principal |
| :--- | :--- | :--- |
| **Proceso Principal (Main)** | `src/main/{git,workspaces,runtime,agent-launch,agent-hooks,mcp-servers,bots,ai-vault,browser,github,linear,skills,daemon,orcad,ssh}` | Gestión de worktrees, SQLite de orquestación, lanzamiento BYOA, hooks, `BotToolRelay`, CDP proxy, secretos OS (`safeStorage`) y daemon PTY |
| **Contratos Compartidos** | `src/shared/{worktree,folder-workspaces,orchestration,sidebar-list,bots,agent-launch,plugins,terminal-themes,settings}` | Modelos de dominio, esquemas de temas de plugin, algoritmo `smart-attention`, reglas de *Needs You* y catálogo TUI |
| **Interfaz Renderer (React)** | `src/renderer/src/{app-shell,components,lib,assets/main.css}` | Titlebar, barra lateral de flota, *Jump Palette* (`Ctrl+K`), chat estructurado vs terminal PTY, diff/commit/PR, onboarding y Design Mode |
| **CLI y Daemon Headless** | `src/cli/`, `src/main/orcad/`, `src/packages/process-host/` | Comandos `--json` (`orca agent-context`, `orca mcp exec/connect`), servidor headless `orcad` y hosting aislado de PTY |
| **Plugins de Lanzamiento** | `resources/plugins/launch/` | Temas integrados (`bundled-plugins.json`, verificación por `contentHash` SHA-256) bajo `publisher: "stablyai"` |

---

## 2. Capacidades ADE Insignia de Orca

### 2.1 Git Worktrees Paralelos, Pool Pre-calentado y Folder Workspaces

1. **Pool Pre-calentado de Worktrees (`src/main/workspaces/creation/preparation/worktree-create-preparation.ts`)**:
   - Orca prepara en segundo plano checkouts limpios/desacoplados y los reorienta al instante al crear una nueva tarea (`consumePreparedWorktreeCreate`), eliminando la latencia de clonación o `git worktree add` en repositorios grandes.
   - `src/main/git/worktrees/creation/worktree-add.ts` registra el linaje `branch.<name>.base`, asigna nombres legibles (`src/shared/worktree/naming/marine-creatures.ts`) y admite *sparse checkout*.
2. **Folder Workspaces de Primera Clase (`src/shared/folder-workspaces/folder-workspaces.ts`, `src/main/ipc/worktrees/create/folder-workspace-creation.ts`)**:
   - Los directorios que no son repositorios Git (`isFolderRepo`) se tratan como espacios de trabajo válidos de primer nivel, permitiendo trabajar sobre carpetas locales o subrepositorios hijos (`src/shared/folder-workspace-child-worktrees.ts`) sin bloquear el arranque de sesión.
3. **Hooks Declarativos y Limpieza Automática**:
   - `src/main/workspace-hooks/hooks.ts` ejecuta scripts `scripts.setup` y `scripts.archive` definidos en `orca.yaml` (junto con `defaultTabs`, `environmentRecipes` y `worktree.sharedDirectories`).
   - `src/main/workspaces/cleanup/workspace-cleanup-runner.ts` evalúa políticas horarias de retención y espacio en disco con modos `preview`, `run` y `report`.

### 2.2 Orquestación SQLite DAG + Mailbox + Leases + Crew/Worker Dock

Orca sustituye la coordinación ad-hoc en memoria por un motor persistente en `src/main/runtime/orchestration/db/schema/create-core-tables-sql.ts`:

| Tabla SQLite en Orca | Rol arquitectónico |
| :--- | :--- |
| `runs`, `tasks` | Grafo DAG con estados `pending \| ready \| dispatched \| completed \| failed \| blocked` |
| `dispatch_contexts` | Profundidad de anidamiento, linaje de reintentos y revocación de capacidades |
| `worker_dispatches` | Ciclo de vida del worker (`starting \| ready \| start_unknown \| failed \| succeeded \| stopping \| stop_unknown \| stopped \| abandoned`) |
| `worker_terminal_resources` | Custodia del PTY (`owned \| transferred \| user_owned \| external \| released`) y `resume_session` |
| `messages`, `deliveries` | Buzón tipado (`status \| dispatch \| worker_done \| merge_ready \| escalation \| handoff \| decision_gate \| question \| heartbeat`) |
| `mutation_receipts` | Recibos auditables de convergencia y cambios de estado |

- **`coordinator/coordinator.ts` y `coordinator-dag-convergence.ts`**: reconcilian correo no leído, *decision gates*, escalaciones y *circuit breakers* para despachar tareas listas en `local-worker-start.ts` (`new-child` o `new-top-level`) o federarlas vía `federation/federation-runtime.ts`.
- **Crew y Worker Dock (`crew/crew-read-model.ts`, `src/shared/orchestration/dock/worker-dock.ts`)**: proyectan relaciones `managedBy | managing | talkingWith`, contadores `{ agents, needsYou }` y una tira inferior viva con estados (`starting|running|waiting|saving|failed|unexpected|stopping|unavailable|needs-you|idle|coordinator`) e informes Markdown adjuntos.

### 2.3 Bots, Smart Attention en 5 Niveles y Plegado "Needs You"

1. **Ordenación Smart Attention (`src/shared/sidebar-list/sorting/smart-attention.ts`)**:
   - Clasifica todos los workspaces en **5 niveles de prioridad**:
     1. **`Needs You`** (`blocked | waiting | permission`)
     2. **`Done` reciente** no inspeccionado aún
     3. **`Working`** (ejecución activa)
     4. **`Unverifiable`** (evidencia obsoleta con PTY vivo)
     5. **`Idle`**
   - Se alimenta tanto de eventos explícitos de *hooks* como de heurísticas de pantalla/título en `agent-state-rules/agent-state-rules-engine.ts`.
   - `worktree-status-rollup.ts` unifica señales con precedencia estricta: `permission > failed > working > monitoring > unconfirmed > interrupted > done`.
2. **Bots y Bandeja `Needs You` (`src/main/bots/`, `src/shared/bots/needs-you-fold.ts`)**:
   - `bot-controller.ts` crea hogares de bot con `SOUL.md`, `MEMORY.md` y espacios ocultos `Bots`.
   - `bot-items-schema.ts` y `bot-items-runtime.ts` persisten ítems (`planned|working|waiting|needs_you|done|canceled`) con `snoozedUntil`.
   - `needsYouFold` fija las aprobaciones primero en la parte superior del sidebar con un tope compacto (`NEEDS_YOU_CAP = 5`), mientras `bot-active-work.ts` inyecta resúmenes acotados `[Orca: your live work now...]` en cada turno.

### 2.4 Catálogo BYOA (44 TUI / 19 ACP), Hooks y Puente MCP (`BotToolRelay` + `.mcp.json` + `corvus mcp stdio`)

1. **Lanzamiento Unificado de Agentes (`src/shared/agent-launch/`, `src/main/acp/`)**:
   - **44 agentes TUI** catalogados en `tui-agent.ts` (`claude`, `claude-agent-teams`, `codex`, `opencode`, `opencode2`, `antigravity` [`agy`], `pi`, `omp`, `grok`, `cursor`, `droid`, `amp`, `copilot`, `hermes`, `kimi`, `kiro`, `goose`, `cline`, `devin`, `jcode`, `qwen-code`, etc.) con estrategias explícitas de inyección de prompt (`argv`, `flag-prompt`, `flag-prompt-interactive`, `flag-interactive`, `stdin-after-start`, `hermes-query`), verificación previa (`agent-cli-version-probe.ts`) y confianza de workspace (`agent-workspace-trust.ts`).
   - **19 agentes ACP + runtimes nativos** (`STRUCTURED_AGENT_RUNTIME_CATALOG`: `pi` RPC, `codex`, `claude` SDK y 19 especificaciones en `ACP_LAUNCH_SPECS` incluyendo `agy acp`, `opencode`, `grok`, `cursor`, `hermes`, `copilot`, `cline`, `devin`, etc.). `decideAgentLaunchMode` y `executeAgentLaunch` degradan limpiamente a PTY si el modo estructurado falla (`AgentLaunchStructuredSessionRefusedError`).
2. **Hooks por CLI (`src/main/agent-hooks/`)**:
   - `MANAGED_AGENT_HOOK_INSTALLERS` cubre **22 destinos**, enviando telemetría HTTP a `AgentHookServer` con respaldo `OSC 7501` (`program-status`).
   - Únicamente Claude en POSIX espera respuesta bloqueante `x-orca-hook-decision: claude-pre-tool-use-v1` (presupuesto de 6 s) para denegar o reescribir parámetros; los demás agentes operan en modo solo-observación.
3. **Infraestructura MCP de Orca y Conexión con `corvus mcp stdio`**:
   - **Activación y almacenamiento**: `ORCA_MCP_SERVERS=1` (`mcp-servers-feature.ts`), `.mcp.json` a nivel de repositorio para Claude Code, tienda global en `<userData>/mcp-servers/.orca/bot-tools.json`, credenciales selladas en `~/.orca/bot-tool-credentials/<sha256>.json` y relay loopback `BotToolRelay` (`127.0.0.1` + `NO_PROXY`). Los servidores stdio con `sharedProcess: true` reutilizan una sola instancia vía `SharedMcpProcesses` y `@modelcontextprotocol/sdk` (`StreamableHTTPServerTransport`).
   - **Compatibilidad directa con `corvus`**: [`crates/corvus-orchestrator/src/mcp.rs`](../crates/corvus-orchestrator/src/mcp.rs) y `corvus [--socket <PATH>] mcp stdio` (`crates/corvus-cli/src/main.rs`) implementan JSON-RPC 2.0 (`protocolVersion: "2024-11-05"`) por `stdin`/`stdout` con logs exclusivamente en `stderr`, exponiendo **6 herramientas** (`corvus_memory_query`, `corvus_memory_add`, `corvus_skill_list`, `corvus_skill_run`, `corvus_diff_get`, `corvus_checkpoint_create`) y **2 recursos** (`corvus://memory/stats`, `corvus://skills/active`).
   - **Precondición operativa**: `IpcClient::send` no arranca `corvusd` automáticamente; el socket `$XDG_RUNTIME_DIR/corvus/corvusd.sock` (o `/tmp/corvus-{uid}/corvusd.sock`) debe estar activo (`corvus daemon start` o `corvus-desktop`). Registrado en `corvus-orca/.mcp.json` (`"corvus": { "type": "stdio", "command": "corvus", "args": ["mcp", "stdio"] }`) y documentado para `mcpServers.add` (`sharedProcess: true`).

### 2.5 Handoff Chat ↔ Terminal, Diff + AI Commit/PR, Jump Palette y Design Mode

1. **Handoff Bidireccional Chat ↔ Terminal (`src/main/agent-launch/`, `src/main/ai-vault/`)**:
   - `agent-launch-handoff-card.ts` inserta tarjetas clicables `agent-handoff` en el chat.
   - **Chat → Terminal**: `NativeChatResumeInCliButton.tsx` (`structured-chat-cli-fork.ts` + `ai-vault-resume.ts`) bifurca la conversación estructurada hacia un PTY interactivo.
   - **Terminal → Chat**: `TerminalPaneResumeInChatButton.tsx` (`cli-chat-resume-run.ts`) adopta el `providerSessionId` del CLI en una sesión estructurada, exportando snapshots aislados para agentes respaldados por BD (`opencode`/`hermes` vía `session-handoff-snapshot.ts`).
2. **Source Control, Diff Review y Composición AI de Commit/PR**:
   - `status-read.ts` (porcelain + ahead/behind + conflictos), `diff-result.ts` (guardas de binarios, PDF y diffs grandes), `commit-changes.ts`, `hosted-review-creation.ts` (GitHub, GitLab, Bitbucket, Azure DevOps, Gitea y stacked PRs) y `source-control-text-generation-requests.ts` para redactar mensajes de commit, títulos/cuerpos de PR y nombres de rama a partir del diff.
   - En UI: `CombinedDiffToolbar`, `CommitMessageComposer` (botón Sparkles inline para generación/cancelación AI) y `CreateHostedReviewComposer` (confirmación explícita, nunca auto-push).
3. **Jump Palette (`Ctrl+K`) y Design Mode Visual**:
   - `WorktreeJumpPalette.tsx` (`WorktreeJumpPaletteSurface`) ofrece búsqueda difusa, filtros por ámbito, navegación con teclado (`↑↓`, `Enter`, `Esc`, `Tab`) y atajos visibles.
   - `src/main/browser/` (`browser-backend.ts`, `browser-grab-session-controller.ts`, `browser-grab-payload.ts`, `cdp-ws-proxy.ts`, `BrowserAnnotateToolPalette`) embebe Electron `WebContents` y un selector de elementos DOM que captura selector, componente React, `sourceFile`, ARIA, rectángulos y 16 `computedStyles` sanitizados (`clampGrabPayload`).
4. **Daemon PTY Seguro, `orcad` y Relay Móvil**:
   - `daemon-entry.ts` protege la propiedad del socket mediante archivo temporal `.p<hex>` + `link()` atómico + sonda de vida + `rename()`, grupos de proceso/cgroup y reproducción de scrollback con checkpoints. `MobileCloudRelay` / `MobileDesktopRelay` (`PairingRelay`) delegan sesiones completas al móvil sobre canales E2EE mediados por relay.

### 2.6 Arquitectura de Temas Plugin y Reglas Oxlint en `corvus-orca`

- **Temas acoplados (`App` + `Terminal`)**: `PLUGIN_APP_THEME_TOKENS` (75 tokens CSS admitidos) y `TERMINAL_COLOR_KEYS`.
- **Validación automática de contraste (`plugin-theme-contrast-rules.ts`, `plugin-monaco-theme.ts`)**: `safePluginThemeTokens` exige **`>= 4.5:1`** en pares de texto (incluido `--muted-foreground` sobre `--background`, `--card`, `--editor-surface` y `--muted`), `>= 2:1` en anillos de foco y `>= 0.05` de opacidad en bordes; cualquier token que incumpla se descarta silenciosamente hacia los valores base de `main.css`. `derivePluginMonacoTheme` impone `MIN_SYNTAX_CONTRAST = 3`.
- **Política de plugins integrados**: `plugin-bundled-bootstrap.ts` solo auto-aprueba plugins cuyo `publisher` sea exactamente `stablyai` (`OFFICIAL_PLUGIN_PUBLISHER`), validando en arranque y empaquetado (`verify-packaged-plugin-resources.cjs`) el `contentHash` SHA-256 determinista calculado con `hashPluginTree`.
- **Reglas estáticas de diseño (`config/oxlint-design-system.json`)**: `shadcn/no-restyle`, `shadcn/no-raw-colors` y `shadcn/require-static-classes`.

---

## 3. Comparativa de Seguridad y Arquitectura: Orca vs Corvus Zero-Trust

```mermaid
flowchart LR
    subgraph Orca["stablyai/orca (Electron + Node + orcad)"]
        OUI["React + Tailwind v4"] --> OMain["Electron Main (Host OS)"]
        OMain --> OGit["Git CLI / Worktrees directo en host"]
        OMain --> OCli["44 TUI / 19 ACP en PTY host"]
        OMain --> OSec["safeStorage / GH_TOKEN env / BotToolRelay"]
        OMain --> ORelay["MobileCloudRelay (broker E2EE)"]
    end

    subgraph Corvus["corvus (100% Rust Zero-Trust, D-01..D-27)"]
        CUI["corvus-desktop (GTK3/WebKit2GTK + egui)"] -->|"Unix Socket + SO_PEERCRED"| CDaemon["corvusd Daemon"]
        CDaemon --> CGit["corvus-git (host: worktrees + shadow refs)"]
        CDaemon --> CBwrap["corvus-sandbox: bwrap (SIN .git padre, --unshare-net)"]
        CDaemon --> CVault["SecretVault (zeroize) + EgressProxy (CORVUS_SECRET_*)"]
        CDaemon --> CGraph["corvus-graph (SQLite FTS5 + petgraph + Obsidian) + corvus-system1"]
        CDaemon --> CWasm["corvus-skills: SHA-256 + scanner + cuarentena + wasmtime"]
        CDaemon --> CRemote["corvus-remote opt-in (X25519 + HKDF + ChaCha20-Poly1305)"]
        CDaemon -->|"corvus mcp stdio (JSON-RPC 2.0)"| OMain
    end
```

| Eje arquitectónico | `stablyai/orca` (upstream `f0ddb49`) | `corvus` (D-01 a D-27) | Evaluación y decisión para `corvus` |
| :--- | :--- | :--- | :--- |
| **Aislamiento de ejecución y `.git` padre** | Ejecuta herramientas y Git en host; `bwrap` aparece únicamente empaquetado dentro de `codex-managed-runtime.ts`. | `LinuxBwrapSandbox` (`build_bwrap_argv`) monta solo el worktree y rutas de sistema/toolchain validadas (`validate_extra_ro_bind`), **excluyendo siempre el `.git` padre** y aplicando `--unshare-net` por defecto (`D-14`, `D-21`). | **Mantener superioridad de `corvus`**: previene RCE vía `.git/hooks/*` del host y corrupción transversal de ramas. |
| **Gestión de secretos y red** | `gh auth token` inyecta `GH_TOKEN`/`GITHUB_TOKEN` en procesos hijo (`buildBoundGhChildEnv`); `ElectronSecretStore` usa `safeStorage` (degrada a `basic_text` en Linux sin keyring); `BotToolRelay` solo media herramientas HTTP MCP de bots. | `SecretVault` protegido con **`zeroize`** en RAM; el LLM y el sandbox reciben únicamente placeholders opacos `CORVUS_SECRET_*` que `EgressProxy` sustituye en vuelo solo para `allowed_hosts` (`D-14`, `D-24`). | **Mantener arquitectura *secretless* de `corvus`**: cero secretos reales en el entorno del agente o del LLM. |
| **Memoria agéntica y aprendizaje** | `src/main/memory/` recopila telemetría de RAM/CPU del sistema operativo; `src/main/ai-vault/` indexa transcripciones de sesión (SQLite `0o700` v10) para búsqueda y reanudación. | `corvus-graph` implementa Context Graph Temporal (SQLite FTS5 + `petgraph`/PPR, 4 vistas `Jev-Mem`, `valid_from`/`valid_to`, aislamiento 2 capas `Project`/`Global` sanitizado y bóveda Obsidian bidireccional) (`D-02`, `D-10`, `D-12`). | **Exponer `corvus_memory_*` vía `corvus mcp stdio`** para enriquecer sesiones en `corvus-orca` con memoria semántica y Obsidian. |
| **Triaje y decisión local** | `smart-attention.ts` + `agent-state-rules-engine.ts` aplican reglas JSON y estado de hooks sin aprendizaje entrenable. | `corvus-system1` (`DecisionPlane` con Feature Hashing FNV-1a + SGD + Brier Score) opera 100% offline, sin generación libre, entrenándose con aprobaciones en 1 tecla del Inbox (`D-11`, `D-13`). | **Combinar ambos**: adoptar la agrupación visual *Needs You* de Orca alimentada por el Inbox y `System-One` de `corvus`. |
| **Skills y cadena de suministro** | `src/main/skills/` verifica SHA-256 de archivos descargados y despliega prompts de forma atómica en 26+ carpetas de agentes, sin escáner ni cuarentena ni sandbox de ejecución. | `corvus-skills` exige `skill.toml`+`SKILL.md`, pinning SHA-256, escáner anti-injection (`UNICODE_HIDDEN_BIDI`, `PROMPT_INJECTION`, `SECRET_EXFILTRATION_OR_RCE`), cuarentena obligatoria (`SkillStatus::Quarantined`) y runtime WASM `wasmtime` con `consume_fuel`, `StoreLimits` y 0 host imports (`D-15`, `D-20`). | **Mantener pipeline Zero-Trust de `corvus`** y exponer `corvus_skill_list`/`corvus_skill_run` por MCP. |
| **Acceso remoto y E2EE** | `MobileCloudRelay` / `MobileDesktopRelay` proporcionan control móvil amplio mediante relay en la nube. | `corvus-remote` implementa gateway estrictamente *opt-in* (`--remote-bind`), claves `X25519` + `HKDF-SHA256` + `ChaCha20-Poly1305` con AAD, SQLite `0o600` (`remote.db`) y control anti-replay (`seq > last_seq`) (`D-25`). | **Conservar `--remote-bind` opt-in sin relay obligatorio**, documentando la posible extensión E2EE a sesiones remotas sin perder `bwrap`. |
| **Superficie Desktop / UI** | Electron 45 + React 19 + Tailwind v4: altísima riqueza visual y catálogo de 44 TUI / 19 ACP, a costa de mayor huella RAM/V8. | `corvus-desktop` 100% Rust (GTK3/WebKit2GTK + PWA endurecida en `web.rs`/`web_security.rs` + `--native` `eframe/egui`), token CSPRNG, `Host`/`Origin` validation y cero dependencias Node en runtime (`D-01`, `D-23`, `SEC-01`..`SEC-06`). | **Convergencia dual**: llevar los patrones UX ganadores de Orca a `corvus-desktop` y conectar `corvus-orca` como cliente opcional sobre `corvus mcp stdio`. |

---

## 4. Patrones Adoptados y Matriz de Paridad Dual

### 4.1 Adopción en `corvus` (rama `feat/bohemian-orca-ade`)

1. **Sistema de Diseño Bohemian (6 Tonalidades + Emblema Raven)**: especificado en [`DESIGN.md`](../DESIGN.md), vectorizado en [`crates/corvus-desktop/assets/corvus-logo.svg`](../crates/corvus-desktop/assets/corvus-logo.svg), implementado en `theme.rs` (con alias serde de retrocompatibilidad para configuraciones TOML/JSON legadas y fuentes editoriales `LiberationSerif`/`DejaVuSerif`) y aplicado en `studio_ui.html` + `PWA_MANIFEST`.
2. **Worktree Fleet + Cola Pinned "Needs You"**: la barra lateral agrupa los bloqueos pendientes del Inbox (`System-One`) y sesiones en espera arriba bajo *Needs You*, distinguiendo explícitamente *Git Worktrees* frente a *Folder Workspaces* (`workspaceIsGit`) con insignias de estado unificadas.
3. **Conciencia de Folder Workspaces sin Romper `bwrap`**: visibilidad clara de carpetas no-Git en el Studio manteniendo la política Zero-Trust para ejecución sandbox y creación explícita de worktrees.
4. **Conmutador Rápido Chat ↔ Terminal/Sandbox**: acceso en un clic entre el flujo editorial `.chat-turn` y la consola Sandbox/BYOA en el dock inferior preservando `session_id` y contexto de diff.
5. **Diff Review + AI Commit / Draft PR Composer**: vista de archivos modificados + toggle unificado/dividido + anotaciones en línea (`diff_annotations`), acompañada de un compositor de mensaje de commit y borrador de PR enrutado únicamente bajo confirmación explícita del usuario por `GitHubConnector` (*secretless*, sin auto-push).
6. **Jump Palette Filtrable (`Ctrl+K`)**: búsqueda difusa con píldoras de filtro (*Todo / Worktrees / Sesiones / Diffs / Temas y Diseño*), navegación por teclado y cambio inmediato de los 6 temas Bohemian y 3 densidades.
7. **Design Mode Toolbar Cues**: controles flotantes compactos (`Pick Element`, `Copy Design Prompt`, `Enviar a Chat`) integrados con `CdpClient` loopback-first.

### 4.2 Adopción en `corvus-orca` (rama `feat/corvus-bohemian`)

1. **Identidad Bohemian y Privacidad del Fork**: `package.json` con `"private": true`, logo Raven sin `filter: invert(1)` en modo claro, `main.css` con `:root` = *Bohemian Parchment* y `.dark` = *Bohemian Espresso*, más el plugin integrado `stablyai.orca-corvus-bohemian-themes` (6 temas App + 6 temas Terminal) verificado con `safePluginThemeTokens` (`>= 4.5:1`) y `contentHash` SHA-256.
2. **Puente Zero-Trust vía `corvus mcp stdio`**: registro en `.mcp.json` y documentación en `docs/CORVUS_METHODOLOGY.md` (`ORCA_MCP_SERVERS=1` / `mcpServers.add` con `sharedProcess: true`) para que los agentes orquestados en `corvus-orca` consuman el Context Graph, skills WASM en cuarentena, diffs y checkpoints sombra de `corvusd`.
