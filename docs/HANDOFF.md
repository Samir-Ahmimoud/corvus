# Prompt de Continuidad (`HANDOFF.md`)

Este documento permite retomar el desarrollo de **`corvus`** (y su fork experimental paralelo **`corvus-orca`**) en cualquier nueva sesión o cambio de modelo sin perder contexto arquitectónico, reglas de seguridad ni convenciones del repositorio.

---

## 1. Estado actual de los Hitos (Hoja de Ruta D-17 + D-26/D-27)

| Hito / Fase | Alcance | Estado | Notas clave |
| :--- | :--- | :--- | :--- |
| **Hito 1** | Base segura ejecutable (Vertical Slice 1 / v0.1): Workspace Rust Edition 2024, `corvus-core`, `corvus-git` (worktrees + checkpoints sombra), `corvus-sandbox` (`bwrap` + proxy allowlist + bóveda `zeroize`), `corvus-llm` (`ContextCompiler` + Ollama `gemma4:e4b-it-qat` + runtime nativo), `corvus-daemon`, `corvus-cli` y `docs/` | **Completado y verificado** | Smoke test E2E real con `bwrap` + `gemma4:e4b-it-qat` (`5/5` en `corvus doctor`, checkpoint `0002-pre-write_file`, rollback a `0001-init`) |
| **Hito 2** | Memoria y Decisión Local (v0.2): `corvus-graph` (Context Graph Temporal SQLite + FTS5 + `petgraph`/PPR, 4 vistas `Jev-Mem`, invalidación temporal, evolución A-MEM, aislamiento 2 capas `MemoryScope`, sanitizador y bóveda Obsidian bidireccional), `corvus-system1` (Plano System-One 100% local/offline entrenable con Feature Hashing + SGD + Brier Score), `corvus memory`/`inbox`/`system1` y TUI Inbox con `[a]`/`[x]` en 1 tecla | **Completado y verificado** | `cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings` (0 warnings), `cargo test --workspace` (**88/88 tests OK**: core 5, git 7, sandbox 13, llm 12, graph 11, system1 8, daemon 12, cli 20) y E2E real con bóveda Obsidian + `gemma4:e4b-it-qat` + Inbox + System-One |
| **Hito 3** | Flota, Skills Zero-Trust y BYOA/MCP (v0.3): `corvus-skills` (`skill.toml` + `SKILL.md`, pinning SHA-256, escáner anti-injection, cuarentena + Inbox/System-One, generador desde grafo, runtime `wasmtime` fuel/memory limits), `corvus-orchestrator` (`ByoaAgentBackend` sobre `portable-pty`+`bwrap`, servidor MCP JSON-RPC 2.0 `corvus mcp stdio`, `FanOutRunner`, `DagEngine` TOML, `DiffAnnotation`), integración CLI/TUI de 4 pestañas (`Skills` + anotaciones Diff) | **Completado y verificado** | `cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings` (0 warnings), `cargo test --workspace` (**123/123 tests OK** en 10 crates) y E2E real con `wasmtime`, `bwrap`+PTY, MCP stdio, DAG TOML y `gemma4:e4b-it-qat` (Fan-Out + Diff Review) |
| **Hito 4** | Desktop Ejecutable Nativa + Adaptativa estilo VS Code / Remoto, CDP, Conectores Secretless, E2EE y Hardening Integral (v0.4): `corvus-desktop` (GTK3 + WebKit2GTK 4.1 vía `dlopen`, `--web`, `--bind`/`--token`, `--native` `eframe 0.37`), `corvus-integrations`, `corvus-remote` y [`SECURITY_AUDIT.md`](./SECURITY_AUDIT.md) | **Completado y verificado** | Base v0.4: `cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings` (0 warnings), `cargo test --workspace` (**185/185 tests OK** en 13 crates), `cargo build --workspace`, binarios en `~/.local/bin/{corvus,corvusd,corvus-desktop}` y E2E GTK3/WebKit2GTK |
| **Fase Bohemian + Paridad Orca ADE** | [`DESIGN.md`](../DESIGN.md) (6 tonalidades Bohemian + WCAG AA), [`corvus-logo.svg`](../crates/corvus-desktop/assets/corvus-logo.svg), `theme.rs` (`ThemePreset` + alias serde + `LiberationSerif`/`DejaVuSerif` + `contrasting_fg`), [`ORCA_ADE_STUDY.md`](./ORCA_ADE_STUDY.md), **D-26/D-27**, paridad UX Orca ADE en `studio_ui.html`/`web.rs` (`Needs You` + Worktree Fleet, Folder Workspace awareness, Chat↔Terminal switch, Diff + AI Commit/Draft PR, `Ctrl+K` Jump Palette, Design Mode toolbar) en `feat/bohemian-orca-ade`, y track paralelo `corvus-orca` (`feat/corvus-bohemian`) | **Completado y verificado en `corvus`** *(track `corvus-orca` paralelo)* | `cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings` (0 warnings), `cargo build -j 4 --workspace` OK, `cargo test -j 4 --workspace`: **209/209 tests OK** (`corvus-core` 8, `corvus-git` 7, `corvus-sandbox` 14, `corvus-llm` 17, `corvus-graph` 11, `corvus-system1` 8, `corvus-skills` 9, `corvus-orchestrator` 10, `corvus-integrations` 8, `corvus-remote` 8, `corvus-desktop` 48, `corvus-daemon` 27, `corvus-cli` 34), `JS_SYNTAX_OK` y Playwright Chromium headless (`1440×900`) sobre `/`, `/icon.svg`, `/manifest.json`, `BohemianEspresso` ↔ `BohemianParchment` y Jump Palette (`Ctrl+K`) |
| **Hardening Zero-Trust Post-Bohemian (`SEC-07`..`SEC-14`)** | Segunda auditoría integral y remediaciones (`C-01`..`C-08` + *defense-in-depth* en [`SECURITY_AUDIT.md`](./SECURITY_AUDIT.md)): XSS escaping + `script-src` con *nonce* por petición sin `'unsafe-inline'` (`script-src 'none'` en API), validación IPv4/IPv6 global anti-SSRF/DNS-rebinding + `NetworkPolicy` en `EgressProxy`/`HttpEndpoint`/`McpTransport::Http`, confinamiento de workspace y *allowlist* de 22 variantes en `/api/ipc`, Git hooks/config (`core.hooksPath=/dev/null`), `0o600` + redacción de headers en `ExtensionsManager::snapshot`, `Url::parse` + `Policy::none()` en OAuth, `tempfile::Builder` + permisos WebKit acotados en `webview_gtk.rs`, descarga streaming de skills, `SO_PEERCRED` UID check y rechazo de framing ambiguo en `RemoteGateway` | **Completado y verificado** | `cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings` (0 warnings), `cargo build -j 4 --workspace` OK, `cargo test -j 4 --workspace`: **232/232 tests OK** |
| **Terminal PTY, Previews Nativos e Iconos XDG (`D-28` / `SEC-15`)** | Pestaña de terminal interactiva `portable-pty` (`bash`/`pwsh`/`powershell.exe`, loopback-only `/api/terminal/*`), visores nativos de Markdown (+ *Split MD* e imágenes `/api/preview/asset`), HTML aislado (`/preview-doc/<grant>` con `CSP: sandbox` sin `allow-same-origin`), pestaña URL + `/api/system/open-url` e iconos XDG/hicolor Bohemian `{48,128,256,512}` + SVG; además de `linux-dev-sandbox.mjs`, X11 headless E2E y CDP Bohemian en `corvus-orca` | **Completado y verificado** | `cargo test -j 4 --workspace`: **236/236 tests OK** (`corvus-desktop` **58/58**), Playwright en vivo sobre Terminal/Markdown/HTML/URL (`SecurityError` verificado en aislamiento HTML), `--install-desktop`, `corvus mcp stdio`, y en `corvus-orca`: **9/10** *golden journeys* activos Linux OK (4 Windows omitidos, 1 conflicto host `/snap/bin/copilot`) + CDP dark/light `0` errores |

