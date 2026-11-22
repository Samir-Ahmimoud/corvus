# Apuntes de Rust 01: Ownership, Concurrencia, Sandbox y Protocolo IPC

> **Objetivo**: entender las piezas que hacen seguro y rápido a **`corvus`** en producción: cómo Rust gestiona la memoria sin *Garbage Collector*, cómo comparte estado entre tareas asíncronas, cómo borra secretos de la RAM con `zeroize`, cómo modela errores con `thiserror` y cómo autentica la comunicación local por Unix Socket con `SO_PEERCRED`.

---

## 1. Ownership y Borrowing (`&T`, `&mut T`)

En C/C++ tú liberas la memoria a mano (`free`), con riesgo de olvidar liberarla o usar un puntero ya liberado. En Python/Java/Go un *Garbage Collector* pausa el programa periódicamente para limpiar objetos.

Rust sigue una tercera vía verificada **en tiempo de compilación**:

### Las 3 reglas de Ownership (Propiedad)
1. Cada valor en Rust tiene una variable que es su **dueño único** (*owner*).
2. Solo puede haber **un dueño a la vez** (si asignas un `String` a otra variable, la propiedad se **mueve**, no se duplica silenciosamente).
3. Cuando el dueño sale del ámbito (`}`), Rust libera automáticamente la memoria de forma determinística (`drop`).

### Borrowing (Préstamo): `&T` y `&mut T`

Mover valores todo el tiempo sería incómodo; por eso existen las **referencias** (préstamos), donde prestas acceso sin ceder la propiedad:
- **`&T` (referencia compartida / inmutable)**: solo lectura. Puedes tener **muchos** lectores `&T` al mismo tiempo.
- **`&mut T` (referencia exclusiva / mutable)**: lectura y escritura. Solo puede existir **una única** `&mut T` activa sobre ese dato en un momento dado, y sin ningún `&T` simultáneo.

> **Por qué esto evita bugs graves**: al prohibir múltiples escritores o un lector mientras alguien modifica el dato, Rust elimina *data races* y punteros colgantes antes siquiera de ejecutar el binario.

### Cómo se ve en `crates/corvus-core/src/`

1. **`&self` (lectura prestada)**:
   En [`crates/corvus-core/src/types.rs`](../../crates/corvus-core/src/types.rs):
   ```rust
   impl CheckpointId {
       pub fn as_str(&self) -> &str {
           &self.0
       }
   }
   ```
   `as_str` no clona el `String` interno ni toma posesión de `CheckpointId`; simplemente presta una vista de solo lectura (`&str`) válida mientras exista el `CheckpointId`.

2. **`&str` en argumentos**:
   ```rust
   impl ProjectPolicy {
       pub fn from_toml_str(input: &str) -> Result<Self> { ... }
   }
   ```
   Aceptar `input: &str` permite pasar tanto un literal `"..."` como un `&String` cargado de disco sin reservar memoria extra.

3. **`&'static str` en traits**:
   En [`crates/corvus-core/src/traits.rs`](../../crates/corvus-core/src/traits.rs):
   ```rust
   fn name(&self) -> &'static str;
   ```
   `'static` indica que la cadena vive durante toda la ejecución del programa (por ejemplo un literal fijo como `"linux-bwrap"` compilado dentro del binario).

---

## 2. Compartir estado entre tareas concurrentes: `Arc<RwLock<T>>`

En un daemon como `corvusd` ([`crates/corvus-daemon/`](../../crates/corvus-daemon/Cargo.toml)) hay varias tareas concurrentes ejecutándose a la vez:
- Un bucle escuchando nuevas conexiones de `corvus` CLI/TUI en el socket IPC.
- Tareas ejecutando prompts del LLM o comandos en `bwrap`.
- Peticiones de estado (`Health`, `ListSessions`, `GetDiff`).

Si intentaras pasar un `&mut HashMap<SessionId, ...>` normal a dos tareas distintas de `tokio`, el compilador lo rechazaría de inmediato porque violaría la regla de exclusividad de `&mut`.

La solución estándar en Rust se llama **`Arc<RwLock<T>>`**, y cada letra tiene un propósito exacto:

1. **`Arc<T>` (*Atomic Reference Counting*)**:
   Permite tener **múltiples co-dueños** del mismo recurso entre distintos hilos/tareas usando un contador atómico seguro entre hilos (`Send + Sync`). Llamar a `.clone()` sobre un `Arc` **no clona el dato `T`**, solo incrementa el contador de referencias (cuesta nanosegundos). Cuando la última tarea suelta su `Arc`, `T` se destruye.
2. **`RwLock<T>` (*Read-Write Lock*)**:
   Recupera la regla de Rust en tiempo de ejecución:
   - `.read()` permite múltiples lectores simultáneos (p. ej. varias pantallas TUI consultando sesiones).
   - `.write()` espera a que no haya lectores ni otros escritores y concede acceso mutable exclusivo (p. ej. registrar una nueva sesión o actualizar su estado).

