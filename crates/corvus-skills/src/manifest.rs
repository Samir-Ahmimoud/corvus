//! Carga, validación de rutas y verificación criptográfica de manifiestos de skills (`skill.toml` + `SKILL.md`).

use std::fmt::Write as _;
use std::path::{Component, Path, PathBuf};

use corvus_core::{CorvusError, Result, SkillExecutionMode, SkillManifest};
use sha2::{Digest, Sha256};

/// Nombre estándar del archivo de manifiesto declarativo de una skill.
pub const MANIFEST_FILE: &str = "skill.toml";

/// Nombre estándar del archivo Markdown con instrucciones de una skill.
pub const INSTRUCTIONS_FILE: &str = "SKILL.md";

/// Longitud máxima permitida para el nombre y versión de una skill.
const MAX_IDENTIFIER_LEN: usize = 64;

/// Paquete completo de skill cargado y validado desde disco.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadedSkillPackage {
    pub manifest: SkillManifest,
    pub instructions_md: String,
    pub wasm_bytes: Option<Vec<u8>>,
    pub bundle_sha256: String,
}

/// Valida que el nombre de una skill cumpla `[a-z0-9_-]`, no esté vacío y no exceda 64 caracteres.
pub fn validate_skill_name(name: &str) -> Result<()> {
    if name.is_empty() || name.len() > MAX_IDENTIFIER_LEN {
        return Err(CorvusError::Config(format!(
            "Nombre de skill inválido '{name}': debe tener entre 1 y {MAX_IDENTIFIER_LEN} caracteres"
        )));
    }
    if !name
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
    {
        return Err(CorvusError::Config(format!(
            "Nombre de skill inválido '{name}': solo se permiten caracteres [a-z0-9_-]"
        )));
    }
    Ok(())
}

/// Valida que la versión de una skill no esté vacía ni contenga secuencias inseguras para rutas.
pub(crate) fn validate_skill_version(version: &str) -> Result<()> {
    let trimmed = version.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_IDENTIFIER_LEN {
        return Err(CorvusError::Config(format!(
            "Versión de skill inválida '{version}': debe tener entre 1 y {MAX_IDENTIFIER_LEN} caracteres"
        )));
    }
    if trimmed.contains("..")
        || !trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'+'))
    {
        return Err(CorvusError::Config(format!(
            "Versión de skill inválida '{version}': usa únicamente [a-zA-Z0-9._+-] sin '..'"
        )));
    }
    Ok(())
}

/// Valida que un `entrypoint` sea una ruta relativa limpia sin traversal (`..`), `/` inicial ni `\0`.
pub fn validate_entrypoint_relpath(rel: &str) -> Result<PathBuf> {
    if rel.contains('\0') {
        return Err(CorvusError::PolicyDenied(
            "Entrypoint inválido: contiene byte nulo".to_string(),
        ));
    }
    let trimmed = rel.trim();
    if trimmed.is_empty() {
        return Err(CorvusError::Config(
            "Entrypoint de skill no puede estar vacío".to_string(),
        ));
    }
    if trimmed.starts_with('/') || trimmed.starts_with('\\') || trimmed.contains('\\') {
        return Err(CorvusError::PolicyDenied(format!(
            "Entrypoint '{rel}' rechazado: debe ser una ruta relativa POSIX sin '/' inicial ni '\\'"
        )));
    }

    let mut clean = PathBuf::new();
    for component in Path::new(trimmed).components() {
        match component {
            Component::Normal(seg) => clean.push(seg),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(CorvusError::PolicyDenied(format!(
                    "Entrypoint '{rel}' rechazado por política Zero-Trust: componente de ruta no permitido"
                )));
            }
        }
    }

    if clean.as_os_str().is_empty() {
        return Err(CorvusError::Config(format!(
            "Entrypoint '{rel}' no resuelve a ningún archivo o comando válido"
        )));
    }

    Ok(clean)
}

/// Calcula el resumen criptográfico SHA-256 en hexadecimal minúscula para un slice de bytes.
#[must_use]
pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    encode_digest(&hasher.finalize())
}