---

## 2. Comandos esenciales de Build, Test y Entorno

En este entorno, `cargo` y `rustc` viven en `$HOME/.cargo/bin`, y las herramientas JS de `corvus-orca` viven en `$HOME/.local/opt/node24/bin`, `$HOME/.bun/bin` y `$HOME/.local/bin`:

```bash
# 1. Compilar todo el workspace de corvus (13 crates, rama feat/bohemian-orca-ade)
export PATH="$HOME/.cargo/bin:$PATH" && cd /home/sami/Escritorio/proyectos/corvus && cargo build -j 4 --workspace

# 2. Ejecutar todos los tests del workspace (236/236 tests en 13 crates)
export PATH="$HOME/.cargo/bin:$PATH" && cd /home/sami/Escritorio/proyectos/corvus && cargo test -j 4 --workspace

# 3. Verificar Clippy estricto (sin warnings) y formato
export PATH="$HOME/.cargo/bin:$PATH" && cd /home/sami/Escritorio/proyectos/corvus && cargo fmt --all --check && cargo clippy --workspace --all-targets -- -D warnings

# 4. Comprobar dependencias externas del runtime Linux y arrancar app desktop desde PATH
which bwrap git ollama corvus corvus-desktop
ollama list
corvus desktop .

# 5. Track paralelo corvus-orca (rama feat/corvus-bohemian, puente MCP sobre corvus mcp stdio)
export PATH="$HOME/.local/opt/node24/bin:$HOME/.bun/bin:$HOME/.local/bin:$HOME/.cargo/bin:$PATH"
cd /home/sami/Escritorio/proyectos/corvus-orca && git status -sb
```

