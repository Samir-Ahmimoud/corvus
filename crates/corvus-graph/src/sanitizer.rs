//! Sanitizador determinista para promover memorias locales a la capa global sin fugas.

use std::cmp::Reverse;
use std::path::Path;

/// Resultado detallado de sanitizar un texto antes de promoverlo a `MemoryScope::Global`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SanitizationReport {
    /// Texto resultante con rutas, secretos, correos, IPs privadas y términos sensibles redactados.
    pub sanitized_text: String,
    /// Número total de sustituciones aplicadas.
    pub redactions: usize,
    /// Lista legible de hallazgos detectados (sin exponer los valores originales).
    pub findings: Vec<String>,
}

#[derive(Debug, Clone)]
struct SpanMatch {
    start: usize,
    end: usize,
    replacement: &'static str,
    finding: &'static str,
}

const GENERIC_PATH_USERNAMES: &[&str] = &[
    "user", "users", "admin", "root", "test", "guest", "ubuntu", "runner", "home", "code", "rust",
    "dev", "app", "work", "local", "build", "public", "shared",
];

/// Sanitiza texto potencialmente sensible antes de proponerlo o promoverlo a memoria global.
///
/// Redacta:
/// - `repo_path` (y su ruta canonicalizada, además de un nombre de usuario de ruta no genérico),
/// - rutas absolutas `/home/<user>/...` y `/Users/<user>/...`,
/// - secretos (`CORVUS_SECRET_*`, `sk-*`, `ghp_*`, `AKIA*`, `Bearer *`, `API_KEY=...`, `TOKEN=...`, `SECRET=...`, `PASSWORD=...`),
/// - correos electrónicos,
/// - direcciones IP privadas RFC 1918 (`10.x.x.x`, `192.168.x.x`, `172.16-31.x.x`),
/// - términos adicionales en `extra_sensitive_terms`.
#[must_use]
pub fn sanitize_for_global(
    text: &str,
    repo_path: Option<&Path>,
    extra_sensitive_terms: &[&str],
) -> SanitizationReport {
    if text.is_empty() {
        return SanitizationReport {
            sanitized_text: String::new(),
            redactions: 0,
            findings: Vec::new(),
        };
    }

    let mut matches = Vec::new();

    if let Some(path) = repo_path {
        collect_repo_path_matches(text, path, &mut matches);
    }
    collect_home_path_matches(text, &mut matches);
    collect_secret_matches(text, &mut matches);
    collect_email_matches(text, &mut matches);
    collect_private_ip_matches(text, &mut matches);
    collect_extra_term_matches(text, extra_sensitive_terms, &mut matches);

    // Ordenamos por inicio ascendente y longitud descendente para que la coincidencia más larga
    // tenga prioridad (p. ej., una ruta completa `/home/u/repo` sobre el usuario `u`, o `API_KEY=a@b.com`
    // sobre `a@b.com`) y nunca se apliquen reemplazos solapados.
    matches.sort_by_key(|m| (m.start, Reverse(m.end - m.start)));

    let mut out = String::with_capacity(text.len());
    let mut findings = Vec::new();
    let mut redactions = 0usize;
    let mut cursor = 0usize;

    for m in matches {
        if m.start < cursor || m.end <= m.start {
            continue;
        }
        out.push_str(&text[cursor..m.start]);
        out.push_str(m.replacement);
        findings.push(m.finding.to_string());
        redactions += 1;
        cursor = m.end;
    }
    out.push_str(&text[cursor..]);

    SanitizationReport {
        sanitized_text: out,
        redactions,
        findings,
    }
}

