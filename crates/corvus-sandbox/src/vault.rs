//! Bóveda *secretless* en memoria RAM para `corvus-sandbox`.
//!
//! Los secretos reales se mantienen envueltos en [`zeroize::Zeroizing`] y nunca
//! se exponen al proceso dentro del sandbox ni se serializan en `Debug` o logs.
//! El entorno aislado recibe únicamente placeholders opacos con formato
//! `CORVUS_SECRET_<UUID_SIMPLE>`, que el proxy de salida resuelve solo cuando el
//! host destino está autorizado para ese secreto.

use std::collections::HashMap;
use std::fmt;

use corvus_core::{CorvusError, Result, SecretMetadata};
use uuid::Uuid;
use zeroize::Zeroizing;

/// Entrada interna de un secreto en RAM.
///
/// No deriva `Debug` automáticamente para evitar exponer `value` en logs o trazas.
struct SecretEntry {
    name: String,
    placeholder: String,
    value: Zeroizing<String>,
    allowed_hosts: Vec<String>,
}

impl fmt::Debug for SecretEntry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SecretEntry")
            .field("name", &self.name)
            .field("placeholder", &self.placeholder)
            .field("value", &"[REDACTED]")
            .field("allowed_hosts", &self.allowed_hosts)
            .finish()
    }
}

/// Bóveda *secretless* en memoria RAM.
///
/// Gestiona la correspondencia entre nombres lógicos de secretos, sus
/// placeholders opacos (`CORVUS_SECRET_<UUID_SIMPLE>`), los valores reales
/// protegidos con `Zeroizing<String>` y las listas de hosts permitidos.
#[derive(Debug, Default)]
pub struct SecretVault {
    entries: HashMap<String, SecretEntry>,
}

impl SecretVault {
    /// Crea una bóveda *secretless* vacía.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Inserta o reemplaza un secreto y devuelve su placeholder único.
    ///
    /// Si ya existía una entrada con el mismo `name`, la reemplaza y deja que
    /// [`Zeroizing<String>`] limpie de la RAM el valor anterior al descartarse.
    pub fn insert(
        &mut self,
        name: impl Into<String>,
        value: impl Into<String>,
        allowed_hosts: Vec<String>,
    ) -> String {
        let name = name.into();
        let value = Zeroizing::new(value.into());
        let cleaned_hosts = allowed_hosts
            .into_iter()
            .map(|h| h.trim().to_string())
            .filter(|h| !h.is_empty())
            .collect();
        let placeholder = format!("CORVUS_SECRET_{}", Uuid::new_v4().simple());

        let entry = SecretEntry {
            name: name.clone(),
            placeholder: placeholder.clone(),
            value,
            allowed_hosts: cleaned_hosts,
        };

        if let Some(previous) = self.entries.insert(name, entry) {
            // `previous.value` (`Zeroizing<String>`) sobrescribe su buffer al hacer drop.
            drop(previous);
        }

        placeholder
    }

    /// Devuelve los metadatos públicos (sin secretos reales) ordenados por nombre.
    #[must_use]
    pub fn list_metadata(&self) -> Vec<SecretMetadata> {
        let mut metadata: Vec<SecretMetadata> = self
            .entries
            .values()
            .map(|entry| SecretMetadata {
                name: entry.name.clone(),
                placeholder: entry.placeholder.clone(),
                allowed_hosts: entry.allowed_hosts.clone(),
            })
            .collect();
        metadata.sort_by(|a, b| a.name.cmp(&b.name));
        metadata
    }

    /// Devuelve pares `(name, placeholder)` cuyos `allowed_hosts` intersectan con `hosts`.
    ///
    /// Nunca expone los valores reales; está pensado para inyectar únicamente
    /// placeholders seguros en las variables de entorno del sandbox.
    #[must_use]
    pub fn placeholders_for_hosts(&self, hosts: &[String]) -> Vec<(String, String)> {
        let mut pairs: Vec<(String, String)> = self
            .entries
            .values()
            .filter(|entry| {
                entry.allowed_hosts.iter().any(|allowed| {
                    hosts
                        .iter()
                        .any(|network_host| host_patterns_intersect(allowed, network_host))
                })
            })
            .map(|entry| (entry.name.clone(), entry.placeholder.clone()))
            .collect();
        pairs.sort_by(|a, b| a.0.cmp(&b.0));
        pairs
    }

    /// Indica si `text` contiene al menos un placeholder registrado en la bóveda.
    #[must_use]
    pub fn contains_any_placeholder(&self, text: &str) -> bool {
        self.entries
            .values()
            .any(|entry| text.contains(&entry.placeholder))
    }

