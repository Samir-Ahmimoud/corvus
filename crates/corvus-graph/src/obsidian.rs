//! Proyección y sincronización bidireccional del Context Graph hacia una bóveda Markdown Obsidian.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use chrono::Utc;
use corvus_core::{CorvusError, MemoryScope, MemoryStatus, ProjectId, Result, VaultSyncReport};
use sha2::{Digest, Sha256};

use crate::sanitizer::sanitize_for_global;
use crate::store::{GraphEdge, GraphNode, GraphStore, VaultFileState};

/// Exporta los nodos activos y `Superseded` del grafo a archivos Markdown Obsidian con frontmatter YAML y `[[wikilinks]]`.
pub fn export_to_vault(store: &GraphStore, vault_root: &Path) -> Result<usize> {
    std::fs::create_dir_all(vault_root)?;

    let nodes: Vec<GraphNode> = store
        .list_nodes(None, false)?
        .into_iter()
        .filter(|n| matches!(n.status, MemoryStatus::Active | MemoryStatus::Superseded))
        .collect();

    let existing_states = store.list_vault_states()?;
    let mut state_by_node: HashMap<String, Vec<VaultFileState>> = HashMap::new();
    for st in existing_states {
        state_by_node
            .entry(st.node_id.clone())
            .or_default()
            .push(st);
    }

    // 1. Asigna rutas relativas estables dentro de la bóveda para cada nodo.
    let mut target_paths: HashMap<String, String> = HashMap::with_capacity(nodes.len());
    let mut used_paths: HashMap<String, String> = HashMap::with_capacity(nodes.len());
    let mut node_meta: HashMap<String, (MemoryScope, String, String)> =
        HashMap::with_capacity(nodes.len());

    for node in &nodes {
        let dir_prefix = node_dir_prefix(node);
        let tracked = state_by_node.get(&node.id).and_then(|list| {
            list.iter().find(|st| {
                st.file_path.starts_with(&dir_prefix) && vault_root.join(&st.file_path).exists()
            })
        });

        let rel_path = if let Some(st) = tracked {
            st.file_path.clone()
        } else {
            let base = format!(
                "{dir_prefix}{}-{}",
                slugify(&node.title),
                short_id(&node.id)
            );
            let mut candidate = format!("{base}.md");
            let mut suffix = 2usize;
            while used_paths
                .get(&candidate)
                .is_some_and(|owner| owner != &node.id)
            {
                candidate = format!("{base}-{suffix}.md");
                suffix += 1;
            }
            candidate
        };

        let stem = Path::new(&rel_path)
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| short_id(&node.id));

        used_paths.insert(rel_path.clone(), node.id.clone());
        target_paths.insert(node.id.clone(), rel_path);
        node_meta.insert(node.id.clone(), (node.scope, stem, node.title.clone()));
    }

    // 2. Agrupa aristas salientes vigentes por nodo origen.
    let active_edges = store.list_edges(true)?;
    let mut outgoing: HashMap<String, Vec<GraphEdge>> = HashMap::new();
    for edge in active_edges {
        outgoing
            .entry(edge.from_node.clone())
            .or_default()
            .push(edge);
    }

    // 3. Renderiza, escribe solo cuando cambia el SHA-256 y actualiza `vault_file_state`.
    let mut exported_count = 0usize;
    for node in &nodes {
        let Some(rel_path) = target_paths.get(&node.id) else {
            continue;
        };
        let edges = outgoing.get(&node.id).map(Vec::as_slice).unwrap_or(&[]);
        let markdown = render_node_markdown(node, edges, &node_meta);
        let new_sha = sha256_hex(markdown.as_bytes());

        // Limpia registros huérfanos si el nodo cambió de vista/ruta en la bóveda.
        if let Some(old_list) = state_by_node.get(&node.id) {
            for old in old_list {
                if old.file_path != *rel_path {
                    let old_abs = vault_root.join(&old.file_path);
                    if old_abs.exists() {
                        let _ = std::fs::remove_file(&old_abs);
                    }
                    store.delete_vault_state(&old.file_path)?;
                }
            }
        }

        let abs_path = vault_root.join(rel_path);
        let needs_write = match store.get_vault_state(rel_path)? {
            Some(st) if st.sha256 == new_sha && st.node_id == node.id && abs_path.exists() => {
                match std::fs::read(&abs_path) {
                    Ok(disk_bytes) => sha256_hex(&disk_bytes) != new_sha,
                    Err(_) => true,
                }
            }
            _ => true,
        };

        if needs_write {
            if let Some(parent) = abs_path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(&abs_path, markdown.as_bytes())?;
            store.upsert_vault_state(rel_path, &node.id, &new_sha, Utc::now())?;
        }

        exported_count += 1;
    }

    Ok(exported_count)
}

