//! Contrato de errores de `corvus`.

use thiserror::Error;

/// Error unificado del espacio de trabajo `corvus`.
#[derive(Debug, Error)]
pub enum CorvusError {
    /// Fallo en operaciones de Git, worktrees o checkpoints sombra.
    #[error("error de Git: {0}")]
    Git(String),

    /// Fallo en ejecución o configuración del sandbox de aislamiento.
    #[error("error de sandbox: {0}")]
    Sandbox(String),

    /// Acción bloqueada por políticas de seguridad, red o bóveda secretless.
    #[error("política denegada: {0}")]
    PolicyDenied(String),

    /// Fallo en proveedor de LLM, parsing o compilación de contexto.
    #[error("error de LLM: {0}")]
    Llm(String),

    /// Detención preventiva por exceso de iteraciones, tokens, tiempo o errores repetidos.
    #[error("circuit breaker activado: {0}")]
    CircuitBreakerTripped(String),

    /// Fallo de comunicación por Unix Socket o protocolo IPC.
    #[error("error de IPC: {0}")]
    Ipc(String),

    /// Fallo de base de datos SQLite o persistencia de eventos.
    #[error("error de almacenamiento: {0}")]
    Storage(String),

    /// Error estándar de entrada/salida.
    #[error("error de E/S: {0}")]
    Io(#[from] std::io::Error),

    /// Error de configuración o parseo TOML/JSON.
    #[error("error de configuración: {0}")]
    Config(String),

    /// Recurso solicitado inexistente (sesión, checkpoint, secreto, etc.).
    #[error("recurso no encontrado: {0}")]
    NotFound(String),
}

/// Alias estándar de resultado para `corvus`.
pub type Result<T> = std::result::Result<T, CorvusError>;
