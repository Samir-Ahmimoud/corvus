# Apuntes de Rust 04: Desktop Nativa (`eframe` / `egui 0.37`), Design Mode CDP, Conectores *Secretless* y Remoto E2EE

> **Objetivo**: entender los conceptos de GUI nativa, protocolos en tiempo real, seguridad de credenciales y criptografía moderna que articulan el **Hito 4 ("Desktop Nativa Rust, Design Mode CDP, Conectores y Remoto E2EE")** de **`corvus`** en [`crates/corvus-desktop/`](../../crates/corvus-desktop/Cargo.toml), [`crates/corvus-integrations/`](../../crates/corvus-integrations/Cargo.toml) y [`crates/corvus-remote/`](../../crates/corvus-remote/Cargo.toml): cómo funciona una interfaz *Immediate Mode* en `egui 0.37`, cómo evitar congelar la UI usando un puente con canales (`DesktopBridge`) y `request_repaint()`, por qué `glow` permite compilar sin `pkg-config`/Electron y testear *headless* con `Context::run_ui`, cómo inspeccionar el DOM vía Chrome DevTools Protocol (CDP) con política *loopback-first*, cómo consultar GitHub y Linear sin exponer tokens reales gracias a `EgressProxy`, y cómo proteger el canal móvil con `X25519` + `HKDF-SHA256` + `ChaCha20-Poly1305` y contador monotónico anti-replay.

*(Si aún no has leído los apuntes anteriores, repasa [`00-workspace-y-fundamentos.md`](./00-workspace-y-fundamentos.md), [`01-ownership-sandbox-async.md`](./01-ownership-sandbox-async.md), [`02-grafos-sqlite-fts5-system1.md`](./02-grafos-sqlite-fts5-system1.md) y [`03-wasm-mcp-pty-orquestacion.md`](./03-wasm-mcp-pty-orquestacion.md).)*

---

## 1. Contexto del Hito 4 ("Desktop Nativa Rust, Design Mode CDP, Conectores y Remoto E2EE")

Con los **Hitos 1, 2 y 3** ya teníamos un daemon seguro (`corvusd`), sandboxing en `bwrap` + `EgressProxy` *secretless*, memoria temporal en grafo (`corvus-graph` + `corvus-system1`), skills Zero-Trust en `wasmtime`, BYOA sobre PTY, Fan-Out, DAGs y CLI/TUI (`corvus`).

El **Hito 4** lleva `corvus` hacia una experiencia gráfica completa e integrada con el mundo exterior sin sacrificar la regla de **Rust puro y Zero-Trust**:

1. **Aplicación de escritorio nativa 100% Rust (`corvus-desktop`)**: un panel gráfico con `eframe` / `egui 0.37` (backend `glow`) para controlar sesiones, diffs, anotaciones, Inbox, skills, Fan-Out, DAG, Context Graph, Design Mode CDP, conectores y emparejamiento remoto, sin Node, Electron ni WebView.
2. **Design Mode sobre CDP (`corvus-integrations::cdp`)**: conecta con un navegador local (Chromium/Chrome) para descubrir pestañas (`/json/list`) e inspeccionar elementos DOM reales (HTML, estilos computados y *bounding box*) por WebSocket, convirtiéndolos en contexto visual limpio para el agente.
3. **Conectores externos gobernados (*secretless*) (`corvus-integrations::connectors`)**: integra incidencias de **GitHub** (REST v3) y **Linear** (GraphQL) haciendo que el código del conector solo manipule *placeholders* opacos `CORVUS_SECRET_*` y pase obligatoriamente por `EgressProxy`.
4. **Acceso remoto y alertas móviles cifradas E2EE (`corvus-remote`)**: permite aprobar/rechazar propuestas del Inbox y consultar alertas sanitizadas desde un dispositivo móvil emparejado mediante cifrado autenticado extremo a extremo (`X25519` + `HKDF-SHA256` + `ChaCha20-Poly1305`), con protección anti-replay y revocación inmediata en SQLite.

### 1.1. Mapa de los nuevos crates y piezas del Workspace

En [`Cargo.toml`](../../Cargo.toml), el workspace incorpora **3 nuevos crates** (todos con `publish = false`, heredando `edition = "2024"` y `[workspace.lints.clippy]`) y **6 nuevas dependencias compartidas**:

| Crate / Binario | Ruta | Rol en el Hito 4 | Piezas clave asociadas |
| :--- | :--- | :--- | :--- |
| **`corvus-core`** | [`crates/corvus-core/`](../../crates/corvus-core/Cargo.toml) | Contratos compartidos e IPC del Hito 4 | `CdpTargetInfo`, `DesignNodeSnapshot`, `DomBoxModel`, `ExternalProvider`, `ExternalIssue`, `ExternalCommentResult`, `PairedDeviceInfo`, `RemotePairingTicket`, `EncryptedEnvelope`, `RemoteAlert`, `RemoteInboxItem`, `RemoteCommand`, `RemoteReply`, `RemoteStatus` y variantes en `IpcRequest`/`IpcPayload`/`AgentEvent` |
| **`corvus-integrations`** | [`crates/corvus-integrations/`](../../crates/corvus-integrations/Cargo.toml) | Design Mode CDP y conectores *secretless* | `CdpClient`, `validate_cdp_url`, `format_design_prompt`, `GitHubConnector`, `LinearConnector`, `dispatch_list_issues`, `dispatch_fetch_issue`, `dispatch_post_comment` |
| **`corvus-remote`** | [`crates/corvus-remote/`](../../crates/corvus-remote/Cargo.toml) | Identidad E2EE, emparejamiento, almacén y gateway | `IdentityKeypair`, `encrypt_envelope`, `decrypt_envelope`, `hkdf_sha256`, `hmac_sha256`, `RemoteManager`, `RemoteGateway`, `RemoteActionHandler`, `process_encrypted_envelope` |
| **`corvus-desktop`** *(binario)* | [`crates/corvus-desktop/`](../../crates/corvus-desktop/Cargo.toml) | App gráfica nativa en `eframe` / `egui 0.37` | `CorvusDesktopApp`, `DesktopBridge`, `DesktopCommand`, `DesktopEvent`, `DesktopState`, `DesktopTab` (7 pestañas) y `render_workspace` |
| **`corvusd`** (`corvus-daemon`) | [`crates/corvus-daemon/`](../../crates/corvus-daemon/Cargo.toml) | Despacho IPC, alertas y gateway TCP opcional | Flag `--remote-bind`, `RemoteManager` en `remote.db`, `DaemonRemoteHandler`, `handle_design_inspect`, `record_remote_alert_best_effort` y despacho de CDP/conectores/remoto |
| **`corvus`** (`corvus-cli`) | [`crates/corvus-cli/`](../../crates/corvus-cli/Cargo.toml) | Subcomandos CLI para Hito 4 | `corvus design`, `corvus connector`, `corvus remote`, `corvus desktop` y `--remote-bind` en `corvus daemon start` |

