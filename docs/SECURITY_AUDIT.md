# Auditoría Integral de Seguridad y Privacidad Zero-Trust (`corvus`)

Este documento recoge la revisión completa de seguridad, privacidad y superficie web/escritorio ejecutada sobre los **13 crates** del workspace `corvus` (`corvus-core`, `corvus-git`, `corvus-sandbox`, `corvus-llm`, `corvus-graph`, `corvus-system1`, `corvus-skills`, `corvus-orchestrator`, `corvus-integrations`, `corvus-remote`, `corvus-daemon`, `corvus-cli` y `corvus-desktop`), así como los controles de endurecimiento implementados y verificados en código.

---

## 1. Metodología y Alcance

La auditoría inspeccionó estática y dinámicamente las siguientes superficies críticas en los 13 crates:

1. **Memoria e inseguridad Rust (`unsafe`)**: búsqueda en todo el workspace (Edition `2024`).
   - Único uso previo en el núcleo: `libc::geteuid()` en `corvus-core` y `corvus-daemon` para derivar la ruta segura del socket Unix (`/run/user/<uid>/corvus/corvusd.sock` con permisos `0o700` en directorio y `0o600` en socket, verificando credenciales con `SO_PEERCRED`).
   - Nuevo módulo aislado [`crates/corvus-desktop/src/webview_gtk.rs`](../crates/corvus-desktop/src/webview_gtk.rs): encapsula el enlace dinámico (`libc::dlopen` / `libc::dlsym`) contra `libgtk-3.so.0` y `libwebkit2gtk-4.1.so.0` validando punteros nulos, inicializando `CString` en stack vivo y aplicando permiso `0o600` y limpieza RAII al icono temporal.
2. **Aislamiento de ejecución y secretos (`bwrap`, `SecretVault`, `EgressProxy`, `wasmtime`)**:
   - Worktrees Git aislados sin montar `.git` padre dentro de `bwrap`.
   - `SecretVault` en memoria protegida con `zeroize` e inyección *secretless* de credenciales vía `EgressProxy` (ningún token real llega al LLM ni al proceso sandbox).
   - Skills WASM con pinning SHA-256 obligatorio en descarga remota, escáner anti-injection + cuarentena previa y ejecución acotada por `fuel` y `StoreLimits` en `wasmtime`.
3. **Privacidad en disco (bases SQLite, configuración y audio)**: revisión de permisos de creación y persistencia en `corvus-daemon`, `corvus-graph`, `corvus-system1`, `corvus-skills`, `corvus-remote` y `corvus-desktop`.
4. **Superficie HTTP/REST/WebView de `corvus-desktop` ([`web.rs`](../crates/corvus-desktop/src/web.rs), [`web_security.rs`](../crates/corvus-desktop/src/web_security.rs), [`studio_ui.html`](../crates/corvus-desktop/src/studio_ui.html))**: control de acceso, cabeceras HTTP, confinamiento de rutas de archivos, prevención XSS/CSRF/DNS-Rebinding y gestión segura de tokens.

---

## 2. Hallazgos y Remediaciones (`SEC-01` a `SEC-06`)

