# Apuntes de Rust 00: Workspace y Fundamentos (con ejemplos reales de `corvus`)

> **Para quién es esta guía**: está pensada para leer y entender el código de **`corvus`** desde cero, aunque nunca hayas programado en Rust. Cada concepto se explica con fragmentos reales de [`Cargo.toml`](../../Cargo.toml) y de [`crates/corvus-core/src/`](../../crates/corvus-core/src/lib.rs).

---

## 1. Cargo y el Workspace

En Rust, **`cargo`** es la herramienta todo-en-uno: gestor de paquetes, compilador de proyectos, corredor de tests y verificador de estilo (`clippy`).

Un proyecto pequeño tiene un solo archivo `Cargo.toml`. Un proyecto modular como `corvus` usa un **Workspace**: varios subproyectos (llamados **crates**) coordinados bajo una misma raíz y un único `Cargo.lock` (que congela versiones exactas de dependencias).

Mira la cabecera real de [`Cargo.toml`](../../Cargo.toml):

```toml
[workspace]
resolver = "2"
members = [
    "crates/corvus-core",
    "crates/corvus-git",
    "crates/corvus-sandbox",
    "crates/corvus-llm",
    "crates/corvus-daemon",
    "crates/corvus-cli",
]

[workspace.package]
version = "0.1.0"
edition = "2024"

[workspace.lints.clippy]
all = "warn"
```

Qué significa cada bloque:
- `members`: lista los 6 crates del proyecto. Cada carpeta tiene su propio `Cargo.toml`.
- `edition = "2024"`: Rust evoluciona por "ediciones" compatibles entre sí; `2024` es la edición moderna usada en todo `corvus`.
- `[workspace.lints.clippy]`: activa `clippy` (el analizador estático oficial de Rust que detecta errores sutiles o código poco idiomático).
- `[workspace.dependencies]`: define una sola vez las versiones de librerías externas (`tokio`, `serde`, `thiserror`, `zeroize`, `ratatui`, etc.) e internas (`corvus-core`, `corvus-git`, `corvus-sandbox`, `corvus-llm`), para que todos los crates usen exactamente la misma versión.

### ¿Qué significa `publish = false`?

Si abres [`crates/corvus-core/Cargo.toml`](../../crates/corvus-core/Cargo.toml) (y cualquiera de los otros 5 `crates/*/Cargo.toml`), verás:

```toml
[package]
name = "corvus-core"
version.workspace = true
edition.workspace = true
publish = false
```

- `version.workspace = true` y `edition.workspace = true` heredan esos valores del `Cargo.toml` raíz.
- `publish = false` (Decisión **D-19**) prohíbe explícitamente a Cargo subir el crate al registro público `crates.io`. Si alguien ejecutara `cargo publish` por accidente, Cargo abortaría la operación.

---

## 2. Crates, módulos (`mod`), visibilidad (`pub`) y `pub use`

En Rust hay dos tipos principales de crates:
1. **Crate librería (`src/lib.rs`)**: no se ejecuta directamente; expone tipos y funciones para otros crates. Ejemplos: `corvus-core`, `corvus-git`, `corvus-sandbox`, `corvus-llm`.
2. **Crate binario (`[[bin]]`, `src/main.rs`)**: produce un ejecutable con función `fn main()`. En `corvus` hay dos binarios:
   - `corvusd` en [`crates/corvus-daemon/Cargo.toml`](../../crates/corvus-daemon/Cargo.toml)
   - `corvus` en [`crates/corvus-cli/Cargo.toml`](../../crates/corvus-cli/Cargo.toml)

Dentro de un crate, el código se organiza en **módulos** (`mod`). En Rust, **todo es privado por defecto** (a diferencia de Python o JS). Para que otro archivo o crate pueda ver un módulo, tipo, campo o función, hay que marcarlo con **`pub`**.

Así se ve [`crates/corvus-core/src/lib.rs`](../../crates/corvus-core/src/lib.rs):

```rust
pub mod error;
pub mod ipc;
pub mod traits;
pub mod types;

pub use error::{CorvusError, Result};
pub use ipc::{
    HealthStatus, IpcPayload, IpcRequest, IpcResponse, default_db_path, default_runtime_dir,
    default_socket_path,
};
```

- `pub mod error;` le dice al compilador: "busca el archivo `src/error.rs` y haz público ese módulo".
- `pub use ...` re-exporta símbolos en la raíz del crate. Gracias a eso, otro crate puede escribir `use corvus_core::CapabilityProfile;` sin necesidad de recordar si vivía en `types`, `traits` o `ipc`.