Nuevas dependencias en `[workspace.dependencies]` de [`Cargo.toml`](../../Cargo.toml):

```toml
tokio-tungstenite = "0.30"
futures-util = "0.3"
x25519-dalek = { version = "3", features = ["static_secrets", "getrandom", "zeroize"] }
chacha20poly1305 = { version = "0.11", features = ["zeroize"] }
eframe = { version = "0.37", default-features = false, features = ["glow", "default_fonts", "x11", "wayland"] }
egui = { version = "0.37", default-features = false, features = ["default_fonts"] }
```

```mermaid
flowchart TD
    User["Usuario"] --> Desktop["corvus-desktop (eframe / egui 0.37 + glow)"]
    User --> CLI["corvus (corvus-cli)"]
    Desktop -->|"DesktopBridge: mpsc + request_repaint()"| Daemon["corvusd (Unix Socket + SO_PEERCRED)"]
    CLI -->|"JSON-lines + SO_PEERCRED"| Daemon

    Daemon --> Integrations["corvus-integrations"]
    Integrations -->|"HTTP /json/list + WebSocket (loopback-first)"| Browser["Navegador local CDP"]
    Integrations -->|"Placeholders CORVUS_SECRET_*"| Proxy["EgressProxy + SecretVault"]
    Proxy -->|"Inyeccion solo en host permitido"| ExtApi["GitHub REST / Linear GraphQL"]

    Mobile["Movil emparejado"] -->|"POST /v1/e2ee/command (EncryptedEnvelope)"| Gateway["corvus-remote (RemoteGateway)"]
    Gateway -->|"X25519 + HKDF-SHA256 + ChaCha20-Poly1305 + seq > last_seq"| Daemon
```

---

## 2. GUI nativa 100% Rust con `eframe` / `egui 0.37` (*Immediate Mode GUI*)

### 2.1. *Retained Mode* vs *Immediate Mode*

Si vienes de desarrollo web (DOM/HTML, React, Electron) o de frameworks clásicos de escritorio (GTK, Qt, SwiftUI/Cocoa en modo árbol), estás acostumbrado al modelo **Retained Mode**:

1. **En *Retained Mode***: la librería gráfica mantiene en memoria un **árbol persistente de objetos** (un `Button`, un `TextInput`, un `ListView`). Cuando cambia un dato en tu aplicación, tienes que localizar el nodo visual correcto, mutar sus propiedades o calcular un *diff* entre el árbol virtual y el DOM real para sincronizar ambos mundos.
2. **En *Immediate Mode* (`egui`)**: **no existe ningún árbol de widgets retenido entre frames**. Tu estado vive en una única estructura Rust plana ([`DesktopState`](../../crates/corvus-desktop/src/state.rs#L69-L118)). En cada frame, tu función simplemente **describe y dibuja la interfaz de arriba abajo leyendo `&mut DesktopState`**, y los widgets devuelven inmediatamente la interacción ocurrida en ese frame (por ejemplo `.clicked()`).

```rust
// En egui no guardas una instancia de `Button` ni registras callbacks `onClick`:
// evalúas la condición en el mismo instante en que lo dibujas.
if ui
    .add_enabled(!state.busy, egui::Button::new("Refrescar"))
    .clicked()
{
    commands.push(DesktopCommand::RefreshAll {
        selected_session: state.selected_session,
        repo_path: state.active_repo_path(),
    });
}
```

Por qué este modelo encaja tan bien con Rust y con el *borrow checker*:
- **Una única fuente de verdad**: si `state.sessions` tiene 3 elementos, la barra lateral dibuja exactamente 3 tarjetas. Es imposible que la UI quede desincronizada respecto al modelo de datos.
- **Sin callbacks con `Arc<Mutex<...>>` ni referencias circulares**: los botones no almacenan *closures* que capturan parte del estado; simplemente emiten un valor en un `Vec<DesktopCommand>` local que se procesa al terminar el frame.
- **Redibujado reactivo (bajo consumo en reposo)**: aunque la función dibuja desde cero cuando hace falta, `eframe` **no** quema la CPU a 60 FPS si nada cambia; solo vuelve a ejecutar el frame cuando hay entrada del usuario (ratón, teclado, redimensión) o cuando alguien llama explícitamente a `ctx.request_repaint()`.

#### La firma de `eframe::App` en `eframe 0.37`

Un cambio muy importante respecto a versiones antiguas de `eframe` (0.27–0.31, donde el método era `fn update(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame)`) es que en **`eframe 0.37`** el punto de entrada del trait `eframe::App` recibe directamente **`ui: &mut egui::Ui`**, tal como se ve en [`crates/corvus-desktop/src/main.rs`](../../crates/corvus-desktop/src/main.rs#L113-L118):

```rust
impl eframe::App for CorvusDesktopApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.poll_events();
        self.render_ui(ui);
    }
}
```

Y dentro de [`crates/corvus-desktop/src/views.rs`](../../crates/corvus-desktop/src/views.rs#L22-L45), los paneles principales se construyen sobre ese `ui` usando `egui::Panel::top`, `egui::Panel::bottom`, `egui::Panel::left` y `egui::CentralPanel::default().show(ui, ...)`:

```rust
pub fn render_workspace(ui: &mut egui::Ui, state: &mut DesktopState) -> Vec<DesktopCommand> {
    let mut commands = Vec::new();

    egui::Panel::top("top_bar").show(ui, |ui| {
        render_top_bar(ui, state, &mut commands);
    });
    egui::Panel::bottom("bottom_bar").show(ui, |ui| {
        render_bottom_bar(ui, state);
    });
    egui::Panel::left("sidebar")
        .default_size(255.0)
        .min_size(210.0)
        .show(ui, |ui| {
            render_sidebar(ui, state, &mut commands);
        });
    egui::CentralPanel::default().show(ui, |ui| {
        render_central_panel(ui, state, &mut commands);
    });

    commands
}
```

Que `ui()` reciba `&mut egui::Ui` tiene una ventaja adicional enorme: hace que `app.render_ui(ui)` sea idéntico tanto cuando lo llama `eframe::run_native` con ventana real como cuando lo llama un test unitario usando `egui::Context::run_ui(...)`.

### 2.2. Evitar bloquear el hilo gráfico: `DesktopBridge` (hilo Tokio + canales `mpsc` + `request_repaint()`)

Una regla de oro en cualquier aplicación de escritorio: **nunca hagas I/O de red, disco o `.await` bloqueante en el hilo de renderizado GUI**. Si la llamada `SendPrompt` a Ollama tarda 8 segundos y la ejecutas en `eframe::App::ui()`, toda la ventana se congelaría y el sistema operativo mostraría *"La aplicación no responde"*.

[`crates/corvus-desktop/src/ipc.rs`](../../crates/corvus-desktop/src/ipc.rs) resuelve esto desacoplando dos hilos mediante dos canales en direcciones opuestas:

```mermaid
flowchart LR
    subgraph GUI["Hilo grafico (eframe / egui)"]
        App["CorvusDesktopApp::ui()"]
        Poll["poll_events() via rx.try_recv()"]
        Render["render_ui_collecting() -> Vec DesktopCommand"]
    end

    subgraph BG["Hilo corvus-desktop-ipc (tokio::runtime current_thread)"]
        Worker["cmd_rx.recv().await -> send_ipc_request()"]
        Emit["emit_event() -> event_tx.send() + ctx.request_repaint()"]
    end

    Render -->|"UnboundedSender DesktopCommand"| Worker
    Worker -->|"UnixStream JSON-lines"| Daemon["corvusd"]
    Daemon --> Worker
    Worker --> Emit
    Emit -->|"std::sync::mpsc::Sender DesktopEvent"| Poll
    Poll -->|"state.apply_event(ev)"| App
```

Veamos paso a paso cómo funciona en [`crates/corvus-desktop/src/ipc.rs`](../../crates/corvus-desktop/src/ipc.rs#L129-L294):

1. **Hilo dedicado con runtime Tokio ligero**:
   En `DesktopBridge::connect` se crea un canal `tokio::sync::mpsc::unbounded_channel::<DesktopCommand>()` y se lanza un hilo del sistema operativo llamado `"corvus-desktop-ipc"` que construye un runtime Tokio `Builder::new_current_thread().enable_all().build()` y entra en `while let Some(cmd) = cmd_rx.recv().await`.
2. **Envío no bloqueante desde la UI (`DesktopCommand`)**:
   Al terminar de dibujar el frame en [`CorvusDesktopApp::render_ui_collecting`](../../crates/corvus-desktop/src/main.rs#L97-L105), cualquier comando recogido por las vistas se envía con `bridge.send(cmd.clone())`. Al ser un canal *unbounded*, `send()` retorna en nanosegundos sin bloquear jamás el hilo gráfico.
3. **Recepción no bloqueante en la UI (`DesktopEvent`)**:
   Al inicio de cada frame en [`CorvusDesktopApp::poll_events`](../../crates/corvus-desktop/src/main.rs#L87-L94), se usa **`rx.try_recv()`** (nunca `rx.recv()`, que bloquearía esperando!). Si no hay eventos nuevos, sale al instante; si los hay, actualiza `DesktopState` mediante `self.state.apply_event(ev)`.
4. **Despertar al hilo gráfico con `ctx.request_repaint()`**:
   Cuando el hilo Tokio termina una petición IPC hacia `corvusd`, llama a `emit_event(&event_tx, egui_ctx.as_ref(), event)`:
   ```rust
   fn emit_event(
       event_tx: &Sender<DesktopEvent>,
       egui_ctx: Option<&egui::Context>,
       event: DesktopEvent,
   ) {
       let _ = event_tx.send(event);
       if let Some(ctx) = egui_ctx {
           ctx.request_repaint();
       }
   }
   ```
   `egui::Context` es `Clone + Send + Sync` (envuelve un `Arc` interno), por lo que el hilo de fondo puede guardarlo y llamar a `ctx.request_repaint()` con total seguridad. Sin esa llamada, si el usuario no moviera el ratón, la UI no se enteraría de que llegó `DesktopEvent::Sessions` o `DesktopEvent::Busy(false)` hasta el siguiente movimiento del cursor.

### 2.3. Por qué `glow` evita `pkg-config`/Electron y habilita tests *headless* (`Context::run_ui`)

Fíjate en cómo están declarados `eframe` y `egui` en [`Cargo.toml`](../../Cargo.toml#L55-L56):

```toml
eframe = { version = "0.37", default-features = false, features = ["glow", "default_fonts", "x11", "wayland"] }
egui = { version = "0.37", default-features = false, features = ["default_fonts"] }
```

Qué ganamos con esta configuración concreta:
- **Cero `pkg-config` de GTK/WebKit, cero Node.js y cero Electron**: `glow` es un wrapper ligero en Rust puro sobre OpenGL/GLES (`winit` + `glutin`), con fuentes por defecto embebidas (`default_fonts`). No empaqueta un navegador Chromium de 150+ MB ni necesita librerías C de desarrollo tipo `libwebkit2gtk-dev` para compilar.
- **Tests *headless* puros y deterministas con `egui::Context::run_ui`**:
  Como la lógica de interfaz (`views::render_workspace`) solo necesita un `&mut egui::Ui` y `&mut DesktopState` —sin depender ni de OpenGL ni de una ventana X11/Wayland ni de `corvusd`—, [`crates/corvus-desktop/src/main.rs`](../../crates/corvus-desktop/src/main.rs#L454-L545) crea la app con `CorvusDesktopApp::new_headless(...)` y ejecuta frames completos en memoria con `ctx.run_ui(...)`:

  ```rust
  let ctx = egui::Context::default();
  let mut app = CorvusDesktopApp::new_headless(
      PathBuf::from("/tmp/corvusd.sock"),
      DEFAULT_DESKTOP_MODEL,
  );

  for tab in DesktopTab::ALL {
      app.state.active_tab = tab;
      let output = ctx.run_ui(egui::RawInput::default(), |ui| {
          app.render_ui(ui);
      });
      assert!(!output.shapes.is_empty());
      output.drop_without_applying_deltas();
  }
  ```

  Incluso puedes inyectar pulsaciones de teclado reales mediante `egui::RawInput { events: vec![egui::Event::Key { key: egui::Key::A, pressed: true, .. }], .. }` para comprobar que en la pestaña `DesktopTab::Inbox` la tecla `A` emite `DesktopCommand::DecideInbox { proposal_id: "prop-1", approve: true }` y la tecla `X` emite `approve: false` — verificando toda la UI en CI sin servidor gráfico!

---

## 3. Design Mode sobre Chrome DevTools Protocol (CDP) y WebSockets (`tokio-tungstenite`)

### 3.1. Cómo habla `CdpClient` con el navegador (`/json/list` HTTP + JSON-RPC por WebSocket)

Cuando desarrollas una interfaz web y quieres pedirle al agente *"mejora el contraste y el padding de `#pay-btn`"*, describir el elemento a mano es lento e impreciso. **Design Mode** en [`crates/corvus-integrations/src/cdp.rs`](../../crates/corvus-integrations/src/cdp.rs) usa el protocolo estándar **Chrome DevTools Protocol (CDP)** para capturar el contexto visual real en dos fases:

1. **Fase 1 — Descubrimiento HTTP (`GET /json/list`)**:
   Al arrancar Chromium/Chrome con `--remote-debugging-port=9222`, expone un endpoint HTTP en `http://127.0.0.1:9222/json/list` que devuelve un array JSON con las pestañas (*targets*) abiertas.
   [`CdpClient::discover_targets`](../../crates/corvus-integrations/src/cdp.rs#L116-L167) construye un `reqwest::Client` con `.no_proxy()` (para no enrutar tráfico loopback a través de ningún proxy del sistema) y mapea la respuesta a `Vec<CdpTargetInfo>` (`id`, `title`, `url`, `target_type`, `websocket_debugger_url`).

2. **Fase 2 — Inspección DOM/CSS por WebSocket JSON-RPC (`tokio-tungstenite`)**:
   Con el `webSocketDebuggerUrl` de la pestaña elegida (p. ej. `ws://127.0.0.1:9222/devtools/page/target-1`), [`CdpClient::inspect_selector`](../../crates/corvus-integrations/src/cdp.rs#L170-L304) abre un WebSocket mediante `tokio_tungstenite::connect_async` envuelto en `tokio::time::timeout(CDP_TIMEOUT, ...)` y ejecuta la secuencia de comandos JSON-RPC:

   | Paso | Método CDP | Qué obtiene o configura |
   | :---: | :--- | :--- |
   | 1 | `DOM.enable` y `CSS.enable` | Activa ambos dominios en la sesión de depuración |
   | 2 | `Runtime.evaluate` | Lee `window.location.href` y `document.title` de la página activa |
   | 3 | `DOM.getDocument` (`depth: 1`) | Obtiene el `root.nodeId` del árbol DOM |
   | 4 | `DOM.querySelector` | Busca el primer nodo que cumple el `selector` CSS (si `nodeId <= 0`, retorna `CorvusError::NotFound`) |
   | 5 | `DOM.describeNode` + `DOM.getOuterHTML` | Extrae el nombre de etiqueta (`tag_name`) y el HTML (`MAX_OUTER_HTML_CHARS = 8_000`); si `DOM.describeNode` falla con error RPC, infiere la etiqueta desde `outerHTML` |
   | 6 | `CSS.getComputedStyleForNode` | Extrae estilos computados y los filtra con `filter_computed_styles` priorizando `KEY_DESIGN_STYLES` (`display`, `position`, `width`, `padding`, `color`, `background-color`, `font-size`, etc.) para no saturar la ventana de contexto del LLM |
   | 7 | `DOM.getBoxModel` | Calcula `DomBoxModel { x, y, width, height }` a partir de `/model/content` (los 4 vértices del rectángulo); si el nodo está oculto (`display: none`) y CDP responde error RPC, conserva `bounding_box: None` sin abortar |

#### El detalle sutil del WebSocket en CDP: eventos asíncronos sin `"id"`

En JSON-RPC sobre WebSocket, el navegador **no solo envía respuestas a tus comandos**: en cualquier momento puede empujar notificaciones asíncronas como `{"method":"DOM.documentUpdated","params":{}}` **sin campo `"id"`**.

Por eso [`CdpWsSession::call`](../../crates/corvus-integrations/src/cdp.rs#L393-L495) asigna un `cmd_id` incremental a cada petición y lee frames en un `loop`:
- Si llega un frame binario/ping que no es texto (`!msg.is_text()`), continúa leyendo.
- Si el JSON **no tiene `"id"`**, es un evento asíncrono del navegador: lo registra en `debug!` y sigue esperando.
- Si tiene `"id"` pero `resp_id != cmd_id`, lo ignora y sigue esperando.
- Distingue en `enum CdpCallError` entre errores de protocolo JSON-RPC (`CdpCallError::Rpc` — recuperables para llamadas opcionales como `DOM.describeNode` o `DOM.getBoxModel`) y errores fatales de conexión/timeout (`CdpCallError::Transport`).

Finalmente, `format_design_prompt(&snapshot, instruction)` produce Markdown estructurado y `corvusd` ([`handle_design_inspect`](../../crates/corvus-daemon/src/session.rs#L2158-L2205)) emite `AgentEvent::DesignContextCaptured` y, si se indicó `session_id` + `instruction`, dispara el turno del agente automáticamente.

### 3.2. Política *loopback-first* para evitar SSRF y acceso remoto accidental

Un endpoint CDP da control total sobre el DOM y la ejecución JavaScript de una pestaña del navegador. Si un prompt o usuario malicioso pudiera pasar `http://169.254.169.254/...` o `ws://servidor-interno.lan:9222/...`, convertiría a `corvusd` en un vector de **SSRF** (*Server-Side Request Forgery*) o conexión hacia navegadores remotos no confiables.

[`validate_cdp_url`](../../crates/corvus-integrations/src/cdp.rs#L44-L95) bloquea esto antes de abrir cualquier socket:

```rust
if !parsed.username().is_empty() || parsed.password().is_some() {
    return Err(CorvusError::PolicyDenied(format!(
        "La URL CDP '{raw}' no puede incluir credenciales incrustadas"
    )));
}

let host = parsed
    .host_str()
    .filter(|h| !h.is_empty())
    .ok_or_else(|| CorvusError::PolicyDenied(format!("La URL CDP '{raw}' carece de host")))?;

if !allow_remote && !is_loopback_host(host) {
    return Err(CorvusError::PolicyDenied(format!(
        "Acceso CDP remoto bloqueado hacia '{host}': solo se permiten hosts loopback (127.0.0.1, localhost, ::1)"
    )));
}
```

Observa dos defensas clave que se verifican en el test [`cdp_validate_url_enforces_loopback_and_schemes`](../../crates/corvus-integrations/src/lib.rs#L84-L119):
1. **Bloqueo de credenciales en URL**: rechaza trucos clásicos como `http://127.0.0.1@evil.com:9222` (donde un parser ingenuo vería `127.0.0.1` al principio aunque el host real sea `evil.com`).
2. **Solo *loopback* por defecto**: cuando `allow_remote == false` (que es el valor fijo con el que llama `corvus-daemon` en [`session.rs`](../../crates/corvus-daemon/src/session.rs#L641)), únicamente acepta `127.0.0.1`, `localhost`, `::1` o `[::1]` y los esquemas esperados (`http`/`https` para descubrir objetivos; `ws`/`wss` para inspeccionar).

---

## 4. Conectores externos gobernados (*Secretless* sobre `EgressProxy`)

En el **Hito 1** vimos cómo `SecretVault` y `EgressProxy` protegen comandos dentro de `bwrap`. En el **Hito 4**, [`crates/corvus-integrations/src/connectors.rs`](../../crates/corvus-integrations/src/connectors.rs) aplica exactamente el mismo principio *secretless* cuando `corvusd` consulta **GitHub** (`GitHubConnector`) o **Linear** (`LinearConnector`).

### 4.1. Cómo funcionan `GitHubConnector` y `LinearConnector` sin ver jamás el token real

El principio de diseño es estricto: **el código del conector nunca lee el valor real de `SecretVault`, ni lo inyecta en memoria propia de `reqwest`, ni puede enviarlo a un host distinto del autorizado**.

Veamos el recorrido real en [`send_secretless_json`](../../crates/corvus-integrations/src/connectors.rs#L429-L576):

1. **Validación previa de parámetros y URL**:
   - `GitHubConnector` exige formato `owner/repo` válido (`parse_github_target` rechaza `..`, `?`, `#`, espacios) y número entero positivo de incidencia (`parse_positive_issue_id`). En `list_issues` además filtra automáticamente los Pull Requests comprobando `item.get("pull_request").is_some_and(|v| !v.is_null())`, porque la API `/repos/{owner}/{repo}/issues` de GitHub devuelve issues y PRs mezclados.
   - `LinearConnector` valida `team_key` y `issue_id`, envía consultas y mutaciones GraphQL por `POST` (`ListTeamIssues`, `FetchIssue`, `PostComment`) y verifica errores lógicos con `check_graphql_errors`.
   - `send_secretless_json` exige esquema `http` o `https` sin usuario/contraseña en la URL.
2. **Consulta de metadatos y autorización de host en `SecretVault` (solo placeholder)**:
   ```rust
   let (placeholder, authorized) = {
       let guard = vault.read().await;
       let meta = guard
           .list_metadata()
           .into_iter()
           .find(|entry| entry.name == secret_name)
           .ok_or_else(|| {
               CorvusError::PolicyDenied(format!(
                   "El secreto '{secret_name}' no existe en la bóveda secretless"
               ))
           })?;

       let host_slice = [host.clone()];
       let is_allowed = guard
           .placeholders_for_hosts(&host_slice)
           .into_iter()
           .any(|(name, _)| name == secret_name);
       (meta.placeholder, is_allowed)
   };

   if !authorized {
       return Err(CorvusError::PolicyDenied(format!(
           "El secreto '{secret_name}' no está autorizado para el host '{host}'"
       )));
   }
   ```
   Fíjate bien:
   - El bloque `{ ... }` libera el `RwLockReadGuard` **antes** de hacer ningún `.await` posterior (regla clave de `tokio` vista en el apunte `01`).
   - El conector solo obtiene `meta.placeholder` (algo como `CORVUS_SECRET_9f2a...`). **No existe ningún método público en `SecretVault` que entregue el token en claro al conector.**
   - Si el secreto es para `api.github.com` y alguien intenta usarlo contra `127.0.0.1` o `evil.example`, falla inmediatamente con `CorvusError::PolicyDenied` **sin abrir ningún socket TCP** (como demuestra el test [`connector_blocks_exfiltration_and_missing_secret_with_policy_denied`](../../crates/corvus-integrations/src/lib.rs#L692-L761)).
3. **Petición `reqwest` a través de `EgressProxy`**:
   `send_secretless_json` arranca un `EgressProxy::start(vec![host], Arc::clone(&vault)).await?` en `127.0.0.1:<puerto>`, configura `reqwest::Proxy::all(&proxy.proxy_url())`, adjunta `.header(AUTHORIZATION, format!("Bearer {placeholder}"))`, ejecuta la petición y apaga el proxy con `proxy.shutdown().await`.
   Es **`EgressProxy`** (en `corvus-sandbox`) quien, al reenviar la petición al destino autorizado, sustituye el placeholder por el token real en tránsito.
4. **Redacción en respuestas y errores**:
   Antes de parsear JSON o propagar un error HTTP (`401`/`403` -> `CorvusError::PolicyDenied`, otros fallos -> `CorvusError::Llm`), `redact_placeholder(&raw_body, &placeholder)` reemplaza cualquier aparición accidental del placeholder por `"[REDACTED]"`, evitando filtrar incluso el token opaco en trazas o al LLM.

---

## 5. Acceso Remoto y Alertas Móviles Cifradas E2EE (`X25519` + `HKDF-SHA256` + `ChaCha20-Poly1305`)

Para revisar propuestas del Inbox o recibir alertas críticas desde el teléfono sin depender de servidores en la nube de terceros ni exponer el daemon en claro, [`crates/corvus-remote/`](../../crates/corvus-remote/Cargo.toml) implementa un canal autenticado y cifrado extremo a extremo (**E2EE**).

### 5.1. Identidad persistente, emparejamiento por código efímero y huella SHA-256

Cuando arranca [`RemoteManager`](../../crates/corvus-remote/src/store.rs#L27-L80):

1. Abre `remote.db` en SQLite modo WAL y en sistemas Unix aplica explícitamente permisos **`0o600`** (solo lectura/escritura para el usuario propietario), porque la tabla `server_identity` almacena la clave privada `X25519` del servidor.
2. Carga o genera una [`IdentityKeypair`](../../crates/corvus-remote/src/crypto.rs#L183-L263):
   - Envuelve `StaticSecret` y `PublicKey` de `x25519-dalek`.
   - Implementa **`ZeroizeOnDrop`** para sobrescribir con ceros la clave privada en RAM al liberarse, y su `impl fmt::Debug` oculta la clave privada imprimiendo `"[REDACTED]"`.
   - Calcula `fingerprint_sha256()` como el digest SHA-256 en hexadecimal (64 caracteres) de los 32 bytes de su clave pública.

El emparejamiento (*pairing*) sigue un flujo seguro en dos pasos:
- **Generación de ticket (`start_pairing`)**: crea un código CSPRNG de 16 caracteres hexadecimales (`generate_pairing_code` usando `Nonce::generate()`), fija caducidad (`ttl_secs`, acotado por `MAX_PAIRING_TTL_SECS`) y construye un URI `corvus-pair://v1?code=...&pub=...&fp=...` junto con la huella SHA-256 para verificación visual/QR.
- **Confirmación atómica (`complete_pairing`)**: dentro de una transacción `TransactionBehavior::Immediate`, comprueba que el código existe, que no ha caducado (`expires_at > Utc::now()`), y lo consume de forma atómica con `UPDATE pairing_codes SET used = 1 WHERE code = ?1 AND used = 0`. Valida con `parse_pubkey_b64` que la clave pública móvil mide exactamente **32 bytes**, y guarda el dispositivo en `paired_devices` con `last_seq = 0` y `revoked = 0`.

### 5.2. Intercambio `X25519`, derivación `HKDF-SHA256` y cifrado AEAD `ChaCha20-Poly1305` con AAD

Cada mensaje cifrado viaja como [`EncryptedEnvelope`](../../crates/corvus-core/src/types.rs#L1339-L1345):

```rust
pub struct EncryptedEnvelope {
    pub device_id: String,
    pub seq: u64,
    pub nonce_b64: String,
    pub ciphertext_b64: String,
    pub sender_pubkey_b64: String,
}
```

Veamos las tres piezas criptográficas en [`crates/corvus-remote/src/crypto.rs`](../../crates/corvus-remote/src/crypto.rs#L247-L359):

1. **Intercambio de claves Diffie-Hellman (`X25519`)**:
   Con la clave privada local (`StaticSecret`) y la clave pública de 32 bytes del interlocutor (`PublicKey`), `self.secret.diffie_hellman(&peer)` produce el mismo secreto compartido de 32 bytes en ambos extremos (`móvil` y `corvusd`) sin haberlo transmitido nunca por la red.
2. **Derivación de clave simétrica (`HKDF-SHA256`)**:
   Nunca conviene usar directamente el resultado crudo de Diffie-Hellman como clave AEAD. `derive_session_key` lo pasa por `hkdf_sha256(shared.as_bytes(), b"corvus-remote-salt-v1", b"corvus-e2ee-v1")` (implementado conforme a RFC 5869 *Extract* + *Expand* sobre `hmac_sha256`, limpiando `key_block`, `ipad`, `opad`, `inner_hash`, `prk` y `derived` con `.zeroize()`), y devuelve **`Zeroizing<[u8; 32]>`**.
3. **Cifrado autenticado con datos asociados (`ChaCha20-Poly1305` + AAD)**:
   - Genera un **nonce aleatorio de 96 bits (`12` bytes)** mediante `Nonce::generate()`.
   - Construye el **AAD** (*Additional Authenticated Data*):
     ```rust
     fn envelope_aad(device_id: &str, seq: u64) -> String {
         format!("corvus-e2ee-v1:{device_id}:{seq}")
     }
     ```
   - `ChaCha20-Poly1305` cifra el JSON de `RemoteCommand` (o `RemoteReply`) y calcula la etiqueta de autenticación **Poly1305** tanto sobre el `ciphertext` como sobre el `aad`.
   - **Por qué importa el AAD**: `device_id` y `seq` viajan en claro en `EncryptedEnvelope` para poder buscar el dispositivo en SQLite y comprobar el anti-replay **antes** de descifrar. Gracias al AAD, si un atacante intenta copiar el `ciphertext` de `seq = 1` y pegarle `seq = 2` o cambiar `device_id`, la etiqueta Poly1305 falla inmediatamente al descifrar!

Además, `decrypt_envelope` comprueba primero que `env.sender_pubkey_b64 == expected_peer_pub_b64` antes de derivar la clave compartida.

### 5.3. Protección anti-replay (`seq > last_seq`) y revocación inmediata en SQLite

Imagina que el móvil envía el comando válido `DecideInbox { proposal_id: "prop-42", approve: true }` con `seq = 3`. Si un atacante captura ese JSON en la red y lo vuelve a enviar minutos después (*replay attack*), el cifrado sigue siendo auténtico, pero el efecto sería repetir o interferir con acciones ya procesadas.

[`RemoteManager::decrypt_and_verify_command`](../../crates/corvus-remote/src/store.rs#L380-L421) aplica las comprobaciones en este orden exacto:

```rust
if device.revoked {
    return Err(CorvusError::PolicyDenied(format!(
        "dispositivo remoto '{}' revocado",
        device.device_id
    )));
}

if env.seq == 0 || env.seq <= device.last_seq {
    return Err(CorvusError::PolicyDenied(
        "Secuencia inválida o repetida (anti-replay)".to_string(),
    ));
}

// Descifra y verifica autenticación AEAD + AAD antes de tocar `last_seq` en SQLite:
let plaintext = decrypt_envelope(&self.identity, &device.public_key_b64, env)?;
let cmd: RemoteCommand = serde_json::from_slice(&plaintext)
    .map_err(|e| CorvusError::Config(format!("comando remoto JSON inválido: {e}")))?;

conn.execute(
    "UPDATE paired_devices SET last_seq = ?1 WHERE device_id = ?2",
    params![seq_i64, device.device_id],
)
.map_err(storage_err)?;
```

Fíjate en tres propiedades de seguridad cruciales en esas líneas:
1. **`seq == 0` siempre prohibido**: todo dispositivo inicia con `last_seq = 0`, así que su primer mensaje válido debe tener `seq >= 1`.
2. **Contador estrictamente creciente (`seq > last_seq`)**: rechaza paquetes duplicados (`seq == last_seq`) y atrasados (`seq < last_seq`), pero permite saltos monotónicos (`1 -> 5`) si algún paquete previo no llegó.
3. **`last_seq` solo se persiste TRAS pasar Poly1305**: si un atacante inyecta un paquete falsificado con `seq = 999_999`, `decrypt_envelope` falla antes del `UPDATE`, por lo que **no puede** dejar bloqueado al teléfono legítimo adelantando su contador.
4. **Revocación inmediata**: `RemoteManager::revoke_device` marca `revoked = 1` en SQLite, impidiendo cualquier futuro comando de ese dispositivo de inmediato.

#### Gateway HTTP E2EE y alertas sanitizadas (`RemoteGateway`)

Cuando se arranca `corvusd --remote-bind <host:port>`, [`RemoteGateway`](../../crates/corvus-remote/src/gateway.rs#L138-L185) expone un servidor HTTP/1.1 minimalista en `POST /v1/e2ee/command` (con límites duros de `16 KiB` en cabeceras y `256 KiB` en cuerpo) que delega en [`process_encrypted_envelope`](../../crates/corvus-remote/src/gateway.rs#L41-L78):
- Verifica, descifra y autentica el `EncryptedEnvelope`.
- Despacha `RemoteCommand` (`Ping`, `ListPendingInbox`, `DecideInbox`, `ListAlerts`) hacia [`DaemonRemoteHandler`](../../crates/corvus-daemon/src/session.rs#L2109-L2156) y registra `AgentEvent::RemoteInboxDecided` si procede.
- Cifra la respuesta (`RemoteReply`) de vuelta con `manager.encrypt_reply(&device, env.seq, &reply)`.

Además, cuando `corvusd` crea una propuesta en el Inbox o pone en cuarentena una skill (`record_remote_alert_best_effort` en [`session.rs`](../../crates/corvus-daemon/src/session.rs#L2207-L2221)), guarda una `RemoteAlert` **ya sanitizada** que el móvil podrá consultar de forma cifrada, y `RemoteInboxItem` usa `confidence_pct: u8` (en vez de `f32`) para preservar `Eq`, siguiendo la misma regla que vimos en el apunte `02`.

---

## 6. Mini-glosario de Rust y 3 ejercicios guiados de lectura

### 6.1. Mini-glosario de Rust (Hito 4)

| Término | Significado en español claro | Dónde lo ves en el Hito 4 |
| :--- | :--- | :--- |
| ***Immediate Mode GUI*** | Paradigma gráfico donde no hay árbol de widgets persistente: cada frame dibuja la interfaz directamente desde el estado Rust y recoge eventos/acciones al vuelo. | [`render_workspace`](../../crates/corvus-desktop/src/views.rs#L22-L45) leyendo `&mut DesktopState` y devolviendo `Vec<DesktopCommand>`. |
| **`egui::Context::request_repaint()`** | Método *thread-safe* para avisar al bucle de `eframe` desde otro hilo que debe despertar y pintar un nuevo frame porque llegaron datos nuevos. | [`emit_event`](../../crates/corvus-desktop/src/ipc.rs#L272-L281) tras recibir respuestas IPC de `corvusd`. |
| **`std::sync::mpsc` vs `tokio::sync::mpsc`** | Canales productor-consumidor: `tokio::sync::mpsc::unbounded_channel` permite hacer `.recv().await` en el runtime Tokio, mientras `std::sync::mpsc` permite hacer `.try_recv()` sin bloquear en el hilo GUI. | [`DesktopBridge`](../../crates/corvus-desktop/src/ipc.rs#L129-L186) y [`CorvusDesktopApp::poll_events`](../../crates/corvus-desktop/src/main.rs#L87-L94). |
| **`ZeroizeOnDrop` / `Zeroizing<T>`** | Garantizan en tiempo de compilación que las claves privadas o derivadas se sobrescriban con ceros en RAM cuando se destruyen, evitando eliminación por optimizaciones del compilador. | [`IdentityKeypair`](../../crates/corvus-remote/src/crypto.rs#L183-L190) (`StaticSecret` + `ZeroizeOnDrop`) y `derive_session_key` (`Zeroizing<[u8; 32]>`). |
| **AEAD y AAD (`ChaCha20-Poly1305`)** | Cifrado autenticado con datos asociados (*Authenticated Encryption with Associated Data*). El texto va cifrado y la etiqueta Poly1305 autentica tanto el `ciphertext` como el `AAD` en claro (`device_id` + `seq`). | [`encrypt_envelope` y `decrypt_envelope`](../../crates/corvus-remote/src/crypto.rs#L287-L359). |
| **`TransactionBehavior::Immediate`** | Modo de transacción SQLite que adquiere el bloqueo de escritura al iniciarse (`BEGIN IMMEDIATE`), evitando condiciones de carrera al validar y consumir tickets de un solo uso. | [`RemoteManager::complete_pairing`](../../crates/corvus-remote/src/store.rs#L212-L270). |
| **`bytes.as_chunks::<4>()`** | Método estable en Rust moderno que divide un slice en bloques fijos de tamaño `N` conocidos en compilación (`&[[u8; 4]]`), evitando comprobaciones de límites en el bucle. | Decodificador Base64 RFC 4648 en [`decode_base64`](../../crates/corvus-remote/src/crypto.rs#L79-L80). |
| **`is_some_and` / `bool::then`** | Métodos ergonómicos idiomáticos: `opt.is_some_and(predicado)` evalúa `true` solo si hay `Some` que cumple el predicado; `cond.then(\|\| valor)` convierte un booleano en `Option`. | Filtrado de PRs en [`connectors.rs`](../../crates/corvus-integrations/src/connectors.rs#L109) y campos opcionales en [`views.rs`](../../crates/corvus-desktop/src/views.rs#L1257-L1258). |

---

### 6.2. Tres ejercicios guiados de lectura

Usa estos tres recorridos sobre [`crates/corvus-integrations/src/`](../../crates/corvus-integrations/src/lib.rs), [`crates/corvus-remote/src/`](../../crates/corvus-remote/src/lib.rs) y [`crates/corvus-desktop/src/`](../../crates/corvus-desktop/src/main.rs) para conectar la teoría con el código real del repositorio.

#### Ejercicio 1: Trazar la política *loopback-first* de CDP y los conectores *secretless* (`crates/corvus-integrations/src/`)

1. Abre [`crates/corvus-integrations/src/cdp.rs`](../../crates/corvus-integrations/src/cdp.rs#L44-L95) y lee `validate_cdp_url` junto con `is_loopback_host`. Después revisa `CdpWsSession::call` (`#L393-L495`) y `inspect_selector` (`#L170-L304`).
2. Abre [`crates/corvus-integrations/src/connectors.rs`](../../crates/corvus-integrations/src/connectors.rs#L75-L322) y lee `GitHubConnector`, `LinearConnector` y `send_secretless_json` (`#L429-L576`).
3. **Preguntas para responder por tu cuenta**:
   - ¿Por qué `validate_cdp_url` rechaza una URL como `http://127.0.0.1@evil.com:9222` aunque empiece por `127.0.0.1`?
   - ¿Qué hace `CdpWsSession::call` si durante una inspección llegan mensajes WebSocket como `{"method":"DOM.documentUpdated","params":{}}` sin campo `"id"`, o si `DOM.getBoxModel` devuelve error RPC en un elemento con `display: none`?
   - En `send_secretless_json`, ¿en qué momento se comprueba si el secreto está autorizado para el host destino y qué tipo de error devuelve si un secreto de `api.github.com` intenta usarse contra `127.0.0.1`?

<details>
<summary>Guía de verificación del Ejercicio 1</summary>

- `validate_cdp_url` rechaza explícitamente cualquier URL con `username()` o `password()` antes de inspeccionar `host_str()` (y además el host real de `http://127.0.0.1@evil.com:9222` es `evil.com`, no loopback), devolviendo `CorvusError::PolicyDenied`.
- En `CdpWsSession::call`, cualquier mensaje JSON sin `"id"` se considera evento asíncrono, se registra en `debug!` y el `loop` continúa esperando la respuesta con `resp_id == cmd_id`. Y en `inspect_selector`, si `DOM.getBoxModel` devuelve `CdpCallError::Rpc`, asigna `bounding_box = None` sin abortar la captura.
- `send_secretless_json` comprueba `placeholders_for_hosts(&[host])` bajo `vault.read().await` **antes** de iniciar `EgressProxy` ni abrir ninguna conexión de red; si el secreto no existe o no autoriza ese host, retorna `Err(CorvusError::PolicyDenied(...))`.

</details>

---

#### Ejercicio 2: Verificar la cadena criptográfica E2EE y el anti-replay (`crates/corvus-remote/src/`)

1. Abre [`crates/corvus-remote/src/crypto.rs`](../../crates/corvus-remote/src/crypto.rs#L182-L359) para revisar `IdentityKeypair`, `derive_session_key`, `envelope_aad`, `encrypt_envelope` y `decrypt_envelope`.
2. Abre [`crates/corvus-remote/src/store.rs`](../../crates/corvus-remote/src/store.rs#L33-L60) (`open` con `0o600`), `#L188-L280` (`complete_pairing`), `#L308-L323` (`revoke_device`) y `#L380-L421` (`decrypt_and_verify_command`).
3. Abre [`crates/corvus-remote/src/gateway.rs`](../../crates/corvus-remote/src/gateway.rs#L40-L78) (`process_encrypted_envelope`).
4. **Preguntas para responder por tu cuenta**:
   - ¿Qué tres piezas componen el AAD que autentica `ChaCha20-Poly1305` en `envelope_aad`, y qué ocurre en el test `cha_cha20_poly1305_tamper_detection_on_ciphertext_and_aad` si se modifica `env.seq`?
   - ¿Por qué `RemoteManager::decrypt_and_verify_command` actualiza `last_seq` en SQLite **después** de llamar a `decrypt_envelope` y deserializar `RemoteCommand`, y no antes?
   - ¿Qué permisos Unix se aplican sobre `remote.db` en `RemoteManager::open` y qué secreto crítico protege esa medida?

<details>
<summary>Guía de verificación del Ejercicio 2</summary>

- `envelope_aad(device_id, seq)` forma `"corvus-e2ee-v1:{device_id}:{seq}"`. Si alguien altera `env.seq` o `env.device_id` en tránsito, la etiqueta Poly1305 deja de coincidir y `decrypt_envelope` rechaza el sobre con `CorvusError::PolicyDenied`.
- Actualizar `last_seq` después de verificar la autenticación AEAD evita que un atacante no autenticado realice Denegación de Servicio enviando un sobre falso con `seq = u64::MAX` para invalidar los mensajes futuros del dispositivo legítimo.
- `RemoteManager::open` aplica permisos `0o600` (lectura/escritura exclusiva del propietario) porque la tabla `server_identity` persiste la clave privada `X25519` (`secret_b64`) del servidor.

</details>

---

#### Ejercicio 3: Seguir el ciclo de vida no bloqueante y los tests *headless* (`crates/corvus-desktop/src/`)

1. Abre [`crates/corvus-desktop/src/main.rs`](../../crates/corvus-desktop/src/main.rs#L36-L118) para ver `CorvusDesktopApp` e `impl eframe::App for CorvusDesktopApp`, y `#L454-L545` para los tests con `egui::Context::run_ui`.
2. Abre [`crates/corvus-desktop/src/ipc.rs`](../../crates/corvus-desktop/src/ipc.rs#L129-L294) para seguir `DesktopBridge::connect`, `emit_event` y `process_command`.
3. Abre [`crates/corvus-desktop/src/views.rs`](../../crates/corvus-desktop/src/views.rs#L22-L45) y `#L634-L658` (`render_inbox_tab` con atajos `[A]` y `[X]`).
4. **Preguntas para responder por tu cuenta**:
   - ¿Qué dos canales distintos conectan a `CorvusDesktopApp` con el hilo `"corvus-desktop-ipc"`, y qué método de `egui::Context` evita que la ventana quede sin actualizarse hasta que el usuario mueva el ratón?
   - En `render_inbox_tab` (`views.rs`), ¿qué condición comprueba `ui.ctx().egui_wants_keyboard_input()` antes de disparar `DesktopCommand::DecideInbox` al pulsar `A` o `X`?
   - ¿Cómo consigue `inbox_keyboard_shortcut_a_and_x_emit_decide_commands` (`main.rs`) verificar los atajos de teclado sin abrir ninguna ventana gráfica ni arrancar `corvusd`?

<details>
<summary>Guía de verificación del Ejercicio 3</summary>

- De UI a Tokio usa `tokio::sync::mpsc::unbounded_channel::<DesktopCommand>()`, y de Tokio a UI usa `std::sync::mpsc::channel::<DesktopEvent>()` drenado con `try_recv()`. `emit_event` llama a `ctx.request_repaint()` para despertar inmediatamente el bucle de renderizado de `eframe`.
- `!ui.ctx().egui_wants_keyboard_input()` asegura que si el usuario está escribiendo dentro de un `TextEdit` (por ejemplo una ruta, prompt o selector CSS), pulsar la letra `a` o `x` escriba texto normalmente en vez de aprobar o rechazar una propuesta del Inbox.
- Instancia `CorvusDesktopApp::new_headless(...)` (con `bridge: None` y `event_rx: None`), prepara un `egui::RawInput` con `egui::Event::Key` para `Key::A` / `Key::X`, y ejecuta un frame en memoria con `ctx.run_ui(...)` invocando `app.render_ui_collecting(ui)` para inspeccionar el `Vec<DesktopCommand>` resultante.

</details>

---

## Resumen rápido de referencia (Hito 4)

- **Workspace Hito 4**: tres crates nuevos con `publish = false` (`corvus-integrations`, `corvus-remote`, `corvus-desktop`) integrados en `corvusd` (`--remote-bind`, `remote.db`) y `corvus` (`design`, `connector`, `remote`, `desktop`).
- **Desktop nativa (`eframe` / `egui 0.37` + `glow`)**: interfaz *Immediate Mode* implementando `fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame)`, sin `pkg-config` ni Electron, puente no bloqueante `DesktopBridge` (hilo Tokio + `mpsc` + `ctx.request_repaint()`) y tests *headless* deterministas con `egui::Context::run_ui`.
- **Design Mode CDP (`corvus-integrations::cdp`)**: descubrimiento por `GET /json/list` e inspección DOM/CSS/BoxModel por WebSocket JSON-RPC (`tokio-tungstenite`) filtrando eventos asíncronos sin `id` y aplicando política **loopback-first** (`validate_cdp_url`) para impedir SSRF.
- **Conectores *secretless* (`corvus-integrations::connectors`)**: `GitHubConnector` (REST) y `LinearConnector` (GraphQL) validan autorización por host en `SecretVault`, envían únicamente placeholders `CORVUS_SECRET_*` a través de `EgressProxy`, y redactan placeholders en respuestas/errores.
- **Acceso remoto E2EE (`corvus-remote`)**: identidad `X25519` (`StaticSecret` + `ZeroizeOnDrop`) persistida en SQLite `0o600`, tickets efímeros de un solo uso (`TransactionBehavior::Immediate`) con huella SHA-256, derivación `HKDF-SHA256`, cifrado `ChaCha20-Poly1305` con AAD (`device_id` + `seq`), contador monotónico anti-replay `seq > last_seq` actualizado tras autenticar, revocación inmediata y gateway HTTP `POST /v1/e2ee/command`.
