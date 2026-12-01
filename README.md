# Corvus ADE

**Entorno de Desarrollo Agéntico (ADE) Zero-Trust, 100 % Rust, para orquestar agentes LLM sobre Git worktrees aislados.**

Corvus combina en una sola aplicación de escritorio un *workbench* tipo VS Code, un daemon persistente (`corvusd`), un sandbox `bwrap`, un Context Graph temporal, un plano de decisión local entrenable y un conjunto de integraciones (MCP, CDP, conectores GitHub/Linear, acceso remoto E2EE). Todo el estado vive en SQLite embebido y la comunicación entre procesos viaja por un Unix Domain Socket con `SO_PEERCRED`.

![Workbench principal de Corvus ADE](docs/images/workbench.png)

---

## Tabla de contenidos

- [Qué es Corvus](#qué-es-corvus)
- [Funcionalidades visibles](#funcionalidades-visibles)
- [Arquitectura](#arquitectura)
- [Instalación y compilación](#instalación-y-compilación)
- [Uso](#uso)
- [Flujo de trabajo típico](#flujo-de-trabajo-típico)
- [Seguridad Zero-Trust](#seguridad-zero-trust)
- [Sistema de diseño Bohemian](#sistema-de-diseño-bohemian)
- [Estado del proyecto y pruebas](#estado-del-proyecto-y-pruebas)
- [Nota de compatibilidad: ventana GTK/WebKit](#nota-de-compatibilidad-ventana-gtkwebkit)
- [Documentación adicional](#documentación-adicional)

---

## Qué es Corvus

Corvus nació como un **ADE personal** escrito íntegramente en Rust (Edition 2024) para trabajar con agentes de IA sin ceder el control del repositorio ni de los secretos. Sus principios de diseño son:

- **Aislamiento real:** cada sesión de agente corre en su propio *git worktree* dentro de un sandbox `bwrap` sin acceso al `.git` padre.
- **Secretless:** el LLM y el sandbox nunca ven credenciales; un proxy HTTP con *allowlist* inyecta los secretos en el último salto.
- **Local-first:** memoria, decisiones y skills se almacenan en SQLite embebido; el plano `System-One` entrena y decide offline.
- **Aprobación humana:** todo lo que el agente aprende pasa por un Inbox con atajos de teclado (`A` aprobar / `X` rechazar).
- **Auditable:** cada acción emite eventos JSON en un *event log* consultable desde la UI y la CLI.

---

## Funcionalidades visibles

### 1. Workbench con editor, chat y terminal

Editor con resaltado, guardado (`Ctrl+S`), *split* de paneles y un compositor de chat con proveedor/modelo, adjuntos de imagen/archivo, selección de *Tools* y voz (Whisper). La barra inferior muestra el worktree activo, el modelo y el estado Zero-Trust.

![Workbench con editor, chat y terminal](docs/images/workbench.png)

### 2. Sesiones y flota de worktrees

Cada sesión es un *git worktree* aislado con su modelo asignado. La barra lateral lista la flota activa, permite crear sesiones nuevas y buscar en el historial de chats y checkpoints.

![Sesiones y flota de worktrees](docs/images/sesiones-worktrees.png)

### 3. Control de cambios, diff y revisión

Diff visual unificado/split, anotaciones por línea, *Draft PR* con `GitHubConnector` (sin `push` automático) y generación de mensajes de commit con IA a partir del diff.

![Diff visual y revisión](docs/images/diff-revision.png)

### 4. Inbox Zero-Trust y System-One

Propuestas de aprendizaje (reglas, promociones a memoria global, skills en cuarentena) con su veredicto y la confianza calculada por el plano `System-One` local. Aprobación con un atajo.

![Inbox Zero-Trust y System-One](docs/images/inbox-system1.png)

### 5. Context Graph interactivo (bóveda Obsidian)

Grafo temporal de memoria con nodos `temporal`/`global`, sincronización bidireccional con una bóveda Obsidian en Markdown y creación manual de nodos.

![Context Graph interactivo](docs/images/context-graph.png)

### 6. Skills Zero-Trust y runtime WASM

Instalación de skills con *pinning* SHA-256 obligatorio, escáner anti-*prompt-injection*, cuarentena, auto-generación desde el Context Graph y ejecución aislada en `wasmtime` con *fuel metering*.

![Skills Zero-Trust y WASM](docs/images/skills-wasm.png)

### 7. Orquestación Fan-Out y pipelines DAG

Carreras paralelas *Best-of-N* sobre varios worktrees con distintos modelos y pipelines DAG declarativos en TOML ejecutados sobre una sesión aislada.

![Orquestación Fan-Out y DAG](docs/images/fanout-dag.png)

### 8. Design Mode CDP, conectores y acceso remoto E2EE

Inspección de interfaces vía Chrome DevTools Protocol confinada a loopback, conectores *secretless* a GitHub/Linear y emparejamiento de dispositivos móviles con `X25519` + `ChaCha20-Poly1305`.

![Design Mode CDP, conectores y remoto E2EE](docs/images/cdp-conectores-remoto.png)

### 9. Cuentas y modelos LLM

Soporte para Ollama local y proveedores frontier (OpenAI, Claude/Anthropic, Gemini, OpenRouter, OpenCode Zen, DeepSeek, Grok, xAI) con OAuth PKCE y almacenamiento local de tokens con permisos `0o600`.

![Cuentas y modelos LLM](docs/images/cuentas-modelos.png)

### 10. Tools personalizadas y servidores MCP

Registro de servidores MCP (Stdio o HTTP/SSE) con presets, importación de JSON estilo Claude Desktop/Cursor y herramientas propias ejecutadas en sandbox.

![Tools personalizadas y servidores MCP](docs/images/tools-mcp.png)

### 11. Configuración, temas y tipografía

Galería de las 6 tonalidades Bohemian, selección de fuente de UI/código, densidad y modelo predeterminado.

![Configuración y temas Bohemian](docs/images/configuracion-temas.png)

### 12. Terminal PTY y Sandbox

Terminal interactiva sobre PTY nativo con `Ctrl+C`, limpiar, copiar y reiniciar, además de pestañas de vista previa URL y consola Sandbox.

![Terminal PTY](docs/images/terminal-pty.png)

### 13. Paleta de comandos (`Ctrl+K`)

Búsqueda unificada de worktrees, sesiones, diffs, temas y acciones, con filtros por categoría y navegación por teclado.

![Paleta de comandos](docs/images/command-palette.png)

### 14. Event log, checkpoints y anotaciones

Panel inferior con el flujo de eventos JSON (`system_one_trained`, `inbox_proposal_created`, `memory_recorded`, `diff_updated`, …), checkpoints sombra y anotaciones del diff.

![Event log y checkpoints](docs/images/eventos-checkpoints.png)

### 15. Ayuda y conexión servidor ↔ Windows

Guía integrada para abrir el proyecto como en VS Code, servir la UI a un cliente Windows con token obligatorio y consultar los atajos de productividad.

![Ayuda y conexión remota](docs/images/ayuda.png)

---

## Arquitectura

El workspace agrupa **13 crates privados** (`publish = false`) alrededor de un núcleo de contratos y un daemon que orquesta el resto.

| Crate / Binario | Tipo | Responsabilidad |
| :--- | :--- | :--- |
| `corvus-core` | Librería | Tipos de dominio, errores, políticas, protocolo IPC y *traits* portables. |
| `corvus-git` | Librería | Worktrees aislados, checkpoints sombra, diffs y rollback sin ensuciar `git log`. |
| `corvus-sandbox` | Librería | `SandboxProvider` con `bwrap`, proxy HTTP *allowlist* y bóveda *secretless* (`zeroize`). |
| `corvus-llm` | Librería | Compilador de contexto por `CapabilityProfile` y adaptador `LlmProvider` (Ollama, frontier). |
| `corvus-graph` | Librería | Context Graph temporal (SQLite FTS5 + `petgraph`/PPR) y bóveda Obsidian bidireccional. |
| `corvus-system1` | Librería | Plano de decisión local offline (Feature Hashing + SGD + Brier Score). |
| `corvus-skills` | Librería | Registro Zero-Trust, pinning SHA-256, escáner y runtime WASM `wasmtime`. |
| `corvus-orchestrator` | Librería | BYOA sobre PTY + `bwrap`, servidor MCP, Fan-Out y motor DAG TOML. |
| `corvus-integrations` | Librería | Design Mode CDP y conectores GitHub/Linear gobernados por bóveda y proxy. |
| `corvus-remote` | Librería | Acceso remoto y alertas E2EE (`X25519` + `HKDF` + `ChaCha20-Poly1305`). |
| `corvus-desktop` | Binario | App nativa (GTK3 + WebKit2GTK, PWA/Web endurecido y modo `eframe`/`egui`). |
| `corvus-daemon` (`corvusd`) | Binario | Daemon persistente sobre Unix Socket, SQLite y orquestación de todos los subsistemas. |
| `corvus-cli` (`corvus`) | Binario | Cliente CLI (`clap`) y TUI (`ratatui`) para todas las capacidades. |

```mermaid
flowchart TD
    User["Usuario"] --> CLI["corvus (CLI + TUI)"]
    User --> Desktop["corvus-desktop (Workbench)"]
    Mobile["Móvil E2EE"] -->|"POST /v1/e2ee/command"| RemoteGw["RemoteGateway opt-in"]
    CLI -->|"JSON-lines por Unix Socket (SO_PEERCRED)"| Daemon["corvusd"]
    Desktop -->|"DesktopBridge por Unix Socket"| Daemon
    RemoteGw --> Daemon

    Daemon --> Core["corvus-core"]
    Daemon --> Db["SQLite embebido"]
    Daemon --> Git["corvus-git"]
    Daemon --> Llm["corvus-llm"]
    Daemon --> Sandbox["corvus-sandbox"]
    Daemon --> Graph["corvus-graph"]
    Daemon --> Sys1["corvus-system1"]
    Daemon --> Skills["corvus-skills"]
    Daemon --> Orch["corvus-orchestrator"]
    Daemon --> Integ["corvus-integrations"]
    Daemon --> Remote["corvus-remote"]

    Llm -->|"HTTP local"| Ollama["Ollama / proveedores frontier"]
    Sandbox -->|"bwrap aislado"| Worktree["Worktree de sesión"]
    Sandbox --> Vault["Bóveda Secretless"]
    Integ -->|"placeholders CORVUS_SECRET_*"| Proxy["Proxy HTTP Allowlist"]
    Graph -->|"Markdown bidireccional"| Obsidian["Bóveda Obsidian"]
```

El detalle completo (mapa de crates, flujo de un prompt, contratos IPC y decisiones de diseño) está en [`docs/ARCHITECTURE.md`](docs/ARCHITECTURE.md) y [`docs/DECISIONS.md`](docs/DECISIONS.md).

---

## Instalación y compilación

### Requisitos

- Linux (probado en kernel 7.x) con `git`, `bubblewrap` y, opcionalmente, `ollama`.
- Toolchain Rust con soporte Edition 2024.
- Para la ventana nativa: `libgtk-3.so.0` y `libwebkit2gtk-4.1.so.0` (se cargan por `dlopen`, sin cabeceras `-dev`).

### Compilar

```bash
cargo build --release
```

Los binarios quedan en `target/release/`: `corvus`, `corvusd` y `corvus-desktop`.

### Verificar el entorno

```bash
corvus doctor
```

Comprueba kernel, Git, `bwrap`, Ollama y el estado de `corvusd`:

```
[OK] Kernel Linux   | Linux 7.0.0-43-generic (x86_64)
[OK] Git            | git version 2.53.0
[OK] Sandbox bwrap  | bubblewrap 0.11.1 (prueba aislada OK)
[OK] Ollama LLM     | Activo en http://127.0.0.1:11434
[OK] Daemon corvusd | Activo v0.1.0 (socket /run/user/1000/corvus/corvusd.sock)
Resumen: 5/5 comprobaciones correctas.
```

---

## Uso

### Escritorio

```bash
corvus desktop .                 # ventana nativa (GTK/WebKit) o navegador de respaldo
corvus desktop --web .           # servidor Web/PWA en el navegador
corvus desktop --native .        # ventana ligera eframe/egui
corvus desktop --install-desktop # lanzador .desktop + icono SVG en Linux
```

Servidor remoto para conectar desde Windows (token obligatorio fuera de loopback):

```bash
corvus desktop --bind 0.0.0.0:7878 --token MI_CLAVE --no-open
# En Edge/Chrome: http://IP_SERVIDOR:7878/  (introduce el token en el diálogo)
```

### CLI

```bash
corvus doctor                 # diagnóstico del entorno
corvus daemon start|stop      # ciclo de vida de corvusd
corvus session create|list    # sesiones aisladas en worktrees
corvus vault set|list         # bóveda secretless
corvus memory query|add       # Context Graph temporal
corvus inbox list|approve     # Inbox de aprendizaje
corvus system1 train|inspect  # plano de decisión local
corvus skill install|run      # skills Zero-Trust + WASM
corvus byoa run               # agentes CLI externos sobre PTY + bwrap
corvus fanout run             # carreras Best-of-N
corvus dag run                # pipelines DAG en TOML
corvus diff annotate          # anotar diff y pedir revisión
corvus mcp stdio              # puente JSON-RPC 2.0 MCP
corvus design inspect         # Design Mode vía CDP
corvus connector import       # GitHub/Linear secretless
corvus remote pair|devices    # acceso remoto E2EE
corvus tui                    # interfaz de terminal
```

### TUI

```bash
corvus tui
```

---

## Flujo de trabajo típico

1. `corvus daemon start` y `corvus doctor` para confirmar el entorno.
2. Abrir `corvus desktop .` y crear un **Nuevo Chat** o una **Sesión** (worktree aislado).
3. Escribir el prompt en el compositor, adjuntar archivos/imágenes y elegir modelo y *Tools*.
4. Revisar el **Diff** en el panel central, anotar líneas y generar el *Draft PR*.
5. Aprobar o rechazar propuestas en el **Inbox** (`A`/`X`).
6. Consultar el **Event log** y los **Checkpoints** para auditar o revertir.

---

## Seguridad Zero-Trust

- **Sandbox:** `bwrap` con namespaces, `ResourceLimits` y sin acceso al `.git` padre.
- **Secretless:** los secretos viven en RAM con `zeroize`; el sandbox solo ve placeholders `CORVUS_SECRET_*`.
- **Egress:** proxy HTTP con *allowlist* que inyecta credenciales solo hacia hosts permitidos.
- **IPC:** Unix Domain Socket con validación `SO_PEERCRED`; el Studio exige token fuera de loopback.
- **Skills:** pinning SHA-256 obligatorio, escáner anti-*prompt-injection*, cuarentena y WASM con *fuel metering*.
- **Remoto:** `X25519` + `HKDF-SHA256` + `ChaCha20-Poly1305` con AAD y anti-replay (`seq > last_seq`).
- **Tokens de proveedores:** almacenados localmente con permisos POSIX `0o600`.

El detalle de hallazgos y mitigaciones está en [`docs/SECURITY_AUDIT.md`](docs/SECURITY_AUDIT.md).

---

## Sistema de diseño Bohemian

Interfaz *Artisanal Bohemian* con 6 tonalidades verificadas por contraste WCAG, 3 niveles de densidad y tipografías seleccionables:

| Oscuras | Claras |
| :--- | :--- |
| Bohemian Espresso (por defecto) | Bohemian Parchment (por defecto) |
| Bohemian Terracotta Dusk | Bohemian Sage Studio |
| Bohemian Velvet Indigo | Bohemian Ochre Sun |

La especificación completa (paletas, tokens, logotipo Raven y métricas de contraste) está en [`DESIGN.md`](DESIGN.md).

---

## Estado del proyecto y pruebas

- Versión `0.1.0`, workspace con **13 crates** y **243 pruebas** unitarias/integración declaradas.
- `cargo test --workspace` en verde; `cargo clippy --workspace --all-targets` sin avisos.
- Cobertura de pruebas por crate: `corvus-desktop` 65, `corvus-cli` 34, `corvus-daemon` 33, `corvus-llm` 18, `corvus-sandbox` 17, `corvus-orchestrator` 12, `corvus-graph` 11, `corvus-remote` 10, `corvus-skills` 10, `corvus-git` 9, `corvus-core` 8, `corvus-integrations` 8, `corvus-system1` 8.

---

## Nota de compatibilidad: ventana GTK/WebKit

En GNOME recientes el esquema GSettings `org.gnome.settings-daemon.plugins.xsettings` ya no contiene la clave `antialiasing`, y GTK3 aborta con `GLib-GIO-ERROR` (SIGABRT) al leerla; en algunos entornos WebKit2GTK además provoca `SIGSEGV`. Corvus lo detecta antes de inicializar GTK y, si la ventana nativa no es viable, cae automáticamente al navegador del sistema en lugar de fallar.

- Para forzar el navegador: `CORVUS_DISABLE_GTK_WEBVIEW=1 corvus desktop .`
- Para la ventana ligera: `corvus desktop --native .`
- Para solo el servidor: `corvus desktop --web .`

---

## Documentación adicional

- [`docs/ARCHITECTURE.md`](docs/ARCHITECTURE.md) — mapa de crates, diagramas y flujos.
- [`docs/DECISIONS.md`](docs/DECISIONS.md) — registro de decisiones (D-xx).
- [`docs/SECURITY_AUDIT.md`](docs/SECURITY_AUDIT.md) — auditoría Zero-Trust (SEC-xx).
- [`docs/ORCA_ADE_STUDY.md`](docs/ORCA_ADE_STUDY.md) — estudio comparativo de referencia.
- [`docs/HANDOFF.md`](docs/HANDOFF.md) — estado de entrega.
- [`docs/rust-notes/`](docs/rust-notes/) — notas técnicas por subsistema.
- [`DESIGN.md`](DESIGN.md) — sistema de diseño Bohemian.

---

Hecho con Rust, `bwrap` y una obsesión por no filtrar secretos.