fn collect_repo_path_matches(text: &str, repo_path: &Path, out: &mut Vec<SpanMatch>) {
    let mut candidates: Vec<String> = Vec::new();
    let raw = repo_path
        .to_string_lossy()
        .trim_end_matches(['/', '\\'])
        .to_string();
    if !raw.is_empty() && raw != "/" {
        candidates.push(raw);
    }

    if let Ok(canonical) = std::fs::canonicalize(repo_path) {
        let canon = canonical
            .to_string_lossy()
            .trim_end_matches(['/', '\\'])
            .to_string();
        if !canon.is_empty() && canon != "/" && !candidates.contains(&canon) {
            candidates.push(canon);
        }
    }

    for candidate in &candidates {
        for (start, _) in text.match_indices(candidate.as_str()) {
            let end = start + candidate.len();
            // Si forma parte de una ruta mayor dentro del mismo token, extendemos hasta el final de esa ruta
            // para no dejar fragmentos internos de la ruta del proyecto.
            let full_end = extend_path_end(text, end);
            out.push(SpanMatch {
                start,
                end: full_end,
                replacement: "[REDACTED_PATH]",
                finding: "path: ruta del repositorio redactada",
            });
        }
    }

    // Extrae el nombre de usuario de `/home/<user>` o `/Users/<user>` si existe en `repo_path`.
    let mut usernames = Vec::new();
    for candidate in &candidates {
        if let Some(user) = extract_path_username(candidate)
            && user.len() >= 4
            && !GENERIC_PATH_USERNAMES.contains(&user.to_ascii_lowercase().as_str())
            && !usernames.iter().any(|u: &String| u == user)
        {
            usernames.push(user.to_string());
        }
    }

    for user in usernames {
        for (start, _) in text.match_indices(user.as_str()) {
            let end = start + user.len();
            if is_word_boundary_before(text, start) && is_word_boundary_after(text, end) {
                out.push(SpanMatch {
                    start,
                    end,
                    replacement: "[REDACTED_PATH]",
                    finding: "path: nombre de usuario de ruta redactado",
                });
            }
        }
    }
}

fn extract_path_username(path_str: &str) -> Option<&str> {
    let rest = path_str
        .strip_prefix("/home/")
        .or_else(|| path_str.strip_prefix("/Users/"))?;
    let user = rest.split(['/', '\\']).next()?;
    if user.is_empty() { None } else { Some(user) }
}

fn collect_home_path_matches(text: &str, out: &mut Vec<SpanMatch>) {
    let bytes = text.as_bytes();
    let prefixes = ["/home/", "/Users/"];
    let mut i = 0usize;

    while i < bytes.len() {
        let mut matched_prefix = None;
        for prefix in prefixes {
            if text[i..].starts_with(prefix) && is_path_prefix_boundary(bytes, i) {
                matched_prefix = Some(prefix.len());
                break;
            }
        }

        if let Some(plen) = matched_prefix {
            let user_start = i + plen;
            let user_end = consume_segment(bytes, user_start);
            if user_end > user_start {
                let path_end = extend_path_end(text, user_end);
                out.push(SpanMatch {
                    start: i,
                    end: path_end,
                    replacement: "[REDACTED_PATH]",
                    finding: "path: ruta absoluta de usuario redactada",
                });
                i = path_end;
                continue;
            }
        }

        i = next_char_boundary(text, i);
    }
}

fn is_path_prefix_boundary(bytes: &[u8], start: usize) -> bool {
    if start == 0 {
        return true;
    }
    let prev = bytes[start - 1];
    !(prev.is_ascii_alphanumeric() || prev == b'_' || prev == b'-')
}

fn consume_segment(bytes: &[u8], mut idx: usize) -> usize {
    while idx < bytes.len() {
        let b = bytes[idx];
        if b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-') {
            idx += 1;
        } else {
            break;
        }
    }
    idx
}

fn extend_path_end(text: &str, mut end: usize) -> usize {
    let bytes = text.as_bytes();
    while end < bytes.len() {
        let b = bytes[end];
        if b.is_ascii_whitespace()
            || matches!(
                b,
                b'"' | b'\''
                    | b'`'
                    | b'('
                    | b')'
                    | b'['
                    | b']'
                    | b'{'
                    | b'}'
                    | b'<'
                    | b'>'
                    | b','
                    | b';'
            )
        {
            break;
        }
        end += 1;
    }
    while end > 0 && matches!(bytes[end - 1], b'.' | b':' | b'!' | b'?') {
        end -= 1;
    }
    // Asegura frontera UTF-8 válida si el carácter anterior fue multibyte.
    while !text.is_char_boundary(end) && end > 0 {
        end -= 1;
    }
    end
}

