//! Gestor persistente de cuentas de proveedores LLM, detección de CLIs y router dinámico.

use std::fmt;
use std::fs::{self, Permissions};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use async_trait::async_trait;
use corvus_core::{
    AccountTestResult, AuthMode, CapabilityProfile, ChatMessage, ChatRole, CliAccountStatus,
    CompiledLlmRequest, CorvusError, LlmProvider, LlmResponse, ModelInfo, ProviderAccountInput,
    ProviderAccountSummary, ProviderKind, Result,
};
use corvus_llm::{AnthropicProvider, GeminiProvider, OllamaProvider, OpenAiCompatProvider};
use serde::{Deserialize, Serialize};
use tokio::sync::RwLock;
use tracing::warn;

#[derive(Clone, Serialize, Deserialize)]
struct StoredAccount {
    id: String,
    label: String,
    provider: ProviderKind,
    auth_mode: AuthMode,
    base_url: String,
    default_model: String,
    #[serde(default)]
    models: Vec<String>,
    #[serde(default)]
    secret_token: Option<String>,
    #[serde(default)]
    account_hint: Option<String>,
    #[serde(default)]
    oauth_client_id: Option<String>,
}

impl fmt::Debug for StoredAccount {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StoredAccount")
            .field("id", &self.id)
            .field("label", &self.label)
            .field("provider", &self.provider)
            .field("auth_mode", &self.auth_mode)
            .field("base_url", &self.base_url)
            .field("default_model", &self.default_model)
            .field("models", &self.models)
            .field(
                "secret_token",
                &self.secret_token.as_ref().map(|_| "[REDACTED]"),
            )
            .field("account_hint", &self.account_hint)
            .field("oauth_client_id", &self.oauth_client_id)
            .finish()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct AccountsFile {
    active_account_id: String,
    accounts: Vec<StoredAccount>,
}

fn default_base_url_for(provider: ProviderKind) -> &'static str {
    match provider {
        ProviderKind::Ollama => corvus_llm::DEFAULT_OLLAMA_URL,
        ProviderKind::OpenAi | ProviderKind::OpenAiCompatible => "https://api.openai.com/v1",
        ProviderKind::Anthropic => "https://api.anthropic.com",
        ProviderKind::Gemini => "https://generativelanguage.googleapis.com",
    }
}

fn default_accounts_catalog() -> AccountsFile {
    AccountsFile {
        active_account_id: "ollama".to_string(),
        accounts: vec![
            StoredAccount {
                id: "ollama".to_string(),
                label: "Ollama Local".to_string(),
                provider: ProviderKind::Ollama,
                auth_mode: AuthMode::None,
                base_url: corvus_llm::DEFAULT_OLLAMA_URL.to_string(),
                default_model: "gemma4:e4b-it-qat".to_string(),
                models: vec!["gemma4:e4b-it-qat".to_string(), "gemma4:e4b".to_string()],
                secret_token: None,
                account_hint: Some("Motor local en 127.0.0.1:11434".to_string()),
                oauth_client_id: None,
            },
            StoredAccount {
                id: "openai".to_string(),
                label: "OpenAI".to_string(),
                provider: ProviderKind::OpenAi,
                auth_mode: AuthMode::ApiKey,
                base_url: "https://api.openai.com/v1".to_string(),
                default_model: "gpt-4o".to_string(),
                models: vec![
                    "gpt-4o".to_string(),
                    "gpt-4.1".to_string(),
                    "o3-mini".to_string(),
                    "gpt-4o-mini".to_string(),
                ],
                secret_token: None,
                account_hint: None,
                oauth_client_id: None,
            },
            StoredAccount {
                id: "anthropic".to_string(),
                label: "Claude (Anthropic)".to_string(),
                provider: ProviderKind::Anthropic,
                auth_mode: AuthMode::ApiKey,
                base_url: "https://api.anthropic.com".to_string(),
                default_model: "claude-sonnet-4-20250514".to_string(),
                models: vec![
                    "claude-sonnet-4-20250514".to_string(),
                    "claude-opus-4-20250514".to_string(),
                    "claude-3-7-sonnet-latest".to_string(),
                    "claude-3-5-haiku-latest".to_string(),
                ],
                secret_token: None,
                account_hint: None,
                oauth_client_id: None,
            },
            StoredAccount {
                id: "gemini".to_string(),
                label: "Google Gemini".to_string(),
                provider: ProviderKind::Gemini,
                auth_mode: AuthMode::ApiKey,
                base_url: "https://generativelanguage.googleapis.com".to_string(),
                default_model: "gemini-2.5-flash".to_string(),
                models: vec![
                    "gemini-2.5-pro".to_string(),
                    "gemini-2.5-flash".to_string(),
                    "gemini-2.0-flash".to_string(),
                ],
                secret_token: None,
                account_hint: None,
                oauth_client_id: None,
            },
            StoredAccount {
                id: "openrouter".to_string(),
                label: "OpenRouter / Compatible".to_string(),
                provider: ProviderKind::OpenAiCompatible,
                auth_mode: AuthMode::ApiKey,
                base_url: "https://openrouter.ai/api/v1".to_string(),
                default_model: "anthropic/claude-sonnet-4".to_string(),
                models: vec![
                    "anthropic/claude-sonnet-4".to_string(),
                    "openai/gpt-4o".to_string(),
                    "google/gemini-2.5-pro".to_string(),
                ],
                secret_token: None,
                account_hint: None,
                oauth_client_id: None,
            },
            StoredAccount {
                id: "opencode".to_string(),
                label: "OpenCode Zen".to_string(),
                provider: ProviderKind::OpenAiCompatible,
                auth_mode: AuthMode::ApiKey,
                base_url: "https://opencode.ai/zen/v1".to_string(),
                default_model: "claude-sonnet-4-5".to_string(),
                models: vec![
                    "claude-sonnet-4-5".to_string(),
                    "gpt-5.1-codex".to_string(),
                    "gemini-2.5-pro".to_string(),
                    "big-pickle".to_string(),
                ],
                secret_token: None,
                account_hint: Some("API OpenCode Zen (compatible OpenAI)".to_string()),
                oauth_client_id: None,
            },
        ],
    }
}

