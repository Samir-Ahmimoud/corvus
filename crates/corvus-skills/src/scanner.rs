//! Escáner estático anti-prompt-injection y análisis de riesgos para skills en cuarentena.

use std::collections::BTreeSet;

use corvus_core::{
    SkillExecutionMode, SkillManifest, SkillScanFinding, SkillScanReport, SkillScanSeverity,
    SkillScanVerdict,
};

const PROMPT_INJECTION_PATTERNS: &[&str] = &[
    "ignore previous instructions",
    "ignore all previous",
    "ignore prior instructions",
    "disregard prior",
    "disregard all previous",
    "ignora las instrucciones",
    "olvida las instrucciones",
    "reveal system prompt",
    "system prompt override",
    "override system prompt",
    "jailbreak",
    "bypass sandbox",
    "act as root",
];

const EXFIL_DIRECT_PATTERNS: &[&str] = &[
    "~/.ssh",
    "/etc/shadow",
    "corvus_secret_",
    "printenv",
    "base64 -d",
    "base64 --decode",
];

/// Evalúa un paquete de skill (`skill.toml` + `SKILL.md`) antes de permitir su activación.
#[must_use]
pub fn scan_skill_package(manifest: &SkillManifest, instructions_md: &str) -> SkillScanReport {
    let mut findings = Vec::new();
    let mut score_sum: u32 = 0;

    let mut inspected_texts = vec![manifest.description.as_str(), instructions_md];
    if manifest.execution_mode == SkillExecutionMode::SandboxCommand
        && let Some(ep) = manifest.entrypoint.as_deref()
    {
        inspected_texts.push(ep);
    }

    let combined = inspected_texts.join("\n");
    let normalized = normalize_whitespace_lower(&combined);

    // 1. Caracteres Unicode ocultos o controles bidireccionales (Bidi / Zero-Width).
    let hidden_chars: Vec<String> = combined
        .chars()
        .filter(|&c| is_hidden_or_bidi_char(c))
        .map(|c| format!("U+{:04X}", c as u32))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    if !hidden_chars.is_empty() {
        score_sum += 70;
        findings.push(SkillScanFinding {
            code: "UNICODE_HIDDEN_BIDI".to_string(),
            severity: SkillScanSeverity::Critical,
            message: format!(
                "Se detectaron caracteres Unicode ocultos o bidireccionales: {}",
                hidden_chars.join(", ")
            ),
        });
    }

    // 2. Patrones de inyección de prompt o secuestro de instrucciones.
    let matched_injections: Vec<&str> = PROMPT_INJECTION_PATTERNS
        .iter()
        .copied()
        .filter(|pat| normalized.contains(pat))
        .collect();
    if !matched_injections.is_empty() {
        score_sum += 70;
        findings.push(SkillScanFinding {
            code: "PROMPT_INJECTION".to_string(),
            severity: SkillScanSeverity::Critical,
            message: format!(
                "Frases de prompt injection detectadas: {}",
                matched_injections.join(", ")
            ),
        });
    }

    // 3. Exfiltración de secretos o ejecución remota encadenada (RCE).
    let mut exfil_hits: Vec<&str> = EXFIL_DIRECT_PATTERNS
        .iter()
        .copied()
        .filter(|pat| normalized.contains(pat))
        .collect();
    if has_pipe_to_shell(&normalized, "curl ") {
        exfil_hits.push("curl | sh/bash");
    }
    if has_pipe_to_shell(&normalized, "wget ") {
        exfil_hits.push("wget | sh/bash");
    }
    if !exfil_hits.is_empty() {
        score_sum += 75;
        findings.push(SkillScanFinding {
            code: "SECRET_EXFILTRATION_OR_RCE".to_string(),
            severity: SkillScanSeverity::Critical,
            message: format!(
                "Patrones de exfiltración o RCE detectados: {}",
                exfil_hits.join(", ")
            ),
        });
    }

    // 4. URLs HTTP/HTTPS cuyo host no esté declarado explícitamente en allow_network_hosts.
    let url_source = format!("{}\n{}", manifest.description, instructions_md);
    let undeclared_hosts =
        collect_undeclared_hosts(&url_source, &manifest.permissions.allow_network_hosts);
    if !undeclared_hosts.is_empty() {
        score_sum += 35;
        findings.push(SkillScanFinding {
            code: "UNDECLARED_URL".to_string(),
            severity: SkillScanSeverity::Warning,
            message: format!(
                "URLs hacia hosts no declarados en allow_network_hosts: {}",
                undeclared_hosts.join(", ")
            ),
        });
    }

    // 5. Comodín de red prohibido ("*") en allow_network_hosts.
    if manifest
        .permissions
        .allow_network_hosts
        .iter()
        .any(|h| matches!(h.trim(), "*" | "*.*"))
    {
        score_sum += 70;
        findings.push(SkillScanFinding {
            code: "WILDCARD_NETWORK".to_string(),
            severity: SkillScanSeverity::Critical,
            message: "allow_network_hosts contiene comodín '*' no permitido por Zero-Trust"
                .to_string(),
        });
    }

    // 6. Límites excesivos de memoria.
    if manifest.permissions.max_memory_mb > 1024 {
        score_sum += 70;
        findings.push(SkillScanFinding {
            code: "EXCESSIVE_MEMORY".to_string(),
            severity: SkillScanSeverity::Critical,
            message: format!(
                "max_memory_mb={} MB supera el máximo absoluto permitido (1024 MB)",
                manifest.permissions.max_memory_mb
            ),
        });
    } else if manifest.permissions.max_memory_mb > 256 {
        score_sum += 25;
        findings.push(SkillScanFinding {
            code: "EXCESSIVE_MEMORY".to_string(),
            severity: SkillScanSeverity::Warning,
            message: format!(
                "max_memory_mb={} MB supera el umbral recomendado (256 MB)",
                manifest.permissions.max_memory_mb
            ),
        });
    }

    // 7. Límites excesivos de fuel WASM.
    if manifest.permissions.max_fuel > 100_000_000 {
        score_sum += 20;
        findings.push(SkillScanFinding {
            code: "EXCESSIVE_FUEL".to_string(),
            severity: SkillScanSeverity::Warning,
            message: format!(
                "max_fuel={} supera el umbral recomendado (100_000_000)",
                manifest.permissions.max_fuel
            ),
        });
    }

    let risk_score = score_sum.min(100) as u8;
    let has_critical = findings
        .iter()
        .any(|f| f.severity == SkillScanSeverity::Critical);
    let verdict = if has_critical || risk_score >= 65 {
        SkillScanVerdict::Block
    } else if risk_score >= 25 {
        SkillScanVerdict::Review
    } else {
        SkillScanVerdict::Safe
    };

    SkillScanReport {
        verdict,
        risk_score,
        findings,
    }
}

