//! Mecanismo de seguridad (`CircuitBreaker`) para cortar bucles o consumo excesivo de recursos.

use std::time::{Duration, Instant};

use corvus_core::{CircuitBreakerConfig, CorvusError, Result};

/// Controlador de límites duros de ejecución para una corrida del agente.
#[derive(Debug, Clone)]
pub struct CircuitBreaker {
    config: CircuitBreakerConfig,
    start: Instant,
    iterations: usize,
    total_tokens: usize,
    consecutive_errors: usize,
    last_error_signature: Option<String>,
    repeated_same_error: usize,
}

impl CircuitBreaker {
    /// Crea un nuevo `CircuitBreaker` inicializando el reloj de pared desde ahora.
    #[must_use]
    pub fn new(config: CircuitBreakerConfig) -> Self {
        Self {
            config,
            start: Instant::now(),
            iterations: 0,
            total_tokens: 0,
            consecutive_errors: 0,
            last_error_signature: None,
            repeated_same_error: 0,
        }
    }

    /// Verifica límites antes de iniciar un turno LLM e incrementa el contador de iteraciones.
    pub fn check_before_turn(&mut self) -> Result<()> {
        self.check_wall_time()?;

        if self.iterations >= self.config.max_iterations {
            return Err(CorvusError::CircuitBreakerTripped(format!(
                "Se alcanzó el máximo de iteraciones permitidas ({})",
                self.config.max_iterations
            )));
        }

        if self.total_tokens >= self.config.max_total_tokens {
            return Err(CorvusError::CircuitBreakerTripped(format!(
                "Presupuesto de tokens agotado ({}/{})",
                self.total_tokens, self.config.max_total_tokens
            )));
        }

        self.iterations = self.iterations.saturating_add(1);
        Ok(())
    }

    /// Registra los tokens consumidos en un turno y dispara si supera `max_total_tokens`.
    pub fn record_tokens(&mut self, tokens: usize) -> Result<()> {
        self.total_tokens = self.total_tokens.saturating_add(tokens);
        if self.total_tokens > self.config.max_total_tokens {
            return Err(CorvusError::CircuitBreakerTripped(format!(
                "Se superó el límite máximo de tokens ({} > {})",
                self.total_tokens, self.config.max_total_tokens
            )));
        }
        Ok(())
    }

    /// Registra el resultado de una invocación de herramienta (o error de formato) y
    /// dispara si se alcanza `max_repeated_errors`.
    pub fn record_tool_outcome(&mut self, signature: &str, success: bool) -> Result<()> {
        self.check_wall_time()?;

        if success {
            self.consecutive_errors = 0;
            self.last_error_signature = None;
            self.repeated_same_error = 0;
            return Ok(());
        }

        self.consecutive_errors = self.consecutive_errors.saturating_add(1);
        if self.last_error_signature.as_deref() == Some(signature) {
            self.repeated_same_error = self.repeated_same_error.saturating_add(1);
        } else {
            self.last_error_signature = Some(signature.to_string());
            self.repeated_same_error = 1;
        }

        if self.repeated_same_error >= self.config.max_repeated_errors {
            return Err(CorvusError::CircuitBreakerTripped(format!(
                "Mismo error repetido {} veces consecutivas ('{}')",
                self.repeated_same_error, signature
            )));
        }

        if self.consecutive_errors >= self.config.max_repeated_errors {
            return Err(CorvusError::CircuitBreakerTripped(format!(
                "Demasiados errores consecutivos de herramientas ({})",
                self.consecutive_errors
            )));
        }

        Ok(())
    }

    /// Devuelve `(iterations, total_tokens)` acumulados hasta el momento.
    #[must_use]
    pub const fn stats(&self) -> (usize, usize) {
        (self.iterations, self.total_tokens)
    }

    fn check_wall_time(&self) -> Result<()> {
        let max_duration = Duration::from_secs(self.config.max_wall_time_secs);
        if self.start.elapsed() >= max_duration {
            return Err(CorvusError::CircuitBreakerTripped(format!(
                "Se superó el tiempo máximo de ejecución ({}s)",
                self.config.max_wall_time_secs
            )));
        }
        Ok(())
    }
}

impl Default for CircuitBreaker {
    fn default() -> Self {
        Self::new(CircuitBreakerConfig::default())
    }
}
