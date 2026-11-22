# Prompt de Continuidad (`HANDOFF.md`)

Este documento permite retomar el desarrollo de **`corvus`** en cualquier nueva sesión o cambio de modelo sin perder contexto arquitectónico, reglas de seguridad ni convenciones del repositorio.

---

## 1. Estado actual de los Hitos (Hoja de Ruta D-17)

| Hito | Alcance | Estado | Notas clave |
| :--- | :--- | :--- | :--- |
| **Hito 1** | Base segura ejecutable (Vertical Slice 1 / v0.1): Workspace Rust Edition 2024, `corvus-core`, `corvus-git` (worktrees + checkpoints sombra), `corvus-sandbox` (`bwrap` + proxy allowlist + bóveda `zeroize`), `corvus-llm` (`ContextCompiler` + Ollama `gemma4:e4b-it-qat` + runtime nativo), `corvus-daemon`, `corvus-cli` y `docs/` | **Completado y verificado** | Smoke test E2E real con `bwrap` + `gemma4:e4b-it-qat` (`5/5` en `corvus doctor`, checkpoint `0002-pre-write_file`, rollback a `0001-init`) |
| **Hito 2** | Memoria y Decisión Local (v0.2): `corvus-graph` (Context Graph Temporal SQLite + FTS5 + `petgraph`/PPR, 4 vistas `Jev-Mem`, invalidación temporal, evolución A-MEM, aislamiento 2 capas `MemoryScope`, sanitizador y bóveda Obsidian bidireccional), `corvus-system1` (Plano System-One 100% local/offline entrenable con Feature Hashing + SGD + Brier Score), `corvus memory`/`inbox`/`system1` y TUI Inbox con `[a]`/`[x]` en 1 tecla | **Completado y verificado** | `cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings` (0 warnings), `cargo test --workspace` (**88/88 tests OK**: core 5, git 7, sandbox 13, llm 12, graph 11, system1 8, daemon 12, cli 20) y E2E real con bóveda Obsidian + `gemma4:e4b-it-qat` + Inbox + System-One |
| **Hito 3** | Flota, Skills Zero-Trust y BYOA/MCP (v0.3): `corvus-skills` (`skill.toml` + `SKILL.md`, pinning SHA-256, escáner anti-injection, cuarentena + Inbox/System-One, generador desde grafo, runtime `wasmtime` fuel/memory limits), `corvus-orchestrator` (`ByoaAgentBackend` sobre `portable-pty`+`bwrap`, servidor MCP JSON-RPC 2.0 `corvus mcp stdio`, `FanOutRunner`, `DagEngine` TOML, `DiffAnnotation`), integración CLI/TUI de 4 pestañas (`Skills` + anotaciones Diff) | **Completado y verificado** | `cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings` (0 warnings), `cargo test --workspace` (**123/123 tests OK** en 10 crates) y E2E real con `wasmtime`, `bwrap`+PTY, MCP stdio, DAG TOML y `gemma4:e4b-it-qat` (Fan-Out + Diff Review) |
| **Hito 4** | Desktop Ejecutable Nativa + Adaptativa estilo VS Code / Remoto, CDP, Conectores Secretless, E2EE y Hardening Integral (v0.4) | `corvus-desktop` (ventana ejecutiva nativa GTK3 + WebKit2GTK 4.1 vía `dlopen` en `webview_gtk.rs`, modo navegador/PWA `--web`, logo SVG [`corvus-logo.svg`](../crates/corvus-desktop/assets/corvus-logo.svg), Workbench Web/Remoto endurecido en `web.rs` + `web_security.rs` + `studio_ui.html` con árbol colapsable confinado, chat multimodal imágenes/archivos, toggle de tools y multiagente Plan→Exec→QA / Fan-Out, `--bind`/`--token` Servidor Linux ↔ Windows y `--native` `eframe 0.37`), `corvus-integrations`, `corvus-remote` y [`SECURITY_AUDIT.md`](./SECURITY_AUDIT.md) | **Completado y verificado** | `cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings` (0 warnings), `cargo test --workspace` (**185/185 tests OK** en 13 crates), `cargo build --workspace`, comandos globales en `~/.local/bin/{corvus,corvusd,corvus-desktop}` y E2E real de ventana GTK3/WebKit2GTK |