---

## 3. `struct`: modelar datos con seguridad

Un `struct` agrupa datos relacionados con tipos estrictos. En `corvus-core` verás dos estilos muy usados en Rust:

### A) `struct` clásico con campos nombrados

Por ejemplo, en [`crates/corvus-core/src/types.rs`](../../crates/corvus-core/src/types.rs):

```rust
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SecretMetadata {
    pub name: String,
    pub placeholder: String,
    pub allowed_hosts: Vec<String>,
}
```

- Cada campo tiene un tipo fijo (`String` para texto propietario en memoria dinámica; `Vec<String>` para una lista extensible).
- Si falta un campo al construir `SecretMetadata`, el programa **no compila**.

### B) El patrón *Newtype* (`struct` tupla)

En lenguajes sin tipos fuertes, es fácil pasar por error un `project_id` donde la función esperaba un `session_id` (ambos serían un `Uuid` o un `String`). Rust resuelve esto casi sin coste en tiempo de ejecución envolviendo el tipo en un `struct` propio:

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ProjectId(pub Uuid);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SessionId(pub Uuid);
```

Aunque ambos envuelven un `Uuid`, para el compilador `ProjectId` y `SessionId` son tipos incompatibles. Si intentas pasar un `ProjectId` a una función que pide `SessionId`, el compilador te detiene al instante.

---

## 4. `enum`: variantes que transportan datos

En C, Java o TypeScript básico, un `enum` suele ser solo una lista de constantes numéricas o cadenas. En Rust, un `enum` es un **tipo suma** (suma algebraica): **cada variante puede tener forma y datos completamente distintos**.

Ejemplos reales de [`crates/corvus-core/src/types.rs`](../../crates/corvus-core/src/types.rs):

```rust
pub enum CapabilityProfile {
    #[default]
    LocalCompact,
    LocalMedium,
    Frontier,
}
```

Y un ejemplo más poderoso con datos dentro de cada variante (`NetworkPolicy`):

```rust
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(tag = "mode", content = "hosts", rename_all = "snake_case")]
pub enum NetworkPolicy {
    /// Sin acceso a red (`--unshare-net` en Linux).
    #[default]
    DenyAll,
    /// Solo tráfico HTTP/HTTPS proxy hacia dominios en lista blanca.
    Allowlist(Vec<String>),
}
```

Fíjate en la elegancia:
- Si la red está desactivada (`DenyAll`), **no existe** ninguna lista de hosts vacía que pueda confundir a nadie.
- Solo cuando la variante es `Allowlist`, existe el `Vec<String>` con los dominios permitidos.
- Lo mismo ocurre en `MemoryScope` ([`traits.rs`](../../crates/corvus-core/src/traits.rs)): `MemoryScope::Project(ProjectId)` lleva el identificador del proyecto, mientras que `MemoryScope::Global` no lleva ninguno.
- Y en `IpcRequest` ([`ipc.rs`](../../crates/corvus-core/src/ipc.rs)): `IpcRequest::Ping` no tiene argumentos, mientras `IpcRequest::CreateSession { repo_path, branch_name, model, profile, network_policy }` lleva sus cinco campos tipados.

Para inspeccionar un `enum` se usa `match`, y el compilador **obliga a cubrir todos los casos posibles**:

```rust
match profile {
    Self::LocalCompact => write!(f, "local-compact"),
    Self::LocalMedium => write!(f, "local-medium"),
    Self::Frontier => write!(f, "frontier"),
}
```

Si mañana añadimos una cuarta variante a `CapabilityProfile`, el compilador señalará automáticamente cada `match` que falte por actualizar en todo el workspace.

---

## 5. `Option<T>`: adiós al `null`

Rust **no tiene `null`, `nil` ni `undefined`**. Cuando un valor puede existir o no, se expresa explícitamente en el tipo mediante el enum estándar `Option<T>`:

```rust
pub enum Option<T> {
    Some(T),
    None,
}
```

Ejemplos reales en `corvus-core`:
- En `ChatMessage` ([`traits.rs`](../../crates/corvus-core/src/traits.rs)):
  `pub tool_call_id: Option<String>` -> un mensaje del usuario no tiene `tool_call_id` (`None`), mientras que la respuesta de una herramienta sí (`Some("call_123".into())`).
- En `MemoryNodeSummary` ([`traits.rs`](../../crates/corvus-core/src/traits.rs)):
  `pub valid_to: Option<DateTime<Utc>>` -> si un hecho sigue vigente hoy, `valid_to` es `None`; cuando caduca o es superado en el Context Graph Temporal, pasa a `Some(fecha)`.
- En `IpcRequest::CreateSession` ([`ipc.rs`](../../crates/corvus-core/src/ipc.rs)):
  `branch_name: Option<String>` -> el usuario puede indicar un nombre de rama o dejar `None` para que `corvus` genere uno automáticamente.

Nunca puedes usar un `Option<String>` como si fuera un `String` por accidente; antes debes extraerlo de forma segura (`match`, `if let Some(x) = ...`, `.unwrap_or(...)`, etc.).

---

## 6. `Result<T, E>` y el operador `?`

En lugar de excepciones invisibles (`throw` / `try-catch`) que pueden explotar en cualquier línea sin previo aviso, Rust usa el enum `Result<T, E>`:

```rust
pub enum Result<T, E> {
    Ok(T),   // Éxito, contiene el valor T
    Err(E),  // Fallo, contiene el error E
}
```

En [`crates/corvus-core/src/error.rs`](../../crates/corvus-core/src/error.rs), `corvus` define un alias cómodo para no repetir siempre `CorvusError`:

```rust
pub type Result<T> = std::result::Result<T, CorvusError>;
```

Así, cuando una función en [`types.rs`](../../crates/corvus-core/src/types.rs) devuelve `Result<Self>`, significa `std::result::Result<Self, CorvusError>`:

```rust
impl ProjectPolicy {
    pub fn from_toml_str(input: &str) -> Result<Self> {
        toml::from_str(input)
            .map_err(|e| CorvusError::Config(format!("Error parseando .corvus-policy.toml: {e}")))
    }
}
```

### ¿Qué hace el operador `?`?

Cuando dentro de una función que devuelve `Result<T, E>` llamas a otra operación que también devuelve `Result`, poner `?` al final significa:
- Si fue `Ok(valor)`, desenvuelve `valor` y sigue en la línea siguiente.
- Si fue `Err(error)`, **retorna inmediatamente** ese `Err` hacia quien llamó a nuestra función (convirtiendo el error si hace falta).

Ejemplo conceptual dentro de `corvus`:
```rust
fn cargar_politica(ruta: &std::path::Path) -> corvus_core::Result<corvus_core::ProjectPolicy> {
    let contenido = std::fs::read_to_string(ruta)?; // Si falla I/O, devuelve CorvusError::Io
    let politica = corvus_core::ProjectPolicy::from_toml_str(&contenido)?; // Si falla TOML, devuelve CorvusError::Config
    Ok(politica)
}
```
Sin bloques `try/catch` anidados y con cada punto de fallo visible a simple vista gracias al `?`.

---

## 7. `trait` como contrato portable

Un `trait` define **qué capacidades debe tener un tipo**, sin importar cómo las implemente internamente (similar a una `interface` en Go/TypeScript/Java, pero sin herencia de clases).

En `corvus`, los `traits` de [`crates/corvus-core/src/traits.rs`](../../crates/corvus-core/src/traits.rs) son la clave para mantener la portabilidad (D-07) y el acoplamiento limpio entre hitos:

```rust
#[async_trait]
pub trait SandboxProvider: Send + Sync {
    async fn execute(&self, req: SandboxExecRequest) -> Result<SandboxExecOutput>;
    fn name(&self) -> &'static str;
    fn is_available(&self) -> bool;
}