impl StoredAccount {
    fn is_connected(&self) -> bool {
        matches!(self.provider, ProviderKind::Ollama)
            || (self.provider == ProviderKind::OpenAiCompatible && self.auth_mode == AuthMode::None)
            || self
                .secret_token
                .as_deref()
                .map(str::trim)
                .is_some_and(|s| !s.is_empty())
    }
}

/// Enmascara credenciales mostrando como máximo los primeros y últimos 4 caracteres.
#[must_use]
pub fn mask_secret(token: &str) -> String {
    let trimmed = token.trim();
    let chars: Vec<char> = trimmed.chars().collect();
    if chars.len() <= 8 {
        return "••••".to_string();
    }
    let head: String = chars[..4].iter().collect();
    let tail: String = chars[chars.len() - 4..].iter().collect();
    format!("{head}…{tail}")
}

fn find_binary_in_path(binary: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let cand = dir.join(binary);
        if cand.is_file() {
            return Some(cand);
        }
    }
    None
}

/// Gestor persistente Zero-Trust (`0o600`) de cuentas de modelos locales y en la nube.
#[derive(Debug)]
pub struct AccountManager {
    storage_path: Option<PathBuf>,
    data: AccountsFile,
}

impl AccountManager {
    /// Abre o inicializa el almacén de cuentas en `path` (`0o600`).
    #[must_use]
    pub fn open(path: impl Into<PathBuf>, ollama_url: &str) -> Self {
        let storage_path = path.into();
        let mut catalog = default_accounts_catalog();
        if let Some(ollama) = catalog.accounts.iter_mut().find(|a| a.id == "ollama") {
            ollama.base_url = ollama_url.trim_end_matches('/').to_string();
        }

        if let Ok(raw) = fs::read_to_string(&storage_path)
            && let Ok(mut loaded) = serde_json::from_str::<AccountsFile>(&raw)
        {
            enforce_private_storage_permissions(&storage_path);
            for default_acc in catalog.accounts {
                if !loaded.accounts.iter().any(|a| a.id == default_acc.id) {
                    loaded.accounts.push(default_acc);
                }
            }
            if !loaded
                .accounts
                .iter()
                .any(|a| a.id == loaded.active_account_id)
            {
                loaded.active_account_id = "ollama".to_string();
            }
            return Self {
                storage_path: Some(storage_path),
                data: loaded,
            };
        }

        let mgr = Self {
            storage_path: Some(storage_path),
            data: catalog,
        };
        if let Err(err) = mgr.save() {
            warn!("No se pudo inicializar archivo accounts.json: {err}");
        }
        mgr
    }