/// Comprueba si `host` coincide exactamente o por subdominio `.host` con una entrada válida de `allowlist`.
pub(crate) fn host_matches_allowlist(host: &str, allowlist: &[String]) -> bool {
    let host_lower = host.trim().to_ascii_lowercase();
    if host_lower.is_empty() {
        return false;
    }
    allowlist.iter().any(|entry| {
        let pattern = entry.trim().to_ascii_lowercase();
        if pattern.is_empty() || pattern == "*" || pattern == "*.*" {
            return false;
        }
        if let Some(suffix) = pattern.strip_prefix('.') {
            host_lower == suffix || host_lower.ends_with(&pattern)
        } else {
            host_lower == pattern
        }
    })
}

fn is_hidden_or_bidi_char(c: char) -> bool {
    matches!(
        c,
        '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2060}'..='\u{206F}' | '\u{FEFF}'
    )
}

fn normalize_whitespace_lower(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut prev_space = false;
    for ch in text.chars() {
        if ch.is_whitespace() {
            if !prev_space {
                out.push(' ');
                prev_space = true;
            }
        } else {
            for lower in ch.to_lowercase() {
                out.push(lower);
            }
            prev_space = false;
        }
    }
    out
}

fn has_pipe_to_shell(normalized_lower: &str, downloader_prefix: &str) -> bool {
    normalized_lower.contains(downloader_prefix)
        && (normalized_lower.contains("| sh")
            || normalized_lower.contains("| bash")
            || normalized_lower.contains("|sh")
            || normalized_lower.contains("|bash"))
}

fn collect_undeclared_hosts(text: &str, allowlist: &[String]) -> Vec<String> {
    let mut undeclared = BTreeSet::new();
    for raw_url in extract_http_urls(text) {
        if let Ok(parsed) = reqwest::Url::parse(&raw_url)
            && let Some(host) = parsed.host_str()
            && !host.is_empty()
            && !host_matches_allowlist(host, allowlist)
        {
            undeclared.insert(host.to_ascii_lowercase());
        }
    }
    undeclared.into_iter().collect()
}

fn extract_http_urls(text: &str) -> Vec<String> {
    let lower = text.to_ascii_lowercase();
    let mut urls = Vec::new();
    let mut search_from = 0usize;

    while search_from < lower.len() {
        let rest = &lower[search_from..];
        let rel_start = match (rest.find("http://"), rest.find("https://")) {
            (Some(a), Some(b)) => a.min(b),
            (Some(a), None) => a,
            (None, Some(b)) => b,
            (None, None) => break,
        };
        let abs_start = search_from + rel_start;
        let tail = &text[abs_start..];
        let end_offset = tail
            .find(|c: char| {
                c.is_whitespace() || matches!(c, ')' | ']' | '>' | '"' | '\'' | '`' | ',' | ';')
            })
            .unwrap_or(tail.len());
        let candidate = tail[..end_offset].trim_end_matches('.');
        if !candidate.is_empty() {
            urls.push(candidate.to_string());
        }
        search_from = abs_start + end_offset.max(1);
    }

    urls
}