#[async_trait]
pub trait LlmProvider: Send + Sync {
    async fn chat(&self, req: CompiledLlmRequest) -> Result<LlmResponse>;
    async fn list_models(&self) -> Result<Vec<ModelInfo>>;
    fn provider_name(&self) -> &'static str;
}
```

Por qué esto importa tanto:
- **`SandboxProvider`**: hoy `corvus-sandbox` lo implementa para Linux usando `bwrap` (D-14). Si en el futuro `corvus` soporta macOS o Windows, bastará con crear otra implementación de `SandboxProvider`; el daemon `corvusd` no cambia.
- **`LlmProvider`**: permite enchufar Ollama local (`gemma4:e4b-it-qat`), otro servidor local o una API remota detrás de la misma firma `chat(&self, req: CompiledLlmRequest)`.
- **`MemoryGraph`, `DecisionPlane`, `SkillRegistry`, `AgentBackend`**: permiten diseñar hoy la arquitectura del Hito 2 y Hito 3 en `corvus-core` mientras Hito 1 se concentra en la base ejecutable.

*(Nota: `: Send + Sync` y `#[async_trait]` indican al compilador que estos contratos son seguros entre hilos y soportan métodos `async`; los veremos en detalle en el apunte `01-ownership-sandbox-async.md`).*