---

## 2. Comandos esenciales de Build, Test y Entorno

En este entorno, `cargo` y `rustc` viven en `$HOME/.cargo/bin`, por lo que conviene anteponer `PATH` en cada invocación de shell:

```bash
# 1. Compilar todo el workspace (13 crates)
export PATH="$HOME/.cargo/bin:$PATH" && cd /home/sami/Escritorio/proyectos/corvus && cargo build -j 4 --workspace

# 2. Ejecutar todos los tests del workspace (185 tests en 13 crates)
export PATH="$HOME/.cargo/bin:$PATH" && cd /home/sami/Escritorio/proyectos/corvus && cargo test -j 4 --workspace

# 3. Verificar Clippy estricto (sin warnings) y formato
export PATH="$HOME/.cargo/bin:$PATH" && cd /home/sami/Escritorio/proyectos/corvus && cargo fmt --all --check && cargo clippy --workspace --all-targets -- -D warnings

# 4. Comprobar dependencias externas del runtime Linux y arrancar app desktop desde PATH
which bwrap git ollama corvus corvus-desktop
ollama list
corvus desktop .
```

> **Nota sobre tests**: respetar la regla estricta de **no mutar variables de entorno globales** en tests (`std::env::set_var` es `unsafe` en Rust Edition 2024 y provoca condiciones de carrera entre tests paralelos).

---

## 3. Rutas clave del repositorio