fn collect_secret_matches(text: &str, out: &mut Vec<SpanMatch>) {
    let bytes = text.as_bytes();
    let mut i = 0usize;

    while i < bytes.len() {
        // 1. CORVUS_SECRET_[A-Za-z0-9_]+
        if text[i..].starts_with("CORVUS_SECRET_") && is_ident_boundary_before(bytes, i) {
            let mut end = i + "CORVUS_SECRET_".len();
            while end < bytes.len() && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_') {
                end += 1;
            }
            if end > i + "CORVUS_SECRET_".len() {
                out.push(SpanMatch {
                    start: i,
                    end,
                    replacement: "[REDACTED_SECRET]",
                    finding: "secret: placeholder CORVUS_SECRET_* redactado",
                });
                i = end;
                continue;
            }
        }

        // 2. sk-[A-Za-z0-9_-]{12,}
        if text[i..].starts_with("sk-") && is_token_boundary_before(bytes, i) {
            let mut end = i + 3;
            while end < bytes.len()
                && (bytes[end].is_ascii_alphanumeric() || matches!(bytes[end], b'_' | b'-'))
            {
                end += 1;
            }
            if end - (i + 3) >= 12 {
                out.push(SpanMatch {
                    start: i,
                    end,
                    replacement: "[REDACTED_SECRET]",
                    finding: "secret: token sk-* redactado",
                });
                i = end;
                continue;
            }
        }

        // 3. ghp_[A-Za-z0-9]{12,}
        if text[i..].starts_with("ghp_") && is_ident_boundary_before(bytes, i) {
            let mut end = i + 4;
            while end < bytes.len() && bytes[end].is_ascii_alphanumeric() {
                end += 1;
            }
            if end - (i + 4) >= 12 {
                out.push(SpanMatch {
                    start: i,
                    end,
                    replacement: "[REDACTED_SECRET]",
                    finding: "secret: token ghp_* redactado",
                });
                i = end;
                continue;
            }
        }

        // 4. AKIA[0-9A-Z]{16}
        if text[i..].starts_with("AKIA") && is_ident_boundary_before(bytes, i) {
            let mut end = i + 4;
            while end < bytes.len()
                && (bytes[end].is_ascii_digit() || bytes[end].is_ascii_uppercase())
            {
                end += 1;
            }
            if end - i == 20 && is_ident_boundary_after(bytes, end) {
                out.push(SpanMatch {
                    start: i,
                    end,
                    replacement: "[REDACTED_SECRET]",
                    finding: "secret: clave AWS AKIA* redactada",
                });
                i = end;
                continue;
            }
        }

        // 5. Bearer <token>
        if starts_with_ignore_ascii_case(&text[i..], "Bearer ")
            && is_ident_boundary_before(bytes, i)
        {
            let mut tok_start = i + "Bearer ".len();
            while tok_start < bytes.len() && bytes[tok_start] == b' ' {
                tok_start += 1;
            }
            let mut end = tok_start;
            while end < bytes.len()
                && (bytes[end].is_ascii_alphanumeric() || matches!(bytes[end], b'.' | b'_' | b'-'))
            {
                end += 1;
            }
            while end > tok_start && bytes[end - 1] == b'.' {
                end -= 1;
            }
            if end - tok_start >= 12 {
                out.push(SpanMatch {
                    start: i,
                    end,
                    replacement: "[REDACTED_SECRET]",
                    finding: "secret: cabecera Bearer redactada",
                });
                i = end;
                continue;
            }
        }

        // 6. Asignaciones ([A-Za-z0-9_]*_)?(API_KEY|TOKEN|SECRET|PASSWORD)\s*=\s*...
        if (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_')
            && is_ident_boundary_before(bytes, i)
            && let Some(end) = try_match_secret_assignment(text, i)
        {
            out.push(SpanMatch {
                start: i,
                end,
                replacement: "[REDACTED_SECRET]",
                finding: "secret: asignación sensible redactada",
            });
            i = end;
            continue;
        }

        i = next_char_boundary(text, i);
    }
}