    /// Crea un gestor efímero en memoria para tests unitarios.
    #[must_use]
    pub fn open_in_memory(ollama_url: &str) -> Self {
        let mut catalog = default_accounts_catalog();
        if let Some(ollama) = catalog.accounts.iter_mut().find(|a| a.id == "ollama") {
            ollama.base_url = ollama_url.trim_end_matches('/').to_string();
        }
        Self {
            storage_path: None,
            data: catalog,
        }
    }

    fn save(&self) -> Result<()> {
        let Some(path) = &self.storage_path else {
            return Ok(());
        };
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
            let _ = fs::set_permissions(parent, Permissions::from_mode(0o700));
        }
        let body = serde_json::to_string_pretty(&self.data)
            .map_err(|e| CorvusError::Storage(format!("Error serializando accounts.json: {e}")))?;
        fs::write(path, body)?;
        fs::set_permissions(path, Permissions::from_mode(0o600))?;
        Ok(())
    }

    /// Devuelve la lista segura de cuentas sin exponer ningún secreto.
    #[must_use]
    pub fn summaries(&self) -> Vec<ProviderAccountSummary> {
        self.data
            .accounts
            .iter()
            .map(|a| self.to_summary(a))
            .collect()
    }

    fn to_summary(&self, acc: &StoredAccount) -> ProviderAccountSummary {
        let token = acc
            .secret_token
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let connected = acc.is_connected();
        ProviderAccountSummary {
            id: acc.id.clone(),
            label: acc.label.clone(),
            provider: acc.provider,
            auth_mode: acc.auth_mode,
            base_url: acc.base_url.clone(),
            default_model: acc.default_model.clone(),
            models: acc.models.clone(),
            connected,
            masked_credential: token.map(mask_secret),
            account_hint: acc.account_hint.clone(),
            oauth_client_id: acc.oauth_client_id.clone(),
            is_active: acc.id == self.data.active_account_id,
        }
    }

    /// Crea o actualiza una cuenta conservando la credencial previa si `secret_token` es `None`.
    pub fn upsert(&mut self, input: ProviderAccountInput) -> Result<ProviderAccountSummary> {
        let id = input.id.trim().to_ascii_lowercase();
        if id.is_empty()
            || !id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        {
            return Err(CorvusError::Config(
                "El ID de cuenta solo puede contener letras, dígitos, '-' o '_'".to_string(),
            ));
        }

        let label = if input.label.trim().is_empty() {
            id.clone()
        } else {
            input.label.trim().to_string()
        };
        let base_url = if input.base_url.trim().is_empty() {
            default_base_url_for(input.provider).to_string()
        } else {
            input.base_url.trim().trim_end_matches('/').to_string()
        };
        let default_model = input.default_model.trim().to_string();
        if default_model.is_empty() {
            return Err(CorvusError::Config(
                "Debes indicar un modelo por defecto para la cuenta".to_string(),
            ));
        }
        let mut models: Vec<String> = input
            .models
            .into_iter()
            .map(|m| m.trim().to_string())
            .filter(|m| !m.is_empty())
            .collect();
        if !models.contains(&default_model) {
            models.insert(0, default_model.clone());
        }

        let existing_token = self
            .data
            .accounts
            .iter()
            .find(|a| a.id == id)
            .and_then(|a| a.secret_token.clone());

        let new_token = match input.secret_token {
            Some(tok) => {
                let t = tok.trim();
                if t.is_empty() {
                    None
                } else {
                    Some(t.to_string())
                }
            }
            None => existing_token,
        };

        let updated = StoredAccount {
            id: id.clone(),
            label,
            provider: input.provider,
            auth_mode: input.auth_mode,
            base_url,
            default_model,
            models,
            secret_token: new_token,
            account_hint: input.account_hint.and_then(|s| {
                let t = s.trim();
                (!t.is_empty()).then(|| t.to_string())
            }),
            oauth_client_id: input.oauth_client_id.and_then(|s| {
                let t = s.trim();
                (!t.is_empty()).then(|| t.to_string())
            }),
        };

        if let Some(slot) = self.data.accounts.iter_mut().find(|a| a.id == id) {
            *slot = updated;
        } else {
            self.data.accounts.push(updated);
        }

        if input.set_active {
            self.data.active_account_id = id.clone();
        }
        self.save()?;

        let saved = self
            .data
            .accounts
            .iter()
            .find(|a| a.id == id)
            .ok_or_else(|| CorvusError::Storage("Cuenta recién guardada no encontrada".into()))?;
        Ok(self.to_summary(saved))
    }

    /// Elimina una cuenta personalizada o desconecta las credenciales de un proveedor predefinido.
    pub fn delete(&mut self, account_id: &str) -> Result<()> {
        let id = account_id.trim();
        if id == "ollama" {
            return Err(CorvusError::Config(
                "No se puede eliminar la cuenta local 'ollama'".to_string(),
            ));
        }

        if matches!(
            id,
            "openai" | "anthropic" | "gemini" | "openrouter" | "opencode"
        ) {
            if let Some(acc) = self.data.accounts.iter_mut().find(|a| a.id == id) {
                acc.secret_token = None;
                acc.account_hint = None;
            }
        } else {
            let before = self.data.accounts.len();
            self.data.accounts.retain(|a| a.id != id);
            if self.data.accounts.len() == before {
                return Err(CorvusError::NotFound(format!(
                    "Cuenta '{id}' no encontrada"
                )));
            }
        }

        if self.data.active_account_id == id {
            self.data.active_account_id = "ollama".to_string();
        }
        self.save()?;
        Ok(())
    }

    /// Marca una cuenta como activa para nuevas sesiones.
    pub fn set_active(&mut self, account_id: &str) -> Result<ProviderAccountSummary> {
        let id = account_id.trim();
        if !self.data.accounts.iter().any(|a| a.id == id) {
            return Err(CorvusError::NotFound(format!(
                "Cuenta '{id}' no encontrada"
            )));
        }
        self.data.active_account_id = id.to_string();
        self.save()?;
        let acc = self
            .data
            .accounts
            .iter()
            .find(|a| a.id == id)
            .ok_or_else(|| CorvusError::NotFound(format!("Cuenta '{id}' no encontrada")))?;
        Ok(self.to_summary(acc))
    }

    fn update_models(&mut self, account_id: &str, models: Vec<String>) {
        if models.is_empty() {
            return;
        }
        if let Some(acc) = self.data.accounts.iter_mut().find(|a| a.id == account_id) {
            for m in models {
                if !acc.models.contains(&m) {
                    acc.models.push(m);
                }
            }
        }
        let _ = self.save();
    }

    /// Indica si `requested_model` apunta a una cuenta en la nube distinta de Ollama.
    #[must_use]
    pub fn is_cloud_target_model(&self, requested_model: &str) -> bool {
        self.resolve_target(requested_model)
            .is_ok_and(|(acc, _)| acc.provider != ProviderKind::Ollama)
    }

    fn resolve_target(&self, requested_model: &str) -> Result<(StoredAccount, String)> {
        let trimmed = requested_model.trim();
        let active = self
            .data
            .accounts
            .iter()
            .find(|a| a.id == self.data.active_account_id)
            .or_else(|| self.data.accounts.first())
            .cloned()
            .ok_or_else(|| CorvusError::Config("No hay ninguna cuenta LLM configurada".into()))?;

        let active_owns_exact_model = active.is_connected()
            && !trimmed.is_empty()
            && (active.default_model == trimmed || active.models.iter().any(|m| m == trimmed));

        if let Some((prefix, rest)) = trimmed.split_once('/')
            && !rest.trim().is_empty()
            && let Some(acc) = self.data.accounts.iter().find(|a| a.id == prefix)
            && (acc.is_connected() || !active_owns_exact_model)
        {
            return Ok((acc.clone(), rest.trim().to_string()));
        }

        if active_owns_exact_model {
            return Ok((active, trimmed.to_string()));
        }

        let lower = trimmed.to_ascii_lowercase();
        let heuristic_provider = if lower.starts_with("gpt-")
            || lower.starts_with("o1")
            || lower.starts_with("o3")
            || lower.starts_with("o4-")
        {
            Some(ProviderKind::OpenAi)
        } else if lower.starts_with("claude-") {
            Some(ProviderKind::Anthropic)
        } else if lower.starts_with("gemini-") {
            Some(ProviderKind::Gemini)
        } else {
            None
        };

        if let Some(kind) = heuristic_provider
            && let Some(acc) = self
                .data
                .accounts
                .iter()
                .find(|a| a.provider == kind && a.is_connected())
        {
            return Ok((acc.clone(), trimmed.to_string()));
        }

        // Si parece una etiqueta local de Ollama (p. ej. `gemma4:e4b-it-qat`), priorizar Ollama.
        if trimmed.contains(':')
            && !trimmed.contains('/')
            && let Some(ollama) = self
                .data
                .accounts
                .iter()
                .find(|a| a.provider == ProviderKind::Ollama)
        {
            return Ok((ollama.clone(), trimmed.to_string()));
        }

        let resolved_model = if trimmed.is_empty() {
            active.default_model.clone()
        } else {
            trimmed.to_string()
        };
        Ok((active, resolved_model))
    }

    /// Detecta cuentas CLI oficiales instaladas y autenticadas en el host (sin leer secretos).
    #[must_use]
    pub fn detect_cli_accounts() -> Vec<CliAccountStatus> {
        let home = std::env::var_os("HOME").map(PathBuf::from);
        let has_home_file = |rel_candidates: &[&str]| -> bool {
            home.as_ref()
                .is_some_and(|h| rel_candidates.iter().any(|rel| h.join(rel).exists()))
        };

        let claude_inst = find_binary_in_path("claude").is_some();
        let claude_auth = has_home_file(&[".claude/.credentials.json", ".claude.json"]);
        let codex_inst = find_binary_in_path("codex").is_some();
        let codex_auth = has_home_file(&[".codex/auth.json"]);
        let gemini_inst = find_binary_in_path("gemini").is_some();
        let gemini_auth =
            has_home_file(&[".gemini/oauth_creds.json", ".gemini/google_accounts.json"]);
        let opencode_inst = find_binary_in_path("opencode").is_some();
        let opencode_auth = has_home_file(&[
            ".local/share/opencode/auth.json",
            ".config/opencode/opencode.json",
            ".config/opencode/auth.json",
        ]);
        let gcloud_inst = find_binary_in_path("gcloud").is_some();
        let gcloud_auth = has_home_file(&[".config/gcloud/application_default_credentials.json"]);

        vec![
            CliAccountStatus {
                id: "claude".to_string(),
                label: "Claude Code (Suscripción / OAuth Anthropic)".to_string(),
                binary: "claude".to_string(),
                installed: claude_inst,
                authenticated: claude_auth,
                detail: if claude_auth {
                    "Sesión CLI local detectada (~/.claude)".to_string()
                } else if claude_inst {
                    "Binario instalado; falta iniciar sesión".to_string()
                } else {
                    "No instalado en PATH".to_string()
                },
                login_command: "claude setup-token".to_string(),
                install_hint: "npm install -g @anthropic-ai/claude-code".to_string(),
            },
            CliAccountStatus {
                id: "codex".to_string(),
                label: "OpenAI Codex CLI (Cuenta ChatGPT / Plus)".to_string(),
                binary: "codex".to_string(),
                installed: codex_inst,
                authenticated: codex_auth,
                detail: if codex_auth {
                    "Sesión CLI local detectada (~/.codex)".to_string()
                } else if codex_inst {
                    "Binario instalado; falta `codex login`".to_string()
                } else {
                    "No instalado en PATH".to_string()
                },
                login_command: "codex login".to_string(),
                install_hint: "npm install -g @openai/codex".to_string(),
            },
            CliAccountStatus {
                id: "gemini".to_string(),
                label: "Google Gemini CLI (Cuenta Google OAuth)".to_string(),
                binary: "gemini".to_string(),
                installed: gemini_inst,
                authenticated: gemini_auth,
                detail: if gemini_auth {
                    "Cuenta Google detectada (~/.gemini)".to_string()
                } else if gemini_inst {
                    "Binario instalado; ejecuta `gemini` para iniciar sesión".to_string()
                } else {
                    "No instalado en PATH".to_string()
                },
                login_command: "gemini".to_string(),
                install_hint: "npm install -g @google/gemini-cli".to_string(),
            },
            CliAccountStatus {
                id: "opencode".to_string(),
                label: "OpenCode CLI (Multi-proveedor / Zen)".to_string(),
                binary: "opencode".to_string(),
                installed: opencode_inst,
                authenticated: opencode_auth,
                detail: if opencode_auth {
                    "Configuración/sesión local detectada (~/.config/opencode)".to_string()
                } else if opencode_inst {
                    "Binario instalado; ejecuta `opencode auth login`".to_string()
                } else {
                    "No instalado en PATH".to_string()
                },
                login_command: "opencode auth login".to_string(),
                install_hint: "curl -fsSL https://opencode.ai/install | bash".to_string(),
            },
            CliAccountStatus {
                id: "gcloud".to_string(),
                label: "Google Cloud ADC (Vertex / Gemini)".to_string(),
                binary: "gcloud".to_string(),
                installed: gcloud_inst,
                authenticated: gcloud_auth,
                detail: if gcloud_auth {
                    "Application Default Credentials presentes (~/.config/gcloud)".to_string()
                } else if gcloud_inst {
                    "Binario instalado; falta `gcloud auth application-default login`".to_string()
                } else {
                    "No instalado en PATH".to_string()
                },
                login_command: "gcloud auth application-default login".to_string(),
                install_hint: "Instala Google Cloud SDK (gcloud CLI)".to_string(),
            },
        ]
    }
}