    /// Resuelve todos los placeholders presentes en `text` si están autorizados para `target_host`.
    ///
    /// Valida primero cada placeholder encontrado contra `entry.allowed_hosts`
    /// (coincidencia exacta o `*.dominio` sin sensibilidad a mayúsculas ni puerto).
    /// Si cualquiera no está autorizado, aborta de inmediato con
    /// [`CorvusError::PolicyDenied`] para bloquear la exfiltración.
    pub fn resolve_for_host(&self, text: &str, target_host: &str) -> Result<String> {
        let mut present_entries = Vec::new();
        for entry in self.entries.values() {
            if text.contains(&entry.placeholder) {
                if !host_list_matches(&entry.allowed_hosts, target_host) {
                    return Err(CorvusError::PolicyDenied(format!(
                        "secreto '{}' no autorizado para el host destino '{}'",
                        entry.name,
                        strip_port(target_host)
                    )));
                }
                present_entries.push(entry);
            }
        }

        if present_entries.is_empty() {
            return Ok(text.to_string());
        }

        // Reemplazo en una sola pasada para evitar sustituciones encadenadas si un valor
        // contuviera accidentalmente texto similar a otro placeholder.
        let mut resolved = String::with_capacity(text.len());
        let mut rest = text;

        while !rest.is_empty() {
            let next_match = present_entries
                .iter()
                .filter_map(|entry| rest.find(&entry.placeholder).map(|pos| (pos, *entry)))
                .min_by_key(|(pos, _)| *pos);

            match next_match {
                Some((pos, entry)) => {
                    resolved.push_str(&rest[..pos]);
                    resolved.push_str(&entry.value);
                    rest = &rest[pos + entry.placeholder.len()..];
                }
                None => {
                    resolved.push_str(rest);
                    break;
                }
            }
        }

        Ok(resolved)
    }

    /// Número de secretos almacenados actualmente en la bóveda.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Indica si la bóveda no contiene ningún secreto.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// Normaliza un host o patrón eliminando espacios y puerto opcional en minúsculas.
pub(crate) fn strip_port(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Some(after_bracket) = trimmed.strip_prefix('[') {
        if let Some(end_bracket) = after_bracket.find(']') {
            let host_part = &after_bracket[..end_bracket];
            let rest = &after_bracket[end_bracket + 1..];
            if rest.is_empty()
                || rest
                    .strip_prefix(':')
                    .is_some_and(|port| port.chars().all(|c| c.is_ascii_digit()))
            {
                return host_part.to_ascii_lowercase();
            }
        }
        return trimmed.to_ascii_lowercase();
    }

    // Solo eliminamos `:puerto` si hay un único ':' para preservar direcciones IPv6 sin corchetes.
    if let Some((host_part, port_part)) = trimmed.split_once(':')
        && !port_part.contains(':')
        && (port_part.is_empty() || port_part.chars().all(|c| c.is_ascii_digit()))
    {
        return host_part.to_ascii_lowercase();
    }

    trimmed.to_ascii_lowercase()
}

/// Comprueba si `target_host` coincide con `pattern` (exacto o `*.dominio` case-insensitive,
/// ignorando puerto si lo trae).
pub(crate) fn host_matches(pattern: &str, target_host: &str) -> bool {
    let pat = strip_port(pattern);
    let target = strip_port(target_host);

    if pat.is_empty() || target.is_empty() {
        return false;
    }

    if target.contains('@')
        || target.contains('/')
        || target.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return false;
    }

    if let Some(domain) = pat.strip_prefix("*.") {
        if !is_valid_wildcard_domain(domain) {
            return false;
        }
        target.strip_suffix(domain).is_some_and(|prefix| {
            prefix.len() > 1
                && prefix.ends_with('.')
                && !prefix.starts_with('.')
                && !prefix.contains("..")
        })
    } else {
        pat == target
    }
}

/// Comprueba si un host coincide con al menos un patrón en la lista `allowed`.
pub(crate) fn host_list_matches(allowed: &[String], target_host: &str) -> bool {
    allowed
        .iter()
        .any(|pattern| host_matches(pattern, target_host))
}