fn try_match_secret_assignment(text: &str, start: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut key_end = start;
    while key_end < bytes.len()
        && (bytes[key_end].is_ascii_alphanumeric() || bytes[key_end] == b'_')
    {
        key_end += 1;
    }
    if key_end == start {
        return None;
    }

    let key = &text[start..key_end];
    let key_upper = key.to_ascii_uppercase();
    let is_sensitive_key = ["API_KEY", "TOKEN", "SECRET", "PASSWORD"]
        .iter()
        .any(|suffix| key_upper == *suffix || key_upper.ends_with(&format!("_{suffix}")));
    if !is_sensitive_key {
        return None;
    }

    let mut eq_idx = key_end;
    while eq_idx < bytes.len() && bytes[eq_idx] == b' ' {
        eq_idx += 1;
    }
    if eq_idx >= bytes.len() || bytes[eq_idx] != b'=' {
        return None;
    }

    let mut val_start = eq_idx + 1;
    while val_start < bytes.len() && bytes[val_start] == b' ' {
        val_start += 1;
    }
    if val_start >= bytes.len() || matches!(bytes[val_start], b'\n' | b'\r') {
        return None;
    }

    let val_end = if bytes[val_start] == b'"' || bytes[val_start] == b'\'' {
        let quote = bytes[val_start];
        let mut cur = val_start + 1;
        while cur < bytes.len() && bytes[cur] != quote && !matches!(bytes[cur], b'\n' | b'\r') {
            cur += 1;
        }
        if cur < bytes.len() && bytes[cur] == quote {
            cur + 1
        } else {
            cur
        }
    } else {
        let mut cur = val_start;
        while cur < bytes.len()
            && !bytes[cur].is_ascii_whitespace()
            && !matches!(bytes[cur], b',' | b';' | b')' | b']' | b'}')
        {
            cur += 1;
        }
        cur
    };

    if val_end <= val_start {
        return None;
    }

    let raw_val = text[val_start..val_end].trim_matches(['"', '\'']);
    if raw_val.is_empty() || raw_val == "[REDACTED_SECRET]" {
        return None;
    }

    Some(val_end)
}

fn collect_email_matches(text: &str, out: &mut Vec<SpanMatch>) {
    let bytes = text.as_bytes();
    for (at_idx, _) in text.match_indices('@') {
        if at_idx == 0 || at_idx + 1 >= bytes.len() {
            continue;
        }

        let mut local_start = at_idx;
        while local_start > 0 && is_email_local_byte(bytes[local_start - 1]) {
            local_start -= 1;
        }
        if local_start == at_idx {
            continue;
        }
        // Evita recortar parcialmente un prefijo inválido.
        if local_start > 0 && (bytes[local_start - 1].is_ascii_alphanumeric()) {
            continue;
        }

        let mut domain_end = at_idx + 1;
        while domain_end < bytes.len() && is_email_domain_byte(bytes[domain_end]) {
            domain_end += 1;
        }
        while domain_end > at_idx + 1 && bytes[domain_end - 1] == b'.' {
            domain_end -= 1;
        }

        let domain = &text[at_idx + 1..domain_end];
        if !is_valid_email_domain(domain) {
            continue;
        }
        if domain_end < bytes.len()
            && (bytes[domain_end].is_ascii_alphanumeric()
                || matches!(bytes[domain_end], b'_' | b'-'))
        {
            continue;
        }

        out.push(SpanMatch {
            start: local_start,
            end: domain_end,
            replacement: "[REDACTED_EMAIL]",
            finding: "email: correo electrónico redactado",
        });
    }
}

fn is_email_local_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'%' | b'+' | b'-')
}

fn is_email_domain_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-')
}

fn is_valid_email_domain(domain: &str) -> bool {
    if domain.is_empty()
        || domain.starts_with('.')
        || domain.ends_with('.')
        || domain.contains("..")
    {
        return false;
    }
    let mut parts = domain.split('.');
    let Some(tld) = domain.split('.').next_back() else {
        return false;
    };
    if tld.len() < 2 || !tld.bytes().all(|b| b.is_ascii_alphabetic()) {
        return false;
    }
    let count = parts.clone().count();
    count >= 2 && parts.all(|p| !p.is_empty() && !p.starts_with('-') && !p.ends_with('-'))
}

fn collect_private_ip_matches(text: &str, out: &mut Vec<SpanMatch>) {
    let bytes = text.as_bytes();
    let mut i = 0usize;

    while i < bytes.len() {
        if bytes[i].is_ascii_digit()
            && is_ip_boundary_before(bytes, i)
            && let Some((end, octets)) = parse_ipv4(text, i)
            && is_ip_boundary_after(bytes, end)
            && is_rfc1918_private(octets)
        {
            out.push(SpanMatch {
                start: i,
                end,
                replacement: "[REDACTED_IP]",
                finding: "private_ip: dirección IP privada redactada",
            });
            i = end;
            continue;
        }
        i = next_char_boundary(text, i);
    }
}