### Regla práctica importante con `tokio`
- Si usas `std::sync::RwLock`, **nunca mantengas el *guard* de lectura/escritura vivo al cruzar un `.await`** (sino bloquearías un hilo trabajador del runtime); copia/extrae lo que necesites en un bloque `{ ... }` corto y suelta el lock antes de hacer `.await`.
- Si necesitas mantener el lock a través de un `.await` (por ejemplo, coordinando I/O secuencial sobre una sesión), usa `tokio::sync::RwLock` (incluido en `tokio = { version = "1", features = ["full"] }` en [`Cargo.toml`](../../Cargo.toml)).

---

## 3. Programación asíncrona (`async`/`await`) con `tokio`

Mientras `corvusd` espera la respuesta HTTP de Ollama (`gemma4:e4b-it-qat`), lee del Unix Socket o espera a que termine un proceso en `bwrap`, no queremos desperdiciar un hilo entero del sistema operativo dormido por cada operación.

### Cómo funciona `async`/`await` en Rust
- Una función `async fn` **no se ejecuta al llamarla**: devuelve una máquina de estados perezosa llamada `Future`.
- Nada ocurre hasta que haces **`.await`**, momento en que la tarea cede el control al *executor* (**`tokio`**) si la operación de red/disco aún no está lista, permitiendo que otras tareas avancen en el mismo pool de hilos.

### ¿Por qué aparece `#[async_trait]` en `corvus-core/src/traits.rs`?

Si miras [`Cargo.toml`](../../Cargo.toml) y [`crates/corvus-core/src/traits.rs`](../../crates/corvus-core/src/traits.rs), verás:

```rust
#[async_trait]
pub trait SandboxProvider: Send + Sync {
    async fn execute(&self, req: SandboxExecRequest) -> Result<SandboxExecOutput>;
    fn name(&self) -> &'static str;
    fn is_available(&self) -> bool;
}
```

El motivo técnico es sencillo:
- Cada `async fn` genera un tipo de `Future` anónimo distinto según quien lo implemente.
- Cuando `corvusd` quiere guardar un proveedor genérico en runtime mediante *dynamic dispatch* (p. ej. `Arc<dyn SandboxProvider>` o `Arc<dyn LlmProvider>`), el compilador necesita que todas las implementaciones devuelvan una forma uniforme con tamaño conocido (`Pin<Box<dyn Future<...> + Send>>`).
- La macro `#[async_trait]` (del crate `async-trait = "0.1"` en [`Cargo.toml`](../../Cargo.toml)) reescribe automáticamente el método para hacerlo compatible con `dyn Trait` y con tareas multi-hilo (`Send + Sync`).

### Primitivas de `tokio` más útiles en `corvus`
- `tokio::spawn(async move { ... })`: lanza una tarea concurrente en segundo plano (p. ej. atender cada conexión IPC entrante).
- `tokio::time::timeout(...)`: aplica límites duros como `ResourceLimits.timeout_secs` o `CircuitBreakerConfig.max_wall_time_secs`.
- `tokio::process::Command`: ejecuta `git` o `bwrap` sin bloquear el hilo de `tokio`.
- `tokio::select!`: espera a la primera de varias ramas (por ejemplo, que termine el comando en sandbox o que llegue una señal de cancelación / *timeout*).

---

## 4. `zeroize`: borrar secretos de la memoria RAM (D-14)

Normalmente, cuando un `String` normal sale de ámbito en Rust:
1. Se libera el puntero al *heap* para que el sistema pueda reutilizar esa página.
2. **Los bytes originales del secreto siguen intactos en RAM** hasta que otro dato los sobrescriba por casualidad.

En un proceso de seguridad como la bóveda *Secretless* de `corvus-sandbox`, dejar tokens o API keys residuales en memoria libre supone riesgo ante volcados de memoria (*core dumps*), *swap* o errores futuros.

Además, si un programador intenta hacer manualmente `for b in bytes { *b = 0; }` justo antes de liberar un buffer, **el compilador optimizador puede eliminar ese bucle** (*Dead Store Elimination*) al detectar que nadie volverá a leer esa variable antes de hacer `drop`.

### Cómo lo resuelve `zeroize`

En [`Cargo.toml`](../../Cargo.toml) y [`crates/corvus-sandbox/Cargo.toml`](../../crates/corvus-sandbox/Cargo.toml) se incluye:

```toml
zeroize = { version = "1.8", features = ["derive"] }
```

`zeroize` utiliza operaciones volátiles / barreras del compilador que garantizan que la sobrescritura con ceros **nunca será eliminada por el optimizador**. Con `#[derive(Zeroize, ZeroizeOnDrop)]` (o usando `Zeroizing<String>`), en cuanto el secreto sale de ámbito o se cierra el daemon, su memoria queda borrada automáticamente.

En el diseño *Secretless* de `corvus`:
- El dato sensible vive encapsulado en `corvus-sandbox` protegido con `zeroize` (solo accesible para el proxy HTTP *allowlist*).
- El resto del sistema y el IPC solo intercambian `SecretMetadata { name, placeholder, allowed_hosts }` ([`types.rs`](../../crates/corvus-core/src/types.rs)).

---

## 5. `thiserror` (y `anyhow`) para manejo de errores