> **Nota sobre tests**: respetar la regla estricta de **no mutar variables de entorno globales** en tests (`std::env::set_var` es `unsafe` en Rust Edition 2024 y provoca condiciones de carrera entre tests paralelos). Para el puente `corvus mcp stdio`, `corvusd` debe estar escuchando previamente en `$XDG_RUNTIME_DIR/corvus/corvusd.sock`.

---

## 3. Rutas clave de los repositorios

### 3.1 Workspace `corvus` (`/home/sami/Escritorio/proyectos/corvus`, rama `feat/bohemian-orca-ade`)

| Ruta | Propósito |
| :--- | :--- |
| [`Cargo.toml`](../Cargo.toml) | Manifiesto raíz del workspace (`edition = "2024"`, 13 crates, dependencias y lints compartidos) |
| [`DESIGN.md`](../DESIGN.md) | Especificación oficial del **Sistema de Diseño Bohemian** (6 tonalidades, tokens Rust/`studio_ui.html`/Tailwind v4, tipografía editorial serif, radios orgánicos, WCAG AA y marca Corvus Raven) |
| [`crates/corvus-core/`](../crates/corvus-core/Cargo.toml) | Errores, tipos, políticas, protocolo IPC (`default_vault_path`, `default_skills_dir`) y `traits` portables |
| [`crates/corvus-git/`](../crates/corvus-git/Cargo.toml) | Gestión de Git *worktrees*, *checkpoints* sombra y *diffs* |
| [`crates/corvus-sandbox/`](../crates/corvus-sandbox/Cargo.toml) | Sandbox Linux (`bwrap` + `build_bwrap_argv`), proxy HTTP *allowlist* y bóveda *Secretless* (`zeroize`) |
| [`crates/corvus-llm/`](../crates/corvus-llm/Cargo.toml) | Compilador de Contexto (`CapabilityProfile`), proveedor Ollama (`gemma4:e4b-it-qat`) y runtime nativo |
| [`crates/corvus-graph/`](../crates/corvus-graph/Cargo.toml) | Context Graph Temporal SQLite + FTS5 + `petgraph`/PPR, 4 vistas `Jev-Mem`, sanitizador 2 capas y bóveda Obsidian |
| [`crates/corvus-system1/`](../crates/corvus-system1/Cargo.toml) | Plano System-One 100% local y offline entrenable (Feature Hashing + SGD + Brier Score) |
| [`crates/corvus-skills/`](../crates/corvus-skills/Cargo.toml) | Registro Zero-Trust (`LocalSkillRegistry`), formato `skill.toml`+`SKILL.md`, pinning SHA-256, escáner anti-injection y sandbox `wasmtime` |
| [`crates/corvus-orchestrator/`](../crates/corvus-orchestrator/Cargo.toml) | Adaptadores BYOA PTY+`bwrap`, servidor MCP JSON-RPC 2.0 (`corvus mcp stdio`), `FanOutRunner`, `DagEngine` TOML y `format_review_prompt` |
| [`crates/corvus-integrations/`](../crates/corvus-integrations/Cargo.toml) | Design Mode sobre CDP (`CdpClient`) y conectores *secretless* `GitHubConnector` y `LinearConnector` |
| [`crates/corvus-remote/`](../crates/corvus-remote/Cargo.toml) | Acceso remoto y alertas móviles E2EE (`IdentityKeypair`, `RemoteManager`, `RemoteGateway`) |
| [`crates/corvus-desktop/`](../crates/corvus-desktop/Cargo.toml) | Binario `corvus-desktop`: ventana GTK3 + WebKit2GTK (`webview_gtk.rs`), emblema [`corvus-logo.svg`](../crates/corvus-desktop/assets/corvus-logo.svg) + PNGs `{48,128,256,512}`, terminal PTY (`terminal.rs`, `views/terminal.rs`), temas Bohemian (`theme.rs`), Workbench Web/PWA con previews aislados (`web.rs`, `web_security.rs`, `studio_ui.html`) y modo `--native` (`eframe`/`egui 0.37`) |
| [`crates/corvus-daemon/`](../crates/corvus-daemon/Cargo.toml) | Binario `corvusd` (Unix Socket `SO_PEERCRED`, SQLite + `remote.db`, gestor de sesiones, Context Graph, System-One, Skills, MCP/BYOA, Orquestación, CDP, Conectores y Gateway E2EE `--remote-bind`) |
| [`crates/corvus-cli/`](../crates/corvus-cli/Cargo.toml) | Binario `corvus` (CLI `skill`/`byoa`/`fanout`/`dag`/`diff`/`mcp stdio`/`design`/`connector`/`remote`/`desktop` + TUI `ratatui` 4 pestañas) |
| [`docs/DECISIONS.md`](./DECISIONS.md) | Log maestro de decisiones validadas (**D-01 a D-28**) y registro de verificación |
| [`docs/ARCHITECTURE.md`](./ARCHITECTURE.md) | Arquitectura, diagramas Mermaid, diseño Bohemian, paridad ADE de Orca y modelo Zero-Trust |
| [`docs/ORCA_ADE_STUDY.md`](./ORCA_ADE_STUDY.md) | Estudio comparativo completo de `stablyai/orca` (`f0ddb491f81ec33df18f5ce62e294e8463ec3e55`) frente a `corvus` |
| [`docs/SECURITY_AUDIT.md`](./SECURITY_AUDIT.md) | Informe de auditoría integral de seguridad y privacidad en los 13 crates (`SEC-01`..`SEC-15`) |
| [`docs/rust-notes/`](./rust-notes/00-workspace-y-fundamentos.md) | Apuntes didácticos `00` a `04` basados en el código real de `corvus` |