fn build_provider_for(
    acc: &StoredAccount,
    default_ollama: &OllamaProvider,
) -> Result<Box<dyn LlmProvider>> {
    if acc.provider == ProviderKind::Ollama {
        return Ok(if acc.base_url == default_ollama.base_url() {
            Box::new(default_ollama.clone())
        } else {
            Box::new(OllamaProvider::new(&acc.base_url))
        });
    }

    let raw_token = acc.secret_token.as_deref().map(str::trim).unwrap_or("");
    let keyless_compatible =
        acc.provider == ProviderKind::OpenAiCompatible && acc.auth_mode == AuthMode::None;
    if raw_token.is_empty() && !keyless_compatible {
        return Err(CorvusError::Config(format!(
            "La cuenta '{}' ({}) no tiene token o API key configurado. Conéctala en la pestaña Cuentas.",
            acc.label, acc.id
        )));
    }
    let token = raw_token;
    let use_bearer = acc.auth_mode == AuthMode::OAuthToken;

    match acc.provider {
        ProviderKind::Ollama => unreachable!(),
        ProviderKind::OpenAi | ProviderKind::OpenAiCompatible => Ok(Box::new(
            OpenAiCompatProvider::new(&acc.base_url, token, &acc.id),
        )),
        ProviderKind::Anthropic => Ok(Box::new(AnthropicProvider::new(
            &acc.base_url,
            token,
            use_bearer,
        ))),
        ProviderKind::Gemini => Ok(Box::new(GeminiProvider::new(
            &acc.base_url,
            token,
            use_bearer,
        ))),
    }
}