| ID | Severidad | Hallazgo inicial detectado | Remediación aplicada |
| :--- | :--- | :--- | :--- |
| **`SEC-01`** | **Crítica** | `/api/fs/read`, `/api/fs/write` y `/api/fs/tree` en `web.rs` aceptaban rutas arbitrarias sin confinarlas al `workspace_root` activo ni restringir tamaño, enlaces simbólicos o ficheros sensibles. | Añadidos `resolve_safe_workspace_path`, `is_forbidden_relative_path`, `is_allowed_workspace_dir` (`web.rs`) y `MAX_WEB_FILE_BYTES` de `2 MiB` (`web_security.rs`): resolución por `canonicalize`, verificación estricta dentro del workspace, bloqueo de escapes `..`, symlinks externos, `.git`, `.ssh`, `.gnupg`, `.aws`, `.netrc`, `id_rsa`, `id_ed25519` y bases SQLite `*.db` / `.db-wal` / `.db-shm`, además de impedir apuntar el workspace a `/etc`, `/proc`, `/sys`, `/dev` o `/boot`. |
| **`SEC-02`** | **Alta** | `corvus-desktop` sin `--token` permitía acceso sin token incluso al enlazar fuera de loopback, comparaba tokens sin tiempo constante y la UI conservaba `?token=` en la URL y en `localStorage`. | En `spawn_studio_server` (`web.rs`): rechazo *fail-closed* si `!bind_addr.ip().is_loopback()` sin `--token`; token efímero CSPRNG de 256 bits (`generate_ephemeral_token`, 64 hex) obligatorio en modo local; comparación con `constant_time_eq`. En `studio_ui.html` (`initTokenSecurity`): lectura inicial de `?token=`, almacenamiento en `sessionStorage`, borrado de legado en `localStorage` y limpieza inmediata de la URL con `window.history.replaceState`. |
| **`SEC-03`** | **Alta** | El servidor embebido de Studio no validaba cabeceras `Host` ni `Origin` ni emitía cabeceras estándar de endurecimiento HTTP. | Añadido `validate_origin_and_host` (`web.rs`) devolviendo `403 Forbidden` ante DNS-Rebinding (`Host` no loopback cuando `is_loopback = true`) y peticiones API *cross-origin* (`Origin` distinto de autoridad). En `write_http_response`: `Content-Security-Policy`, `X-Frame-Options: DENY`, `X-Content-Type-Options: nosniff`, `Referrer-Policy: no-referrer`, `Cross-Origin-Resource-Policy: same-origin` y `Cache-Control: no-store`. |
| **`SEC-04`** | **Media-Alta** | `studio_ui.html` contenía interpolación dinámica en atributos `onclick="..."` y diálogos bloqueantes nativos `alert()` / `prompt()`. | Eliminado el **100%** de atributos `onclick=` / `oninput=` / `onchange=` / `onkeydown=` / `ondrag*` y el **100%** de llamadas independientes `alert()` / `prompt()` / `confirm()`. Sustituidos por delegación centralizada (`[data-act]`, `[data-input]`, `[data-change]` en `setupDelegatedEvents()`), escape seguro (`escape` / `escapeAttr`), modales temáticos accesibles y sistema no bloqueante de notificaciones `.toast-stack`. |
| **`SEC-05`** | **Media** | `POST /api/settings` aceptaba desde cualquier cliente remoto rutas a binarios (`whisper_bin`, `piper_bin`, `whisper_custom_cmd`, fuentes custom o `auto_start_daemon`) y `/api/dialog/open` podía invocarse remotamente. | En `handle_api_save_settings`: cuando `!ctx.is_loopback`, se preservan sin cambios `auto_start_daemon`, fuentes custom y los binarios/modelos/comandos de voz del host (`whisper_backend = CustomCommand` bloqueado remotamente). `handle_api_dialog_open` responde `403 Forbidden` si `!ctx.is_loopback`. |
| **`SEC-06`** | **Media (Privacidad)** | Varias bases SQLite locales, la configuración `desktop.toml` y los archivos temporales WAV de voz heredaban la `umask` por defecto (`0o644` / `0o664`) y dependían de borrado manual. | Endurecidos los permisos POSIX a `0o700` en directorios y `0o600` en archivos en `corvusd.db` (`corvus-daemon/src/storage.rs`), `graph.db` (`corvus-graph/src/store.rs`), `system1.db` (`corvus-system1/src/store.rs`), `skills.db` (`corvus-skills/src/registry.rs`), `remote.db` (`corvus-remote/src/store.rs`, ya `0o600`), `desktop.toml` (`workspace.rs`) y WAVs temporales (`voice.rs` + `web.rs`), junto con `TempFileGuard` RAII para garantizar su borrado automático tras STT/TTS. |

---

## 3. Matriz de Privacidad y Telemetría

- **Telemetría externa**: **0** conexiones automáticas, **0** analítica y **0** cuentas en la nube obligatorias. Todas las llamadas de LLM (Ollama por defecto), System-One offline, Context Graph, Voice STT/TTS y WebView ocurren en local salvo autorización explícita (`network_policy`, conectores o `--bind` remoto).
- **Red y protocolos externos**:
  - **CDP Design Mode** (`corvus-integrations/src/cdp.rs`): política *loopback-first* por defecto (`127.0.0.1` / `localhost` / `::1`).
  - **Conectores GitHub / Linear** (`corvus-integrations/src/connectors.rs`): solo lectura por defecto y siempre mediante `EgressProxy` + `SecretVault` *secretless*.
  - **Gateway Móvil E2EE** (`corvus-remote`): estrictamente *opt-in* (`--remote-bind`), cifrado `X25519` + `HKDF-SHA256` + `ChaCha20-Poly1305` con AAD y contador monótono anti-replay (`seq > last_seq`).