/// Sincroniza bidireccionalmente Obsidian <-> SQLite: importa ediciones humanas y re-exporta la bóveda.
pub fn sync_vault(store: &GraphStore, vault_root: &Path) -> Result<VaultSyncReport> {
    let mut imported_updates = 0usize;

    if vault_root.exists() {
        let mut md_files = Vec::new();
        collect_markdown_files(vault_root, &mut md_files)?;
        md_files.sort();

        for abs_path in md_files {
            let rel_path = relative_unix_path(vault_root, &abs_path)?;
            let Some(state) = store.get_vault_state(&rel_path)? else {
                continue;
            };

            let disk_bytes = std::fs::read(&abs_path)?;
            let disk_sha = sha256_hex(&disk_bytes);
            if disk_sha == state.sha256 {
                continue;
            }

            let Some(mut node) = store.get_node(&state.node_id)? else {
                continue;
            };

            let content = String::from_utf8(disk_bytes).map_err(|e| {
                CorvusError::Config(format!(
                    "El archivo Obsidian '{}' no es UTF-8 válido: {e}",
                    abs_path.display()
                ))
            })?;

            apply_obsidian_edits(&content, &mut node)?;
            store.update_node(&node)?;
            imported_updates += 1;
        }
    }

    let exported_files = export_to_vault(store, vault_root)?;
    tracing::debug!(
        vault = %vault_root.display(),
        exported_files,
        imported_updates,
        "Sincronización de bóveda Obsidian completada"
    );
    Ok(VaultSyncReport {
        exported_files,
        imported_updates,
        vault_path: vault_root.to_path_buf(),
    })
}

fn node_dir_prefix(node: &GraphNode) -> String {
    let view = node.view.to_string();
    match node.scope {
        MemoryScope::Global => format!("global/{view}/"),
        MemoryScope::Project(pid) => format!("projects/{}/{view}/", short_project_id(pid)),
    }
}

fn short_project_id(pid: ProjectId) -> String {
    pid.to_string().chars().take(8).collect()
}

fn short_id(id: &str) -> String {
    let cleaned: String = id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .take(8)
        .collect();
    if cleaned.is_empty() {
        "node".to_string()
    } else {
        cleaned
    }
}

fn slugify(title: &str) -> String {
    let mut slug = String::new();
    let mut prev_dash = false;

    for ch in title.chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if ch.is_alphanumeric() {
            for lc in ch.to_lowercase() {
                if lc.is_ascii_alphanumeric() {
                    slug.push(lc);
                    prev_dash = false;
                }
            }
        } else if !prev_dash && !slug.is_empty() {
            slug.push('-');
            prev_dash = true;
        }

        if slug.len() >= 48 {
            break;
        }
    }

    let trimmed = slug.trim_matches('-').to_string();
    if trimmed.is_empty() {
        "memoria".to_string()
    } else {
        trimmed
    }
}