---

## 8. Macros `#[derive(...)]` y atributos `#[serde(...)]`

En Rust casi no hay "magia en tiempo de ejecución" ni reflexión lenta. En su lugar, las **macros** generan código Rust real en tiempo de compilación.

Mira esta línea típica en [`crates/corvus-core/src/types.rs`](../../crates/corvus-core/src/types.rs):

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CircuitBreakerConfig {
    pub max_iterations: usize,
    pub max_total_tokens: usize,
    pub max_wall_time_secs: u64,
    pub max_repeated_errors: usize,
}
```

Qué genera automáticamente el compilador por cada nombre dentro de `#[derive(...)]`:
- `Debug`: permite imprimir el valor al depurar con `{:?}` en logs o errores.
- `Clone`: permite crear una copia explícita llamando a `.clone()`.
- `Copy`: permite copiar el valor bit a bit automáticamente al asignarlo (solo es válido cuando todos los campos son de tamaño fijo en pila, como números o `Uuid`; por eso `CircuitBreakerConfig` o `CapabilityProfile` tienen `Copy`, mientras que `WorktreeInfo` —que contiene `PathBuf` y `String` en memoria dinámica— solo tiene `Clone`).
- `PartialEq`, `Eq`: permiten comparar dos valores con `==` y `!=` (muy útil en tests como `assert_eq!(req, decoded)` en [`lib.rs`](../../crates/corvus-core/src/lib.rs)).
- `Hash`: permite usar el tipo como clave en un `HashMap` o `HashSet` (por ejemplo `SessionId` o `GraphView`).
- `Default`: permite crear valores por defecto con `::default()` (en `enum` se marca una variante con `#[default]`, como `CapabilityProfile::LocalCompact` o `NetworkPolicy::DenyAll`).
- `Serialize`, `Deserialize` (de `serde`): generan el código para convertir ese struct/enum a JSON o TOML y viceversa.

### Atributos `#[serde(...)]` útiles que verás en `corvus-core`

- `#[serde(transparent)]` (en `ProjectId`, `SessionId`, `TaskId`, `CheckpointId`): hace que en JSON se serialice directamente como `"uuid-..."` o `"0001-init"`, sin envolverlo en un objeto extra.
- `#[serde(rename_all = "snake_case")]` o `"kebab-case"`: convierte nombres Rust `PascalCase` (p. ej. `LocalCompact`) a `"local-compact"` en TOML/JSON.
- `#[serde(tag = "op", content = "args", rename_all = "snake_case")]` (en `IpcRequest`): produce JSON limpio y autodocumentado, por ejemplo:
  `{"op":"create_session","args":{"repo_path":"/tmp/repo",...}}`
- `#[serde(default)]` (en `ProjectPolicy`, `SandboxPolicy`, `CircuitBreakerConfig`): si un usuario escribe un `.corvus-policy.toml` parcial (solo `[circuit_breaker]`), `serde` rellena los demás campos con sus valores `Default` en lugar de fallar.

---

## 9. Cómo leer un archivo Rust de `corvus` paso a paso

Cuando abras cualquier archivo en `crates/corvus-core/src/`:
1. **Arriba (`//! ...` y `use ...`)**: el comentario de cabecera explica el módulo y los `use` muestran de qué otros módulos o crates toma piezas.
2. **Tipos de datos (`struct` / `enum`)**: te dicen qué conceptos existen y qué estados son válidos (y cuáles imposibles).
3. **Bloques `impl Tipo { ... }` e `impl Trait for Tipo { ... }`**: contienen los métodos del tipo (p. ej. `CapabilityProfile::capabilities(self)` o `ProjectPolicy::from_toml_str(input)`).
4. **Tests (`#[cfg(test)] mod tests { ... }`)**: como al final de [`crates/corvus-core/src/lib.rs`](../../crates/corvus-core/src/lib.rs); son la mejor documentación viva de cómo se construyen y usan esos tipos.

En el siguiente apunte ([`01-ownership-sandbox-async.md`](./01-ownership-sandbox-async.md)) pasamos al corazón único de Rust: *ownership*, *borrowing*, concurrencia con `tokio` y `Arc<RwLock<T>>`, `zeroize` para secretos, `thiserror` y el canal IPC con `SO_PEERCRED`.