fn parse_ipv4(text: &str, start: usize) -> Option<(usize, [u8; 4])> {
    let bytes = text.as_bytes();
    let mut idx = start;
    let mut octets = [0u8; 4];

    for (slot, octet) in octets.iter_mut().enumerate() {
        let num_start = idx;
        while idx < bytes.len() && bytes[idx].is_ascii_digit() && idx - num_start < 3 {
            idx += 1;
        }
        if idx == num_start {
            return None;
        }
        if idx < bytes.len() && bytes[idx].is_ascii_digit() {
            return None;
        }
        let val: u8 = text[num_start..idx].parse().ok()?;
        *octet = val;
        if slot < 3 {
            if idx >= bytes.len() || bytes[idx] != b'.' {
                return None;
            }
            idx += 1;
        }
    }

    Some((idx, octets))
}

fn is_rfc1918_private(octets: [u8; 4]) -> bool {
    octets[0] == 10
        || (octets[0] == 192 && octets[1] == 168)
        || (octets[0] == 172 && (16..=31).contains(&octets[1]))
}

fn is_ip_boundary_before(bytes: &[u8], start: usize) -> bool {
    if start == 0 {
        return true;
    }
    let prev = bytes[start - 1];
    !(prev.is_ascii_digit() || prev == b'.')
}

fn is_ip_boundary_after(bytes: &[u8], end: usize) -> bool {
    if end >= bytes.len() {
        return true;
    }
    let next = bytes[end];
    !(next.is_ascii_digit() || next == b'.')
}

fn collect_extra_term_matches(text: &str, terms: &[&str], out: &mut Vec<SpanMatch>) {
    for raw_term in terms {
        let term = raw_term.trim();
        if term.is_empty() {
            continue;
        }
        let term_lower = term.to_lowercase();
        for (start, _) in text.char_indices() {
            if let Some(end) = match_case_insensitive_at(text, start, &term_lower) {
                out.push(SpanMatch {
                    start,
                    end,
                    replacement: "[REDACTED_TERM]",
                    finding: "term: término sensible personalizado redactado",
                });
            }
        }
    }
}

fn match_case_insensitive_at(text: &str, start: usize, term_lower: &str) -> Option<usize> {
    let mut text_chars = text[start..].char_indices();
    let mut term_chars = term_lower.chars();

    loop {
        match term_chars.next() {
            None => unreachable!("term_lower non-empty"),
            Some(tc) => {
                let (_, ch) = text_chars.next()?;
                let mut lower_iter = ch.to_lowercase();
                if lower_iter.next() != Some(tc) {
                    return None;
                }
                for extra in lower_iter {
                    if term_chars.next() != Some(extra) {
                        return None;
                    }
                }
                if term_chars.as_str().is_empty() {
                    let next_offset = match text_chars.next() {
                        Some((offset, _)) => start + offset,
                        None => text.len(),
                    };
                    return Some(next_offset);
                }
            }
        }
    }
}

fn starts_with_ignore_ascii_case(haystack: &str, prefix: &str) -> bool {
    haystack.len() >= prefix.len()
        && haystack.is_char_boundary(prefix.len())
        && haystack[..prefix.len()].eq_ignore_ascii_case(prefix)
}

fn is_ident_boundary_before(bytes: &[u8], start: usize) -> bool {
    start == 0 || !(bytes[start - 1].is_ascii_alphanumeric() || bytes[start - 1] == b'_')
}

fn is_ident_boundary_after(bytes: &[u8], end: usize) -> bool {
    end >= bytes.len() || !(bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_')
}

fn is_token_boundary_before(bytes: &[u8], start: usize) -> bool {
    start == 0
        || !(bytes[start - 1].is_ascii_alphanumeric() || matches!(bytes[start - 1], b'_' | b'-'))
}

fn is_word_boundary_before(text: &str, start: usize) -> bool {
    if start == 0 {
        return true;
    }
    text[..start]
        .chars()
        .next_back()
        .is_none_or(|c| !(c.is_alphanumeric() || c == '_'))
}

fn is_word_boundary_after(text: &str, end: usize) -> bool {
    if end >= text.len() {
        return true;
    }
    text[end..]
        .chars()
        .next()
        .is_none_or(|c| !(c.is_alphanumeric() || c == '_'))
}

fn next_char_boundary(text: &str, idx: usize) -> usize {
    let mut next = idx + 1;
    while next < text.len() && !text.is_char_boundary(next) {
        next += 1;
    }
    next
}