### 3.2 Track paralelo `corvus-orca` (`/home/sami/Escritorio/proyectos/corvus-orca`, rama `feat/corvus-bohemian`)

- Fork privado (`"private": true`) de `stablyai/orca` desde upstream `f0ddb491f81ec33df18f5ce62e294e8463ec3e55`, adaptado al Sistema de Diseño Bohemian (`DESIGN.md`, `main.css`, plugin `resources/plugins/launch/stablyai.orca-corvus-bohemian-themes/`), con soporte de arranque Linux bajo AppArmor/SUID (`config/scripts/development/launch/linux-dev-sandbox.mjs`), fixture E2E X11 sobre Wayland (`electron-launch-args.ts`), y conectado a `corvusd` mediante `.mcp.json` (`corvus mcp stdio`) y `docs/CORVUS_METHODOLOGY.md`.

---

## 4. Prompt listo para copiar y pegar (Cambio de modelo / Nueva sesión — Post-Hito 4 / Bohemian & Orca ADE)

Copia y pega el siguiente bloque completo al comenzar una nueva conversación para mantener, auditar o evolucionar **`corvus`** y **`corvus-orca`**:

````markdown
Estamos manteniendo y evolucionando **`corvus`** en `/home/sami/Escritorio/proyectos/corvus` (rama `feat/bohemian-orca-ade`), un ADE (Agentic Development Environment) **100% Rust puro** (Rust Edition `2024`, `publish = false` en todos los crates, decisiones validadas **D-01 a D-28**), junto con su fork paralelo privado **`corvus-orca`** en `/home/sami/Escritorio/proyectos/corvus-orca` (rama `feat/corvus-bohemian`).

### Contexto obligatorio que debes leer primero
Antes de proponer o editar código, lee:
1. `Cargo.toml` y `DESIGN.md`
2. `docs/DECISIONS.md` (decisiones D-01 a D-28), `docs/ARCHITECTURE.md`, `docs/ORCA_ADE_STUDY.md` y `docs/HANDOFF.md`
3. `crates/corvus-core/src/{lib.rs,error.rs,types.rs,traits.rs,ipc.rs}`
4. Los módulos del subsistema que vayas a tocar (`corvus-desktop` [`theme.rs`, `terminal.rs`, `web.rs`, `studio_ui.html`, `corvus-logo.svg`], `corvus-integrations`, `corvus-remote`, `corvus-daemon`, `corvus-cli`, o en `corvus-orca`: `.mcp.json`, `DESIGN.md`, `docs/CORVUS_METHODOLOGY.md`, `src/renderer/src/assets/main.css`).