| Recurso local en disco | Permisos directorio | Permisos archivo | Módulo responsable |
| :--- | :--- | :--- | :--- |
| Socket IPC `corvusd.sock` | `0o700` | `0o600` (+ `SO_PEERCRED`) | `crates/corvus-core`, `crates/corvus-daemon/src/server.rs` |
| `corvusd.db` | `0o700` | `0o600` | `crates/corvus-daemon/src/storage.rs` |
| `graph.db` | `0o700` | `0o600` | `crates/corvus-graph/src/store.rs` |
| `system1.db` | `0o700` | `0o600` | `crates/corvus-system1/src/store.rs` |
| `skills.db` + `skills/` | `0o700` | `0o600` | `crates/corvus-skills/src/registry.rs` |
| `remote.db` | `0o700` | `0o600` | `crates/corvus-remote/src/store.rs` |
| `desktop.toml` | `0o700` | `0o600` | `crates/corvus-desktop/src/workspace.rs` |
| WAVs temporales STT/TTS e icono SVG | — | `0o600` + borrado RAII (`Drop`) | `crates/corvus-desktop/src/{voice,web,web_security,webview_gtk}.rs` |

---

## 4. Aplicación Ejecutable de Escritorio y Revisión UI/UX

- **Ventana ejecutiva nativa igual que VS Code**: [`crates/corvus-desktop/src/main.rs`](../crates/corvus-desktop/src/main.rs), [`web.rs`](../crates/corvus-desktop/src/web.rs) (`run_studio_desktop_app`) y [`webview_gtk.rs`](../crates/corvus-desktop/src/webview_gtk.rs) abren `corvus desktop [PATH]` y `corvus-desktop [PATH]` por defecto en una **ventana de aplicación nativa GTK3 + WebKit2GTK 4.1** conectada a un puerto efímero de `127.0.0.1` con token CSPRNG, sin abrir pestañas en el navegador ni exigir cabeceras `-dev` en compilación. Se mantienen `--web` para abrir en navegador/PWA y `--native` para la ventana ligera `eframe/egui`, además del modo servidor remoto (`--bind 0.0.0.0:7878 --token <CLAVE>`).
- **Mejoras verificadas de UI/UX en [`studio_ui.html`](../crates/corvus-desktop/src/studio_ui.html)**:
  - Selector de carpeta/archivo nativo (`POST /api/dialog/open`) y botón `⬆ Subir` (`..`) en el explorador, además de filtrado de árbol sin pérdida de foco en el campo de búsqueda.
  - Editor con indentación `Tab` de 2 espacios, sincronización de desplazamiento con numeración de líneas, indicador `Ln X, Col Y` en cabecera y barra de estado, y modal de confirmación antes de descartar pestañas con cambios sin guardar.
  - Bloques de código Markdown en Chat con acciones **Copiar** y **Abrir en Editor**, y banner accionable cuando `corvusd` está desconectado.
  - Parser de Diff multi-archivo por *hunks* (`+++ b/<archivo>` y `@@ ... +<línea> @@`) con anotación exacta de archivo y línea.
  - Pestaña **Integraciones** completa: Design Mode CDP + Conectores Secretless **GitHub / Linear** (`connector_list_issues` con botón `Al Chat`) + gestión E2EE de dispositivos emparejados, revocación y alertas (`remote_list_devices`, `remote_revoke_device`, `remote_list_alerts`, `remote_start_pairing`).
  - Pestaña **Configuración** corregida para coincidir con `VoiceSettings` (`whisper_backend`, `whisper_bin`, `whisper_model`, `whisper_language`, `whisper_custom_cmd`, `piper_bin`, `piper_model`, `auto_send_after_stt`, `auto_speak_responses`) junto a una nueva tarjeta de **Seguridad y Privacidad Zero-Trust**.

---

## 5. Verificación Tras los Cambios

- **Auditoría estática de `studio_ui.html`**: `0` llamadas `alert()`/`prompt()`/`confirm()`, `0` atributos inline (`onclick=`, `oninput=`, `onchange=`, `onkeydown=`, `ondrag*`), `79/79` acciones `data-act` cubiertas en `dispatchAction` y sintaxis JS válida (`node --check` `NODE_SYNTAX_OK`).
- **Calidad y tests Rust**: `cargo fmt --all --check`, `cargo clippy -j 4 --workspace --all-targets -- -D warnings` (`0` warnings) y `cargo test -j 4 --workspace` con **181/181 tests aprobados** en los **13 crates** (incluyendo resolución real de símbolos `GTK3`/`WebKit2GTK` y tests HTTP de bloqueo *path traversal*, cabeceras de seguridad, DNS-Rebinding, CSRF Cross-Origin y rechazo sin `--token`).
- **E2E ejecutable nativo y *fail-closed***:
  - `./target/debug/corvus-desktop --no-autostart --bind 0.0.0.0:17878 --no-open` rechazado con código `1` exigiendo `--token`.
  - `timeout 4s ./target/debug/corvus-desktop --no-autostart /home/sami/Escritorio/proyectos/corvus` abrió la ventana nativa GTK3 + WebKit2GTK limpiamente sin errores ni procesos huérfanos (`exit 124` por timeout esperado).