fn render_node_markdown(
    node: &GraphNode,
    outgoing_edges: &[GraphEdge],
    node_meta: &HashMap<String, (MemoryScope, String, String)>,
) -> String {
    let mut out = String::new();
    let scope_val = match node.scope {
        MemoryScope::Global => "global".to_string(),
        MemoryScope::Project(pid) => format!("project:{pid}"),
    };
    let valid_to_val = node
        .valid_to
        .map(|dt| dt.to_rfc3339())
        .unwrap_or_else(|| "null".to_string());
    let summary_json =
        serde_json::to_string(&node.short_summary).unwrap_or_else(|_| "\"\"".to_string());

    let _ = writeln!(out, "---");
    let _ = writeln!(out, "id: {}", node.id);
    let _ = writeln!(out, "scope: {scope_val}");
    let _ = writeln!(out, "view: {}", node.view);
    let _ = writeln!(out, "layer: {}", node.layer);
    let _ = writeln!(out, "status: {}", node.status);
    let _ = writeln!(out, "confidence: {:.2}", node.confidence);
    let _ = writeln!(out, "valid_from: {}", node.valid_from.to_rfc3339());
    let _ = writeln!(out, "valid_to: {valid_to_val}");
    let _ = writeln!(out, "short_summary: {summary_json}");
    if node.tags.is_empty() {
        let _ = writeln!(out, "tags: []");
    } else {
        let _ = writeln!(out, "tags:");
        for tag in &node.tags {
            let tag_json = serde_json::to_string(tag).unwrap_or_else(|_| "\"\"".to_string());
            let _ = writeln!(out, "  - {tag_json}");
        }
    }
    let _ = writeln!(out, "---");
    let _ = writeln!(out);
    let _ = writeln!(out, "# {}", node.title.trim());

    let body_trimmed = node.body.trim();
    if !body_trimmed.is_empty() {
        let _ = writeln!(out);
        let _ = writeln!(out, "{body_trimmed}");
    }

    let mut wikilinks = Vec::new();
    for edge in outgoing_edges {
        if let Some((target_scope, target_stem, target_title)) = node_meta.get(&edge.to_node) {
            // Aislamiento: una nota en `global/` nunca enlaza directamente a títulos de proyecto.
            if node.scope == MemoryScope::Global && *target_scope != MemoryScope::Global {
                continue;
            }
            wikilinks.push((edge.relation, target_stem.as_str(), target_title.as_str()));
        }
    }

    if !wikilinks.is_empty() {
        wikilinks.sort_by(|a, b| a.0.to_string().cmp(&b.0.to_string()).then(a.1.cmp(b.1)));
        let _ = writeln!(out);
        let _ = writeln!(out, "## Relaciones");
        let _ = writeln!(out);
        for (relation, target_stem, target_title) in wikilinks {
            let clean_title = target_title.replace(['|', '[', ']', '\n', '\r'], " ");
            let _ = writeln!(out, "- {relation}:: [[{target_stem}|{clean_title}]]");
        }
    }

    out
}

#[derive(Default)]
struct ParsedFrontmatter {
    title: Option<String>,
    short_summary: Option<String>,
    tags: Option<Vec<String>>,
    status: Option<MemoryStatus>,
}

fn apply_obsidian_edits(content: &str, node: &mut GraphNode) -> Result<()> {
    let normalized = content.replace("\r\n", "\n");
    let (fm, markdown_body) = split_frontmatter_and_body(&normalized);

    if let Some(short_summary) = fm.short_summary {
        node.short_summary = short_summary;
    }
    if let Some(tags) = fm.tags {
        node.tags = tags;
    }
    if let Some(status) = fm.status
        && status != node.status
    {
        match status {
            MemoryStatus::Active => node.valid_to = None,
            MemoryStatus::Superseded | MemoryStatus::Rejected => {
                if node.valid_to.is_none() {
                    node.valid_to = Some(Utc::now());
                }
            }
            MemoryStatus::Candidate => {}
        }
        node.status = status;
    }

    let before_relations = extract_before_relations(markdown_body);
    let (heading_title, parsed_body) = extract_h1_and_body(before_relations);

    if let Some(fm_title) = fm.title.filter(|t| !t.trim().is_empty()) {
        node.title = fm_title;
    } else if let Some(h1) = heading_title.filter(|t| !t.trim().is_empty()) {
        node.title = h1;
    }

    node.body = parsed_body;

    if node.scope == MemoryScope::Global {
        node.title = sanitize_for_global(&node.title, None, &[]).sanitized_text;
        node.short_summary = sanitize_for_global(&node.short_summary, None, &[]).sanitized_text;
        node.body = sanitize_for_global(&node.body, None, &[]).sanitized_text;
    }

    node.human_edited = true;
    node.confidence = 1.0;
    node.updated_at = Utc::now();

    Ok(())
}

fn split_frontmatter_and_body(normalized: &str) -> (ParsedFrontmatter, &str) {
    let Some(after_open) = normalized.strip_prefix("---\n") else {
        return (ParsedFrontmatter::default(), normalized);
    };

    let Some(close_idx) = find_frontmatter_end(after_open) else {
        return (ParsedFrontmatter::default(), normalized);
    };

    let fm_text = &after_open[..close_idx];
    let rest_start = close_idx + 3; // longitud de "---"
    let rest = after_open[rest_start..]
        .strip_prefix('\n')
        .unwrap_or(&after_open[rest_start..]);

    (parse_frontmatter(fm_text), rest)
}