En el ecosistema Rust hay una división muy sana que `corvus` sigue al pie de la letra en [`Cargo.toml`](../../Cargo.toml):
- **`thiserror`** en crates librería (`corvus-core`, `corvus-git`, `corvus-sandbox`, `corvus-llm`): define enums de error estructurados que el código llamador puede inspeccionar con `match`.
- **`anyhow`** en crates binarios (`corvus-daemon`, `corvus-cli`): simplifica encadenar contexto legible en `main()` y logs cuando cualquier error termina reportándose al usuario o al canal IPC.

Mira cómo [`crates/corvus-core/src/error.rs`](../../crates/corvus-core/src/error.rs) usa `thiserror`:

```rust
use thiserror::Error;

#[derive(Debug, Error)]
pub enum CorvusError {
    #[error("error de Git: {0}")]
    Git(String),

    #[error("política denegada: {0}")]
    PolicyDenied(String),

    #[error("circuit breaker activado: {0}")]
    CircuitBreakerTripped(String),

    #[error("error de E/S: {0}")]
    Io(#[from] std::io::Error),
    // ...
}
```

Dos detalles clave:
1. `#[error("...")]` genera automáticamente el trait `Display` (mensaje legible para humanos) y el trait estándar `std::error::Error`.
2. `#[from] std::io::Error` genera automáticamente `From<std::io::Error> for CorvusError`: gracias a eso, cualquier función que devuelva `corvus_core::Result<T>` puede hacer `std::fs::read_to_string(path)?` y el compilador convierte el `io::Error` en `CorvusError::Io(...)` de forma automática.

---

## 6. Protocolo JSON-lines por Unix Domain Socket y `SO_PEERCRED`

Para comunicar el cliente `corvus` (`corvus-cli`) con el daemon `corvusd` (`corvus-daemon`), `corvus` no abre un puerto TCP en `localhost` (que obligaría a gestionar puertos ocupados, firewall o tokens Bearer frente a otros procesos/usuarios de la misma máquina). Usa un **Unix Domain Socket** en Linux.

### 6.1. Dónde vive el socket y cómo se resuelve

En [`crates/corvus-core/src/ipc.rs`](../../crates/corvus-core/src/ipc.rs):
- `default_runtime_dir()` comprueba `XDG_RUNTIME_DIR` y devuelve `$XDG_RUNTIME_DIR/corvus`.
- Si esa variable no está definida, consulta el UID efectivo actual mediante `libc::geteuid()` y usa `/tmp/corvus-{uid}`.
- `default_socket_path()` apunta a `corvusd.sock` dentro de ese directorio.

### 6.2. Qué es JSON-lines (NDJSON)

Cada petición (`IpcRequest`) y cada respuesta (`IpcResponse`) se serializan con `serde_json::to_string` en **una única línea JSON** seguida de salto de línea `\n`:

```json
{"op":"ping"}
```
Respuesta de `corvusd`:
```json
{"status":"ok","payload":{"kind":"pong"}}
```

O en caso de error:
```json
{"status":"err","code":"policy_denied","message":"host no permitido en allowlist"}
```

Ventajas de JSON-lines sobre Unix Socket:
- **Framing trivial**: con `tokio::io::BufReader` + `.read_line(...)` sabes exactamente dónde empieza y acaba cada mensaje.
- **Tipado estricto en Rust**: si añades o cambias un campo en `IpcRequest`, `IpcResponse` o `IpcPayload`, tanto `corvus-cli` como `corvus-daemon` comparten la misma definición en `corvus-core` y verifican la serialización en compilación (como en el test `ipc_roundtrip_serialization_works` de [`crates/corvus-core/src/lib.rs`](../../crates/corvus-core/src/lib.rs)).

### 6.3. Autenticación local sin contraseñas con `SO_PEERCRED`

¿Cómo sabe `corvusd` que quien se conecta a `corvusd.sock` es realmente el usuario propietario del daemon y no otro usuario del sistema Linux?

En Linux, los Unix Domain Sockets permiten consultar la opción **`SO_PEERCRED`** directamente al kernel (disponible vía el crate `libc`, ya enlazado en [`crates/corvus-daemon/Cargo.toml`](../../crates/corvus-daemon/Cargo.toml)):
1. Al aceptar un cliente (`UnixStream`), el daemon obtiene el descriptor de archivo (`AsRawFd`).
2. Consulta `getsockopt(fd, SOL_SOCKET, SO_PEERCRED, &mut ucred, &mut len)`.
3. El **kernel Linux** rellena la estructura `libc::ucred` con tres campos infalsificables del proceso remoto:
   - `pid`: identificador del proceso cliente.
   - `uid`: usuario efectivo del proceso cliente.
   - `gid`: grupo del proceso cliente.
4. `corvusd` comprueba que `ucred.uid == libc::geteuid()` (o `uid == 0` si aplicase política administrativa). Si no coincide, cierra la conexión inmediatamente antes de leer o ejecutar ningún `IpcRequest`.

Con esto se obtiene autenticación fuerte a nivel de sistema operativo, cero secretos compartidos en disco y cero configuración manual para el usuario.