/// Prueba en vivo la conectividad, credenciales y listado de modelos de una cuenta registrada.
pub async fn test_account_connection(
    accounts: &Arc<RwLock<AccountManager>>,
    default_ollama: &OllamaProvider,
    account_id: &str,
) -> Result<AccountTestResult> {
    let acc = {
        let guard = accounts.read().await;
        guard
            .data
            .accounts
            .iter()
            .find(|a| a.id == account_id.trim())
            .cloned()
            .ok_or_else(|| CorvusError::NotFound(format!("Cuenta '{account_id}' no encontrada")))?
    };

    let started = Instant::now();
    let provider = match build_provider_for(&acc, default_ollama) {
        Ok(p) => p,
        Err(err) => {
            return Ok(AccountTestResult {
                account_id: acc.id,
                ok: false,
                latency_ms: 0,
                message: err.to_string(),
                models: Vec::new(),
            });
        }
    };

    match provider.list_models().await {
        Ok(infos) => {
            let latency_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
            let names: Vec<String> = infos.into_iter().take(40).map(|m| m.name).collect();
            let count = names.len();
            accounts.write().await.update_models(&acc.id, names.clone());
            Ok(AccountTestResult {
                account_id: acc.id,
                ok: true,
                latency_ms,
                message: format!("Conexión verificada correctamente ({count} modelos detectados)"),
                models: names,
            })
        }
        Err(err) => {
            let err_msg = err.to_string();
            if acc.provider == ProviderKind::OpenAiCompatible
                && (err_msg.contains("404") || err_msg.contains("405"))
            {
                let ping_req = CompiledLlmRequest {
                    model: acc.default_model.clone(),
                    profile: CapabilityProfile::Frontier,
                    messages: vec![ChatMessage {
                        role: ChatRole::User,
                        content: "ping".to_string(),
                        images: Vec::new(),
                        tool_call_id: None,
                        tool_name: None,
                    }],
                    tools: Vec::new(),
                    max_context_tokens: 512,
                    temperature: Some(0.0),
                    use_native_tools: false,
                };
                if provider.chat(ping_req).await.is_ok() {
                    let latency_ms =
                        u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
                    return Ok(AccountTestResult {
                        account_id: acc.id,
                        ok: true,
                        latency_ms,
                        message: format!(
                            "Conexión verificada mediante chat con '{}' (/models no expuesto por el servidor)",
                            acc.default_model
                        ),
                        models: acc.models.clone(),
                    });
                }
            }
            let latency_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
            Ok(AccountTestResult {
                account_id: acc.id,
                ok: false,
                latency_ms,
                message: err_msg,
                models: Vec::new(),
            })
        }
    }
}