### Estado verificado actual (Hitos 1–4 + Bohemian/Orca ADE + D-28 + Hardening `SEC-01`..`SEC-15` en `corvus`)
- **13 crates** compilando y verificados en `feat/bohemian-orca-ade`:
  ```bash
  export PATH="$HOME/.cargo/bin:$PATH" && cd /home/sami/Escritorio/proyectos/corvus && cargo fmt --all --check && cargo clippy --workspace --all-targets -- -D warnings && cargo test -j 4 --workspace && cargo build -j 4 --workspace
  ```
- **236/236 tests aprobados** (`corvus-cli` 34, `corvus-core` 8, `corvus-daemon` 33, `corvus-desktop` 58, `corvus-git` 9, `corvus-graph` 11, `corvus-integrations` 8, `corvus-llm` 18, `corvus-orchestrator` 12, `corvus-remote` 10, `corvus-sandbox` 17, `corvus-skills` 10, `corvus-system1` 8; `0` doc-tests), `clippy -D warnings` con `0` advertencias y `cargo build -j 4 --workspace` limpio.
- **Sistema Bohemian, Terminal PTY & Previews Nativos verificados**:
  - `DESIGN.md` (6 tonalidades Bohemian: `BohemianEspresso`, `BohemianTerracottaDusk`, `BohemianVelvetIndigo`, `BohemianParchment`, `BohemianSageStudio`, `BohemianOchreSun`), `crates/corvus-desktop/assets/corvus-logo.svg` + `{48,128,256,512}.png` (iconos XDG `corvus-ade` + `StartupWMClass=corvus-ade`), `terminal.rs` (`portable-pty` `bash`/`pwsh`), `theme.rs`, `studio_ui.html` y `web.rs` (`PWA_MANIFEST`, Terminal PTY en pestaña, Markdown + Split MD, HTML aislado en `/preview-doc/<grant>`, URL viewer, `Needs You` + Worktree Fleet, Jump Palette `Ctrl+K`, `100%` cobertura `data-act`, `0` handlers inline).
  - Verificación en vivo de `corvus-desktop --web` con CSP Nonce y Playwright Chromium headless (`1440×900`): `GET /` emite `script-src 'self' 'nonce-...'` sin `'unsafe-inline'`, `/preview-doc/<grant>` aísla HTML en origen opaco (`SecurityError` al leer `window.parent.sessionStorage`), Terminal `bash` interactiva funcional, Markdown/URL operativos y `0` errores de consola/página/CSP.
- Auditoría de seguridad integral vigente (`SEC-01`..`SEC-15` en [`docs/SECURITY_AUDIT.md`](./SECURITY_AUDIT.md)): ventana GTK3+WebKit2GTK ejecutable (`corvus desktop .`), loopback-only para `/api/terminal/*` y `/api/system/open-url`, aislamiento `/preview-doc/<grant>`, validación SSRF/DNS-rebinding, Git hooks deshabilitados, `SO_PEERCRED`, binarios en `~/.local/bin/{corvus,corvusd,corvus-desktop}` y puente `corvus mcp stdio` verificado.

### Reglas estrictas de trabajo (D-05 y calidad Rust)
- Mantener 100% Rust puro en `corvus` (D-01), `publish = false` (D-19) / `"private": true` en `corvus-orca`, y Linux-first detrás de `traits`.
- Conservar intactos todos los invariantes Zero-Trust (D-14/D-15/D-20/D-21/D-24/D-25): nunca montar `.git` padre en `bwrap`, nunca exponer secretos reales ni placeholders en salidas/LLM, `corvus-system1` 100% offline, skills externas confinadas tras cuarentena, CDP *loopback-first* por defecto, `studio_ui.html` sin `onclick=`/`alert()`/`prompt()`, sin *auto-push* en Diff/PR, y gateway E2EE estrictamente *opt-in* (`--remote-bind`) con anti-replay y BD `0o600`.
- No mutar variables de entorno globales en tests (`std::env::set_var` es unsafe en Edition 2024).
- Verificar `cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test -j 4 --workspace`, E2E reales y actualizar `docs/{DECISIONS,ARCHITECTURE,HANDOFF}.md` + `docs/rust-notes/` cuando aplique.
````