| Ruta | Propósito |
| :--- | :--- |
| [`Cargo.toml`](../Cargo.toml) | Manifiesto raíz del workspace (`edition = "2024"`, 13 crates, dependencias y lints compartidos) |
| [`crates/corvus-core/`](../crates/corvus-core/Cargo.toml) | Errores, tipos, políticas, protocolo IPC (`default_vault_path`, `default_skills_dir`) y `traits` portables |
| [`crates/corvus-git/`](../crates/corvus-git/Cargo.toml) | Gestión de Git *worktrees*, *checkpoints* sombra y *diffs* |
| [`crates/corvus-sandbox/`](../crates/corvus-sandbox/Cargo.toml) | Sandbox Linux (`bwrap` + `build_bwrap_argv`), proxy HTTP *allowlist* y bóveda *Secretless* (`zeroize`) |
| [`crates/corvus-llm/`](../crates/corvus-llm/Cargo.toml) | Compilador de Contexto (`CapabilityProfile`), proveedor Ollama (`gemma4:e4b-it-qat`) y runtime nativo |
| [`crates/corvus-graph/`](../crates/corvus-graph/Cargo.toml) | Context Graph Temporal SQLite + FTS5 + `petgraph`/PPR, 4 vistas `Jev-Mem`, sanitizador 2 capas y bóveda Obsidian |
| [`crates/corvus-system1/`](../crates/corvus-system1/Cargo.toml) | Plano System-One 100% local y offline entrenable (Feature Hashing + SGD + Brier Score) |
| [`crates/corvus-skills/`](../crates/corvus-skills/Cargo.toml) | Registro Zero-Trust (`LocalSkillRegistry`), formato `skill.toml`+`SKILL.md`, pinning SHA-256, escáner anti-injection y sandbox `wasmtime` |
| [`crates/corvus-orchestrator/`](../crates/corvus-orchestrator/Cargo.toml) | Adaptadores BYOA PTY+`bwrap`, servidor MCP JSON-RPC 2.0, `FanOutRunner`, `DagEngine` TOML y `format_review_prompt` |
| [`crates/corvus-integrations/`](../crates/corvus-integrations/Cargo.toml) | Design Mode sobre CDP (`CdpClient`) y conectores *secretless* `GitHubConnector` y `LinearConnector` |
| [`crates/corvus-remote/`](../crates/corvus-remote/Cargo.toml) | Acceso remoto y alertas móviles E2EE (`IdentityKeypair`, `RemoteManager`, `RemoteGateway`) |
| [`crates/corvus-desktop/`](../crates/corvus-desktop/Cargo.toml) | Binario `corvus-desktop`: ventana ejecutiva nativa GTK3 + WebKit2GTK (`webview_gtk.rs`), Workbench Web/PWA Adaptativo endurecido (`web.rs`, `web_security.rs`, `studio_ui.html`), `--web` / `--bind` / `--token` y modo nativo `--native` (`eframe`/`egui 0.37`) |
| [`crates/corvus-daemon/`](../crates/corvus-daemon/Cargo.toml) | Binario `corvusd` (Unix Socket `SO_PEERCRED`, SQLite + `remote.db`, gestor de sesiones, Context Graph, System-One, Skills, MCP/BYOA, Orquestación, CDP, Conectores y Gateway E2EE `--remote-bind`) |
| [`crates/corvus-cli/`](../crates/corvus-cli/Cargo.toml) | Binario `corvus` (CLI `skill`/`byoa`/`fanout`/`dag`/`diff`/`mcp stdio`/`design`/`connector`/`remote`/`desktop` + TUI `ratatui` 4 pestañas) |
| [`docs/DECISIONS.md`](./DECISIONS.md) | Log maestro de decisiones validadas (D-01 a D-25) y registro de verificación |
| [`docs/ARCHITECTURE.md`](./ARCHITECTURE.md) | Arquitectura, diagramas Mermaid y modelo de seguridad Zero-Trust |
| [`docs/SECURITY_AUDIT.md`](./SECURITY_AUDIT.md) | Informe de auditoría integral de seguridad y privacidad en los 13 crates (`SEC-01`..`SEC-06`) |
| [`docs/rust-notes/00-workspace-y-fundamentos.md`](./rust-notes/00-workspace-y-fundamentos.md) | Apuntes didácticos 00: Cargo, workspace, `struct`, `enum`, `Result`, `trait` |
| [`docs/rust-notes/01-ownership-sandbox-async.md`](./rust-notes/01-ownership-sandbox-async.md) | Apuntes didácticos 01: ownership, `Arc<RwLock>`, `tokio`, `zeroize`, `SO_PEERCRED` |
| [`docs/rust-notes/02-grafos-sqlite-fts5-system1.md`](./rust-notes/02-grafos-sqlite-fts5-system1.md) | Apuntes didácticos 02: `petgraph`, FTS5, sanitización 2 capas, System-One y `PartialEq` vs `Eq` |
| [`docs/rust-notes/03-wasm-mcp-pty-orquestacion.md`](./rust-notes/03-wasm-mcp-pty-orquestacion.md) | Apuntes didácticos 03: `wasmtime` (*fuel*/`StoreLimits`), `portable-pty` + `bwrap`, MCP JSON-RPC 2.0, `JoinSet` y `toposort` |
| [`docs/rust-notes/04-desktop-egui-cdp-conectores-e2ee.md`](./rust-notes/04-desktop-egui-cdp-conectores-e2ee.md) | Apuntes didácticos 04: `eframe`/`egui 0.37`, `tokio-tungstenite` CDP, proxy *secretless* y criptografía E2EE `X25519` + `HKDF-SHA256` + `ChaCha20-Poly1305` |

---

## 4. Prompt listo para copiar y pegar (Cambio de modelo / Nueva sesión — Post-Hito 4 / v0.4)

Copia y pega el siguiente bloque completo al comenzar una nueva conversación para mantener, auditar o evolucionar **`corvus`** tras completar los 4 hitos del roadmap:

````markdown
Estamos manteniendo y evolucionando **`corvus`** en `/home/sami/Escritorio/proyectos/corvus`, un ADE (Agentic Development Environment) **100% Rust puro** (Rust Edition `2024`, `publish = false` en todos los crates, decisiones validadas **D-01 a D-25**).

### Contexto obligatorio que debes leer primero
Antes de proponer o editar código, lee:
1. `Cargo.toml`
2. `docs/DECISIONS.md` (decisiones D-01 a D-25), `docs/ARCHITECTURE.md` y `docs/HANDOFF.md`
3. `crates/corvus-core/src/{lib.rs,error.rs,types.rs,traits.rs,ipc.rs}`
4. Los módulos del subsistema que vayas a tocar (`corvus-integrations`, `corvus-remote`, `corvus-desktop`, `corvus-daemon`, `corvus-cli`, etc.).

### Estado verificado actual (Hitos 1, 2, 3 y 4 / v0.4 completados)
- **13 crates** compilando y verificados:
  ```bash
  export PATH="$HOME/.cargo/bin:$PATH" && cd /home/sami/Escritorio/proyectos/corvus && cargo fmt --all --check && cargo clippy --workspace --all-targets -- -D warnings && cargo test -j 4 --workspace
  ```
- **185/185 tests aprobados** (`corvus-core` 7, `corvus-git` 7, `corvus-sandbox` 14, `corvus-llm` 13, `corvus-graph` 11, `corvus-system1` 8, `corvus-skills` 9, `corvus-orchestrator` 9, `corvus-integrations` 8, `corvus-remote` 8, `corvus-desktop` 35, `corvus-daemon` 22, `corvus-cli` 34), `clippy -D warnings` con `0` advertencias y `cargo build --workspace` limpio.
- Auditoría de seguridad y app nativa verificadas: ventana GTK3+WebKit2GTK ejecutable (`corvus desktop .`), rechazo *fail-closed* sin `--token` fuera de loopback, permisos `0o700`/`0o600` en SQLite/TOML/WAV, confinamiento `/api/fs/*` + árbol colapsable `/api/fs/children`, cabeceras CSP/anti-CSRF, `studio_ui.html` sin `alert()`/`prompt()`/`onclick=` y binarios accesibles en `~/.local/bin` (`corvus`, `corvusd`, `corvus-desktop`) (ver [`docs/SECURITY_AUDIT.md`](./SECURITY_AUDIT.md)).
- E2E reales verificados en Hito 1–4: Ollama (`gemma4:e4b-it-qat`), `bwrap`, `wasmtime`, PTY BYOA, MCP stdio, Fan-Out, DAG TOML, `corvus-desktop --help`, Design Mode CDP HTTP+WebSocket, conectores GitHub vía `SecretVault`+`EgressProxy` sin fuga de secretos y `RemoteGateway` HTTP E2EE con alertas Inbox, emparejamiento temporal y revocación.

### Reglas estrictas de trabajo (D-05 y calidad Rust)
- Mantener 100% Rust puro (D-01), `publish = false` (D-19) y Linux-first detrás de `traits`.
- Conservar intactos todos los invariantes Zero-Trust (D-14/D-15/D-20/D-21/D-24/D-25): nunca montar `.git` padre en `bwrap`, nunca exponer secretos reales ni placeholders en salidas/LLM, `corvus-system1` 100% offline, skills externas confinadas tras cuarentena, CDP *loopback-first* por defecto y gateway E2EE estrictamente *opt-in* (`--remote-bind`) con anti-replay y BD `0o600`.
- No mutar variables de entorno globales en tests (`std::env::set_var` es unsafe en Edition 2024).
- Verificar `cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test -j 4 --workspace`, E2E reales y actualizar `docs/{DECISIONS,ARCHITECTURE,HANDOFF}.md` + `docs/rust-notes/` cuando aplique.
````