/// Determina si dos patrones de host (incluyendo wildcards `*.dominio`) tienen intersección.
pub(crate) fn host_patterns_intersect(a: &str, b: &str) -> bool {
    let a_norm = strip_port(a);
    let b_norm = strip_port(b);
    if a_norm.is_empty() || b_norm.is_empty() {
        return false;
    }

    if let Some(a_dom) = a_norm.strip_prefix("*.")
        && !is_valid_wildcard_domain(a_dom)
    {
        return false;
    }
    if let Some(b_dom) = b_norm.strip_prefix("*.")
        && !is_valid_wildcard_domain(b_dom)
    {
        return false;
    }

    if a_norm == b_norm || host_matches(a, b) || host_matches(b, a) {
        return true;
    }

    if let Some(a_dom) = a_norm.strip_prefix("*.")
        && host_matches(b, a_dom)
    {
        return true;
    }

    if let Some(b_dom) = b_norm.strip_prefix("*.")
        && host_matches(a, b_dom)
    {
        return true;
    }

    false
}

fn is_valid_wildcard_domain(domain: &str) -> bool {
    !domain.is_empty()
        && !domain.starts_with('.')
        && !domain.ends_with('.')
        && !domain.contains('*')
        && !domain.contains("..")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secret_entry_debug_redacts_value() {
        let entry = SecretEntry {
            name: "GITHUB_TOKEN".to_string(),
            placeholder: "CORVUS_SECRET_abc".to_string(),
            value: Zeroizing::new("ghp_ultra_secret_999".to_string()),
            allowed_hosts: vec!["api.github.com".to_string()],
        };
        let rendered = format!("{entry:?}");
        assert!(rendered.contains("[REDACTED]"));
        assert!(!rendered.contains("ghp_ultra_secret_999"));
    }

    #[test]
    fn vault_insert_replace_and_metadata_never_leak_values() {
        let mut vault = SecretVault::new();
        let p1 = vault.insert("API_KEY", "secret-v1", vec!["api.example.com".to_string()]);
        assert!(p1.starts_with("CORVUS_SECRET_"));
        assert_eq!(p1.len(), "CORVUS_SECRET_".len() + 32);

        let p2 = vault.insert("API_KEY", "secret-v2", vec!["*.example.com".to_string()]);
        assert_ne!(p1, p2);
        assert_eq!(vault.len(), 1);

        let meta = vault.list_metadata();
        assert_eq!(meta.len(), 1);
        assert_eq!(meta[0].name, "API_KEY");
        assert_eq!(meta[0].placeholder, p2);
        assert_eq!(meta[0].allowed_hosts, vec!["*.example.com"]);

        let debug_vault = format!("{vault:?}");
        assert!(!debug_vault.contains("secret-v2"));
        assert!(debug_vault.contains("[REDACTED]"));
    }

    #[test]
    fn placeholders_for_hosts_intersects_exact_and_wildcards() {
        let mut vault = SecretVault::new();
        let p_gh = vault.insert("GH_TOKEN", "s1", vec!["api.github.com".to_string()]);
        let p_wild = vault.insert("OPENAI", "s2", vec!["*.openai.com".to_string()]);
        let _p_other = vault.insert("AWS", "s3", vec!["s3.amazonaws.com".to_string()]);

        let selected = vault.placeholders_for_hosts(&[
            "*.GITHUB.COM".to_string(),
            "api.openai.com:443".to_string(),
        ]);

        assert_eq!(
            selected,
            vec![
                ("GH_TOKEN".to_string(), p_gh),
                ("OPENAI".to_string(), p_wild),
            ]
        );
    }

    #[test]
    fn resolve_for_host_validates_exact_wildcard_and_ports() {
        let mut vault = SecretVault::new();
        let p_local = vault.insert("LOCAL", "val-local", vec!["127.0.0.1".to_string()]);
        let p_wild = vault.insert("GH", "val-gh", vec!["*.github.com".to_string()]);

        let ok_local = vault
            .resolve_for_host(&format!("Bearer {p_local}"), "127.0.0.1:8080")
            .expect("debe permitir puerto en host autorizado");
        assert_eq!(ok_local, "Bearer val-local");

        let ok_wild = vault
            .resolve_for_host(&format!("token={p_wild}"), "API.GitHub.COM:443")
            .expect("debe permitir subdominio case-insensitive");
        assert_eq!(ok_wild, "token=val-gh");

        // `*.github.com` no debe autorizar el dominio raíz ni un sufijo falso.
        assert!(matches!(
            vault.resolve_for_host(&p_wild, "github.com"),
            Err(CorvusError::PolicyDenied(_))
        ));
        assert!(matches!(
            vault.resolve_for_host(&p_wild, "evilgithub.com"),
            Err(CorvusError::PolicyDenied(_))
        ));

        // Bloquea intento de usar secreto de `127.0.0.1` hacia `localhost`.
        assert!(matches!(
            vault.resolve_for_host(&p_local, "localhost"),
            Err(CorvusError::PolicyDenied(_))
        ));
    }
}