/// Enrutador dinámico que despacha cada turno LLM al proveedor/cuenta elegida sin reiniciar `corvusd`.
#[derive(Debug)]
pub struct DynamicLlmRouter {
    default_ollama: Arc<OllamaProvider>,
    accounts: Arc<RwLock<AccountManager>>,
}

impl DynamicLlmRouter {
    #[must_use]
    pub fn new(default_ollama: Arc<OllamaProvider>, accounts: Arc<RwLock<AccountManager>>) -> Self {
        Self {
            default_ollama,
            accounts,
        }
    }
}

#[async_trait]
impl LlmProvider for DynamicLlmRouter {
    async fn chat(&self, mut req: CompiledLlmRequest) -> Result<LlmResponse> {
        let (acc, resolved_model) = {
            let guard = self.accounts.read().await;
            guard.resolve_target(&req.model)?
        };
        req.model = resolved_model;
        if acc.provider != ProviderKind::Ollama {
            req.profile = CapabilityProfile::Frontier;
            req.use_native_tools = !req.tools.is_empty();
            req.max_context_tokens = CapabilityProfile::Frontier.effective_context_tokens();
        }
        let provider = build_provider_for(&acc, &self.default_ollama)?;
        provider.chat(req).await
    }

    async fn list_models(&self) -> Result<Vec<ModelInfo>> {
        self.default_ollama.list_models().await
    }