/// Calcula de forma determinista el SHA-256 completo del paquete (`skill.toml` + `SKILL.md` + `.wasm`).
#[must_use]
pub fn compute_bundle_sha256(
    manifest_toml: &str,
    instructions_md: &str,
    wasm_bytes: Option<&[u8]>,
) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"corvus-skill-bundle-v1\0");
    hasher.update((manifest_toml.len() as u64).to_le_bytes());
    hasher.update(manifest_toml.as_bytes());
    hasher.update(b"\0SKILL.md\0");
    hasher.update((instructions_md.len() as u64).to_le_bytes());
    hasher.update(instructions_md.as_bytes());
    hasher.update(b"\0WASM\0");
    match wasm_bytes {
        Some(bytes) => {
            hasher.update([1u8]);
            hasher.update((bytes.len() as u64).to_le_bytes());
            hasher.update(bytes);
        }
        None => {
            hasher.update([0u8]);
        }
    }
    encode_digest(&hasher.finalize())
}

fn encode_digest(digest: &[u8]) -> String {
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// Carga y valida un paquete de skill (`skill.toml`, `SKILL.md` y `.wasm` si aplica) desde `source_dir`.
pub fn load_skill_package(source_dir: &Path) -> Result<LoadedSkillPackage> {
    if !source_dir.is_dir() {
        return Err(CorvusError::NotFound(format!(
            "El directorio de skill '{}' no existe",
            source_dir.display()
        )));
    }

    let manifest_path = source_dir.join(MANIFEST_FILE);
    if !manifest_path.is_file() {
        return Err(CorvusError::NotFound(format!(
            "Falta '{}' en '{}'",
            MANIFEST_FILE,
            source_dir.display()
        )));
    }
    let instructions_path = source_dir.join(INSTRUCTIONS_FILE);
    if !instructions_path.is_file() {
        return Err(CorvusError::NotFound(format!(
            "Falta '{}' en '{}'",
            INSTRUCTIONS_FILE,
            source_dir.display()
        )));
    }

    let manifest_toml = std::fs::read_to_string(&manifest_path)?;
    let instructions_md = std::fs::read_to_string(&instructions_path)?;
    let manifest: SkillManifest = toml::from_str(&manifest_toml)
        .map_err(|e| CorvusError::Config(format!("Error parseando '{}': {e}", MANIFEST_FILE)))?;

    validate_skill_name(&manifest.name)?;
    validate_skill_version(&manifest.version)?;

    let wasm_bytes = match manifest.execution_mode {
        SkillExecutionMode::Wasm => {
            let entrypoint = manifest.entrypoint.as_deref().ok_or_else(|| {
                CorvusError::Config(format!(
                    "La skill '{}' en modo wasm requiere un campo 'entrypoint'",
                    manifest.name
                ))
            })?;
            let relpath = validate_entrypoint_relpath(entrypoint)?;
            let wasm_path = source_dir.join(&relpath);
            if !wasm_path.is_file() {
                return Err(CorvusError::NotFound(format!(
                    "No se encontró el binario WASM '{}' en '{}'",
                    relpath.display(),
                    source_dir.display()
                )));
            }
            // Evita escapes fuera del directorio fuente mediante enlaces simbólicos.
            let canon_root = std::fs::canonicalize(source_dir)?;
            let canon_wasm = std::fs::canonicalize(&wasm_path)?;
            if !canon_wasm.starts_with(&canon_root) {
                return Err(CorvusError::PolicyDenied(format!(
                    "El entrypoint '{}' apunta fuera del paquete de skill",
                    relpath.display()
                )));
            }
            Some(std::fs::read(&canon_wasm)?)
        }
        SkillExecutionMode::SandboxCommand => {
            if let Some(entrypoint) = manifest.entrypoint.as_deref() {
                let _ = validate_entrypoint_relpath(entrypoint)?;
            }
            None
        }
        SkillExecutionMode::PromptOnly => None,
    };

    let bundle_sha256 =
        compute_bundle_sha256(&manifest_toml, &instructions_md, wasm_bytes.as_deref());

    if let Some(pinned_sha) = manifest.sha256.as_deref() {
        let normalized = pinned_sha.trim().to_ascii_lowercase();
        if normalized.len() != 64 || !normalized.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(CorvusError::PolicyDenied(format!(
                "El campo sha256 fijado en '{}' no es un SHA-256 hexadecimal válido",
                manifest.name
            )));
        }
        let matches_bundle = normalized == bundle_sha256;
        let matches_wasm = wasm_bytes
            .as_deref()
            .is_some_and(|bytes| normalized == sha256_hex(bytes));
        if !matches_bundle && !matches_wasm {
            return Err(CorvusError::PolicyDenied(format!(
                "Integridad rechazada para '{}': el sha256 fijado ({normalized}) no coincide con el paquete ({bundle_sha256})",
                manifest.name
            )));
        }
    }

    Ok(LoadedSkillPackage {
        manifest,
        instructions_md,
        wasm_bytes,
        bundle_sha256,
    })
}