fn find_frontmatter_end(text: &str) -> Option<usize> {
    if text.starts_with("---\n") || text == "---" {
        return Some(0);
    }
    let mut offset = 0usize;
    for line in text.split_inclusive('\n') {
        if line.trim_end_matches('\n') == "---" {
            return Some(offset);
        }
        offset += line.len();
    }
    None
}

fn parse_frontmatter(fm_text: &str) -> ParsedFrontmatter {
    let mut parsed = ParsedFrontmatter::default();
    let mut in_tags_list = false;
    let mut tags_acc = Vec::new();

    for raw_line in fm_text.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }

        if in_tags_list {
            if let Some(item) = trimmed.strip_prefix("- ") {
                let tag = unquote_yaml_scalar(item.trim());
                if !tag.is_empty() {
                    tags_acc.push(tag);
                }
                continue;
            }
            if !raw_line.starts_with(' ') && !raw_line.starts_with('\t') {
                parsed.tags = Some(std::mem::take(&mut tags_acc));
                in_tags_list = false;
            } else {
                continue;
            }
        }

        let Some((key, value)) = raw_line.split_once(':') else {
            continue;
        };
        let key = key.trim();
        let val = value.trim();

        match key {
            "title" => {
                parsed.title = Some(unquote_yaml_scalar(val));
            }
            "short_summary" => {
                parsed.short_summary = Some(unquote_yaml_scalar(val));
            }
            "status" => {
                let raw_status = unquote_yaml_scalar(val);
                if let Ok(st) = MemoryStatus::from_str(&raw_status) {
                    parsed.status = Some(st);
                }
            }
            "tags" => {
                if val.is_empty() {
                    in_tags_list = true;
                    tags_acc.clear();
                } else if val == "[]" {
                    parsed.tags = Some(Vec::new());
                } else if val.starts_with('[') && val.ends_with(']') {
                    let inner = &val[1..val.len() - 1];
                    let items: Vec<String> = inner
                        .split(',')
                        .map(|s| unquote_yaml_scalar(s.trim()))
                        .filter(|s| !s.is_empty())
                        .collect();
                    parsed.tags = Some(items);
                } else {
                    let single = unquote_yaml_scalar(val);
                    if !single.is_empty() {
                        parsed.tags = Some(vec![single]);
                    }
                }
            }
            _ => {}
        }
    }

    if in_tags_list {
        parsed.tags = Some(tags_acc);
    }

    parsed
}

fn unquote_yaml_scalar(raw: &str) -> String {
    if raw.starts_with('"') && raw.ends_with('"') && raw.len() >= 2 {
        if let Ok(decoded) = serde_json::from_str::<String>(raw) {
            return decoded;
        }
        return raw[1..raw.len() - 1].to_string();
    }
    if raw.starts_with('\'') && raw.ends_with('\'') && raw.len() >= 2 {
        return raw[1..raw.len() - 1].replace("''", "'");
    }
    raw.to_string()
}

fn extract_before_relations(markdown_body: &str) -> &str {
    let mut offset = 0usize;
    for line in markdown_body.split_inclusive('\n') {
        if line.trim_end_matches('\n').trim() == "## Relaciones" {
            return &markdown_body[..offset];
        }
        offset += line.len();
    }
    markdown_body
}

fn extract_h1_and_body(section: &str) -> (Option<String>, String) {
    let trimmed = section.trim();
    if trimmed.is_empty() {
        return (None, String::new());
    }

    let mut lines = trimmed.lines();
    if let Some(first_line) = lines.next()
        && let Some(h1) = first_line.strip_prefix("# ")
    {
        let title = h1.trim().to_string();
        let rest: Vec<&str> = lines.collect();
        let body = rest.join("\n").trim().to_string();
        return (Some(title), body);
    }

    (None, trimmed.to_string())
}

fn collect_markdown_files(dir: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.is_dir() {
            collect_markdown_files(&path, out)?;
        } else if path.extension().and_then(|s| s.to_str()) == Some("md") {
            out.push(path);
        }
    }
    Ok(())
}

fn relative_unix_path(root: &Path, full: &Path) -> Result<String> {
    let rel = full.strip_prefix(root).map_err(|e| {
        CorvusError::Config(format!(
            "No se pudo relativizar '{}' respecto a '{}': {e}",
            full.display(),
            root.display()
        ))
    })?;
    let parts: Vec<String> = rel
        .components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect();
    Ok(parts.join("/"))
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let digest = hasher.finalize();
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        let _ = write!(out, "{byte:02x}");
    }
    out
}