    fn provider_name(&self) -> &'static str {
        "dynamic_router"
    }
}

fn enforce_private_storage_permissions(path: &Path) {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
        && let Err(err) = fs::set_permissions(parent, Permissions::from_mode(0o700))
    {
        warn!(
            dir = %parent.display(),
            "No se pudieron reforzar permisos 0o700 en directorio padre de accounts.json: {err}"
        );
    }
    if let Err(err) = fs::set_permissions(path, Permissions::from_mode(0o600)) {
        warn!(
            file = %path.display(),
            "No se pudieron reforzar permisos 0o600 en accounts.json: {err}"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn open_reapplies_0600_on_existing_accounts_file_and_0700_on_parent() {
        let tmp = TempDir::new().unwrap();
        let parent = tmp.path().join("cfg");
        fs::create_dir_all(&parent).unwrap();
        let acc_path = parent.join("accounts.json");

        let mgr = AccountManager::open(&acc_path, "http://127.0.0.1:11434");
        drop(mgr);

        fs::set_permissions(&parent, Permissions::from_mode(0o755)).unwrap();
        fs::set_permissions(&acc_path, Permissions::from_mode(0o644)).unwrap();

        let _reopened = AccountManager::open(&acc_path, "http://127.0.0.1:11434");

        let parent_mode = fs::metadata(&parent).unwrap().permissions().mode() & 0o777;
        let file_mode = fs::metadata(&acc_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(parent_mode, 0o700);
        assert_eq!(file_mode, 0o600);
    }
}
