//! Gestión de configuración TOML, árbol de archivos, creación de workspaces,
//! diálogos nativos de sistema y resaltado sintáctico ligero en Rust puro.

use std::cmp::Ordering;
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail};
use corvus_core::ProjectPolicy;
use egui::text::{LayoutJob, TextFormat};
use egui::{Color32, FontId};
use serde::{Deserialize, Serialize};

use crate::state::DEFAULT_DESKTOP_MODEL;
use crate::theme::{AppearanceSettings, ThemePalette};
use crate::voice::{VoiceSettings, find_binary};

const IGNORED_TREE_ENTRIES: &[&str] = &[".git", "target", "node_modules", ".corvus-worktrees"];

/// Configuración persistible completa de la aplicación de escritorio `corvus-desktop`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DesktopSettings {
    /// Preferencias visuales (tema, escala de fuente, densidad).
    pub appearance: AppearanceSettings,
    /// Preferencias de captura de audio, STT Whisper y TTS Piper.
    pub voice: VoiceSettings,
    /// Modelo LLM predeterminado al abrir nuevas sesiones.
    pub default_model: String,
    /// Arranca automáticamente `corvusd` si no está escuchando en el socket IPC.
    pub auto_start_daemon: bool,
    /// Último workspace abierto para restaurarlo al iniciar.
    pub last_workspace: Option<PathBuf>,
    /// Visibilidad del panel lateral izquierdo (explorador / sesiones).
    pub show_sidebar: bool,
    /// Visibilidad del panel inspector derecho.
    pub show_inspector: bool,
}

impl Default for DesktopSettings {
    fn default() -> Self {
        Self {
            appearance: AppearanceSettings::default(),
            voice: VoiceSettings::default(),
            default_model: DEFAULT_DESKTOP_MODEL.to_string(),
            auto_start_daemon: true,
            last_workspace: None,
            show_sidebar: true,
            show_inspector: false,
        }
    }
}

/// Ruta por defecto del archivo `desktop.toml` siguiendo XDG Base Directory.
#[must_use]
pub fn default_desktop_config_path() -> PathBuf {
    if let Ok(dir) = std::env::var("XDG_CONFIG_HOME")
        && !dir.trim().is_empty()
    {
        return PathBuf::from(dir).join("corvus").join("desktop.toml");
    }
    if let Ok(home) = std::env::var("HOME")
        && !home.trim().is_empty()
    {
        return PathBuf::from(home).join(".config/corvus/desktop.toml");
    }
    PathBuf::from("desktop.toml")
}

/// Carga la configuración desde un archivo TOML o devuelve valores por defecto si falta o falla.
#[must_use]
pub fn load_settings_from(path: &Path) -> DesktopSettings {
    let Ok(raw) = fs::read_to_string(path) else {
        return DesktopSettings::default();
    };
    match toml::from_str(&raw) {
        Ok(settings) => settings,
        Err(err) => {
            // Un TOML inválido no puede resetear la configuración en silencio: se avisa y se
            // conserva una copia del archivo roto para que el usuario pueda recuperarlo.
            tracing::warn!(
                path = %path.display(),
                "Configuración TOML inválida ({err}); se usan valores por defecto"
            );
            let backup = path.with_extension("toml.invalid");
            if let Err(copy_err) = fs::copy(path, &backup) {
                tracing::warn!(
                    backup = %backup.display(),
                    "No se pudo respaldar la configuración inválida: {copy_err}"
                );
            } else {
                tracing::warn!("Copia de la configuración inválida en {}", backup.display());
            }
            DesktopSettings::default()
        }
    }
}

/// Guarda la configuración de escritorio en formato TOML creando directorios padre si hace falta.
pub fn save_settings_to(path: &Path, settings: &DesktopSettings) -> Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent).with_context(|| {
            format!(
                "No se pudo crear el directorio de configuración {}",
                parent.display()
            )
        })?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
        }
    }

    let serialized = toml::to_string_pretty(settings)
        .context("Error serializando la configuración de escritorio a TOML")?;

    // Escritura atómica: un corte a mitad de `fs::write` dejaba un TOML truncado que
    // `load_settings_from` descartaba, perdiendo toda la configuración.
    let tmp_path = path.with_extension("toml.tmp");
    fs::write(&tmp_path, serialized).with_context(|| {
        format!(
            "No se pudo escribir el archivo temporal de configuración {}",
            tmp_path.display()
        )
    })?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&tmp_path, fs::Permissions::from_mode(0o600));
    }

    fs::rename(&tmp_path, path).with_context(|| {
        let _ = fs::remove_file(&tmp_path);
        format!(
            "No se pudo reemplazar el archivo de configuración {}",
            path.display()
        )
    })?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    }

    Ok(())
}

/// Entrada del árbol de archivos del workspace renderizado en la barra lateral.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileTreeEntry {
    /// Ruta completa en disco de la entrada.
    pub path: PathBuf,
    /// Nombre base legible (archivo o carpeta).
    pub name: String,
    /// `true` si representa un directorio.
    pub is_dir: bool,
    /// Profundidad relativa respecto a la raíz del workspace (`0` para hijos directos de `root`).
    pub depth: usize,
}

/// Escanea el árbol de archivos expandido hasta `max_entries`, ordenando carpetas antes que archivos.
pub fn scan_directory_tree(
    root: &Path,
    expanded_dirs: &HashSet<PathBuf>,
    max_entries: usize,
) -> Result<Vec<FileTreeEntry>> {
    if !root.is_dir() {
        bail!(
            "La raíz del workspace no es un directorio: {}",
            root.display()
        );
    }

    let mut entries = Vec::new();
    scan_dir_recursive(root, 0, expanded_dirs, max_entries, &mut entries)?;
    Ok(entries)
}

fn scan_dir_recursive(
    dir: &Path,
    depth: usize,
    expanded_dirs: &HashSet<PathBuf>,
    max_entries: usize,
    out: &mut Vec<FileTreeEntry>,
) -> Result<()> {
    if out.len() >= max_entries {
        return Ok(());
    }

    let read_dir = fs::read_dir(dir)
        .with_context(|| format!("No se pudo leer el directorio {}", dir.display()))?;

    let mut children = Vec::new();
    for item in read_dir {
        let entry =
            item.with_context(|| format!("Error leyendo entrada dentro de {}", dir.display()))?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if should_ignore_tree_entry(&name) {
            continue;
        }

        let file_type = entry.file_type().with_context(|| {
            format!(
                "No se pudo inspeccionar el tipo de entrada {}",
                entry.path().display()
            )
        })?;
        let is_dir = file_type.is_dir();

        children.push(FileTreeEntry {
            path: entry.path(),
            name,
            is_dir,
            depth,
        });
    }

    children.sort_by(compare_tree_entries);

    for child in children {
        if out.len() >= max_entries {
            break;
        }
        let recurse = child.is_dir && expanded_dirs.contains(&child.path);
        let child_path = child.path.clone();
        out.push(child);

        if recurse {
            // Un subdirectorio ilegible no puede vaciar el árbol completo: se omite su
            // contenido y se conserva el resto de la exploración.
            if let Err(err) =
                scan_dir_recursive(&child_path, depth + 1, expanded_dirs, max_entries, out)
            {
                tracing::warn!(
                    path = %child_path.display(),
                    "No se pudo expandir el directorio: {err:#}"
                );
            }
        }
    }

    Ok(())
}

fn should_ignore_tree_entry(name: &str) -> bool {
    if IGNORED_TREE_ENTRIES.contains(&name) {
        return true;
    }
    name.starts_with('.') && name != ".corvus-policy.toml"
}

fn compare_tree_entries(a: &FileTreeEntry, b: &FileTreeEntry) -> Ordering {
    b.is_dir
        .cmp(&a.is_dir)
        .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
        .then_with(|| a.name.cmp(&b.name))
}

/// Especificación para crear e inicializar un nuevo workspace desde la interfaz gráfica.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewWorkspaceSpec {
    /// Directorio padre donde se creará la carpeta del proyecto.
    pub parent_dir: PathBuf,
    /// Nombre de la carpeta del nuevo workspace.
    pub name: String,
    /// Inicializa repositorio Git con commit inicial si está activo.
    pub init_git: bool,
    /// Escribe un archivo `.corvus-policy.toml` válido por defecto si no existe.
    pub write_policy: bool,
}

/// Crea un nuevo workspace validando el nombre contra traversal y generando archivos iniciales.
pub fn create_workspace(spec: &NewWorkspaceSpec) -> Result<PathBuf> {
    let name = spec.name.trim();
    validate_workspace_name(name)?;

    if spec.parent_dir.as_os_str().is_empty() {
        bail!("El directorio padre del workspace no puede estar vacío.");
    }

    let workspace_dir = spec.parent_dir.join(name);
    fs::create_dir_all(&workspace_dir).with_context(|| {
        format!(
            "No se pudo crear la carpeta del workspace {}",
            workspace_dir.display()
        )
    })?;

    let readme_path = workspace_dir.join("README.md");
    if !readme_path.exists() {
        let readme = format!("# {name}\n\nWorkspace generado por Corvus ADE.\n");
        fs::write(&readme_path, readme)
            .with_context(|| format!("No se pudo escribir {}", readme_path.display()))?;
    }

    let policy_path = workspace_dir.join(".corvus-policy.toml");
    if spec.write_policy && !policy_path.exists() {
        let serialized_policy = toml::to_string_pretty(&ProjectPolicy::default())
            .context("Error serializando la política por defecto del workspace")?;
        let policy_content =
            format!("# Política Zero-Trust del proyecto Corvus\n{serialized_policy}");
        fs::write(&policy_path, policy_content)
            .with_context(|| format!("No se pudo escribir {}", policy_path.display()))?;
    }

    if spec.init_git {
        initialize_git_repo(&workspace_dir)?;
    }

    Ok(workspace_dir)
}

fn validate_workspace_name(name: &str) -> Result<()> {
    if name.is_empty()
        || name.starts_with('.')
        || name == "."
        || name == ".."
        || name.contains('/')
        || name.contains('\\')
        || name.contains("..")
        || name.contains('\0')
    {
        bail!(
            "Nombre de workspace inválido `{name}`: no puede estar vacío, empezar por `.` ni contener `/`, `\\` o `..`."
        );
    }
    Ok(())
}

/// Construye un comando `git` endurecido frente a hooks, fsmonitor, drivers externos y config del sistema.
fn hardened_git_command(workspace_dir: &Path) -> Command {
    let mut cmd = Command::new("git");
    cmd.args([
        "-c",
        "core.hooksPath=/dev/null",
        "-c",
        "core.fsmonitor=false",
        "-c",
        "protocol.ext.allow=never",
        "-c",
        "diff.external=",
    ])
    .env("GIT_CONFIG_NOSYSTEM", "1")
    .current_dir(workspace_dir)
    .stdin(Stdio::null());
    cmd
}

fn initialize_git_repo(workspace_dir: &Path) -> Result<()> {
    run_git(workspace_dir, &["init"])?;
    ensure_local_git_identity(workspace_dir)?;

    let mut add_args = vec!["add", "README.md"];
    if workspace_dir.join(".corvus-policy.toml").is_file() {
        add_args.push(".corvus-policy.toml");
    }
    run_git(workspace_dir, &add_args)?;

    let has_staged = hardened_git_command(workspace_dir)
        .args(["diff", "--cached", "--quiet"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .context("Error comprobando cambios preparados en Git")?;

    if !has_staged.success() {
        run_git(
            workspace_dir,
            &[
                "commit",
                "--no-verify",
                "-m",
                "chore: inicializar workspace corvus",
            ],
        )?;
    }

    Ok(())
}

fn ensure_local_git_identity(workspace_dir: &Path) -> Result<()> {
    if !has_git_config_key(workspace_dir, "user.name") {
        run_git(
            workspace_dir,
            &["config", "--local", "user.name", "Corvus ADE"],
        )?;
    }
    if !has_git_config_key(workspace_dir, "user.email") {
        run_git(
            workspace_dir,
            &["config", "--local", "user.email", "corvus@local"],
        )?;
    }
    Ok(())
}

fn has_git_config_key(workspace_dir: &Path, key: &str) -> bool {
    hardened_git_command(workspace_dir)
        .args(["config", key])
        .output()
        .is_ok_and(|out| {
            out.status.success() && !String::from_utf8_lossy(&out.stdout).trim().is_empty()
        })
}

fn run_git(workspace_dir: &Path, args: &[&str]) -> Result<()> {
    let output = hardened_git_command(workspace_dir)
        .args(args)
        .output()
        .with_context(|| format!("Error ejecutando `git {}`", args.join(" ")))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!(
            "`git {}` falló (código {:?}): {}",
            args.join(" "),
            output.status.code(),
            stderr.trim()
        );
    }

    Ok(())
}

/// Abre un selector nativo de archivo (`zenity` o `kdialog`) en Linux.
pub fn pick_file_native(initial_dir: Option<&Path>) -> Result<Option<PathBuf>> {
    run_native_dialog(NativeDialogKind::OpenFile, initial_dir)
}

/// Abre un selector nativo de carpeta (`zenity` o `kdialog`) en Linux.
pub fn pick_folder_native(initial_dir: Option<&Path>) -> Result<Option<PathBuf>> {
    run_native_dialog(NativeDialogKind::OpenFolder, initial_dir)
}

/// Abre un diálogo nativo para guardar archivo (`zenity` o `kdialog`) en Linux.
pub fn save_file_native(
    initial_dir: Option<&Path>,
    default_name: Option<&str>,
) -> Result<Option<PathBuf>> {
    run_native_dialog(
        NativeDialogKind::SaveFile {
            default_name: default_name.map(str::to_string),
        },
        initial_dir,
    )
}

enum NativeDialogKind {
    OpenFile,
    OpenFolder,
    SaveFile { default_name: Option<String> },
}

fn run_native_dialog(
    kind: NativeDialogKind,
    initial_dir: Option<&Path>,
) -> Result<Option<PathBuf>> {
    if let Some(zenity) = find_binary(&["zenity"], "") {
        return run_zenity_dialog(&zenity, &kind, initial_dir);
    }
    if let Some(kdialog) = find_binary(&["kdialog"], "") {
        return run_kdialog(&kdialog, &kind, initial_dir);
    }

    bail!(
        "No se encontró un selector nativo de archivos (`zenity` ni `kdialog`). \
         Instala `zenity` o escribe la ruta manualmente."
    )
}

fn run_zenity_dialog(
    zenity: &str,
    kind: &NativeDialogKind,
    initial_dir: Option<&Path>,
) -> Result<Option<PathBuf>> {
    let mut cmd = Command::new(zenity);
    cmd.arg("--file-selection");

    match kind {
        NativeDialogKind::OpenFile => {
            if let Some(hint) = zenity_filename_hint(initial_dir, None) {
                cmd.arg(format!("--filename={hint}"));
            }
        }
        NativeDialogKind::OpenFolder => {
            cmd.arg("--directory");
            if let Some(hint) = zenity_filename_hint(initial_dir, None) {
                cmd.arg(format!("--filename={hint}"));
            }
        }
        NativeDialogKind::SaveFile { default_name } => {
            cmd.args(["--save", "--confirm-overwrite"]);
            if let Some(hint) = zenity_filename_hint(initial_dir, default_name.as_deref()) {
                cmd.arg(format!("--filename={hint}"));
            }
        }
    }

    collect_dialog_output(cmd, "zenity")
}

fn run_kdialog(
    kdialog: &str,
    kind: &NativeDialogKind,
    initial_dir: Option<&Path>,
) -> Result<Option<PathBuf>> {
    let mut cmd = Command::new(kdialog);
    let start_dir = initial_dir
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|| ".".to_string());

    match kind {
        NativeDialogKind::OpenFile => {
            cmd.args(["--getopenfilename", &start_dir]);
        }
        NativeDialogKind::OpenFolder => {
            cmd.args(["--getexistingdirectory", &start_dir]);
        }
        NativeDialogKind::SaveFile { default_name } => {
            let start_path = match (initial_dir, default_name.as_deref()) {
                (Some(dir), Some(name)) => dir.join(name).to_string_lossy().into_owned(),
                (None, Some(name)) => name.to_string(),
                _ => start_dir,
            };
            cmd.args(["--getsavefilename", &start_path]);
        }
    }

    collect_dialog_output(cmd, "kdialog")
}

fn zenity_filename_hint(initial_dir: Option<&Path>, default_name: Option<&str>) -> Option<String> {
    match (initial_dir, default_name) {
        (Some(dir), Some(name)) => Some(dir.join(name).to_string_lossy().into_owned()),
        (Some(dir), None) => {
            let mut text = dir.to_string_lossy().into_owned();
            if !text.ends_with('/') {
                text.push('/');
            }
            Some(text)
        }
        (None, Some(name)) => Some(name.to_string()),
        (None, None) => None,
    }
}

fn collect_dialog_output(mut cmd: Command, tool_name: &str) -> Result<Option<PathBuf>> {
    let output = cmd
        .stdin(Stdio::null())
        .output()
        .with_context(|| format!("Error al abrir el diálogo nativo con `{tool_name}`"))?;

    if output.status.success() {
        let selected = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if selected.is_empty() {
            return Ok(None);
        }
        return Ok(Some(PathBuf::from(selected)));
    }

    // `zenity` y `kdialog` devuelven código 1 (o 5 en timeout de zenity) al cancelar.
    if matches!(output.status.code(), Some(1 | 5)) {
        return Ok(None);
    }

    let stderr = String::from_utf8_lossy(&output.stderr);
    bail!(
        "`{tool_name}` finalizó con error (código {:?}): {}",
        output.status.code(),
        stderr.trim()
    )
}

/// Lenguaje detectado para el resaltado sintáctico del editor embebido.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum EditorLanguage {
    /// Código fuente Rust (`.rs`).
    Rust,
    /// Configuración TOML (`.toml`).
    Toml,
    /// Documentos JSON / JSONC (`.json`, `.jsonc`).
    Json,
    /// Documentos Markdown (`.md`, `.markdown`).
    Markdown,
    /// Texto plano sin resaltado específico.
    #[default]
    Plain,
}

impl EditorLanguage {
    /// Detecta el lenguaje a partir de la extensión de `path`.
    #[must_use]
    pub fn from_path(path: &Path) -> Self {
        let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
            return Self::Plain;
        };

        match ext.to_ascii_lowercase().as_str() {
            "rs" => Self::Rust,
            "toml" => Self::Toml,
            "json" | "jsonc" => Self::Json,
            "md" | "markdown" => Self::Markdown,
            _ => Self::Plain,
        }
    }

    /// Etiqueta legible del lenguaje para mostrar en la barra de estado del editor.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Rust => "Rust",
            Self::Toml => "TOML",
            Self::Json => "JSON",
            Self::Markdown => "Markdown",
            Self::Plain => "Texto",
        }
    }
}

/// Resalta código fuente en Rust puro generando un [`LayoutJob`] compatible con `egui::TextEdit`.
#[must_use]
pub fn highlight_code(
    text: &str,
    lang: EditorLanguage,
    font_id: FontId,
    palette: &ThemePalette,
) -> LayoutJob {
    let mut builder = HighlightBuilder::new(text, font_id);

    match lang {
        EditorLanguage::Plain => builder.push_range(0, text.len(), palette.text_primary),
        EditorLanguage::Rust => highlight_rust(text, palette, &mut builder),
        EditorLanguage::Toml => highlight_toml(text, palette, &mut builder),
        EditorLanguage::Json => highlight_json(text, palette, &mut builder),
        EditorLanguage::Markdown => highlight_markdown(text, palette, &mut builder),
    }

    builder.finish()
}

struct HighlightBuilder<'a> {
    source: &'a str,
    font_id: FontId,
    job: LayoutJob,
    pending_color: Option<Color32>,
    pending_start: usize,
    pending_end: usize,
}

impl<'a> HighlightBuilder<'a> {
    fn new(source: &'a str, font_id: FontId) -> Self {
        Self {
            source,
            font_id,
            job: LayoutJob::default(),
            pending_color: None,
            pending_start: 0,
            pending_end: 0,
        }
    }

    fn push_range(&mut self, start: usize, end: usize, color: Color32) {
        if start >= end {
            return;
        }

        if self.pending_color == Some(color) && self.pending_end == start {
            self.pending_end = end;
            return;
        }

        self.flush();
        self.pending_color = Some(color);
        self.pending_start = start;
        self.pending_end = end;
    }

    fn flush(&mut self) {
        if let Some(color) = self.pending_color.take()
            && self.pending_start < self.pending_end
        {
            self.job.append(
                &self.source[self.pending_start..self.pending_end],
                0.0,
                TextFormat {
                    font_id: self.font_id.clone(),
                    color,
                    ..Default::default()
                },
            );
        }
    }

    fn finish(mut self) -> LayoutJob {
        self.flush();
        self.job
    }
}

fn highlight_rust(text: &str, palette: &ThemePalette, out: &mut HighlightBuilder<'_>) {
    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut i = 0;

    while i < len {
        if bytes[i] == b'/' && i + 1 < len && bytes[i + 1] == b'/' {
            let end = scan_to_line_end(bytes, i + 2);
            out.push_range(i, end, palette.text_muted);
            i = end;
            continue;
        }

        if bytes[i] == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
            let end = scan_rust_block_comment(bytes, i + 2);
            out.push_range(i, end, palette.text_muted);
            i = end;
            continue;
        }

        if let Some(end) = try_scan_rust_raw_string(bytes, i) {
            out.push_range(i, end, palette.success);
            i = end;
            continue;
        }

        if bytes[i] == b'"' {
            let end = scan_quoted_string(text, i, b'"', true);
            out.push_range(i, end, palette.success);
            i = end;
            continue;
        }

        if bytes[i] == b'\''
            && let Some(end) = try_scan_char_literal(text, i)
        {
            out.push_range(i, end, palette.success);
            i = end;
            continue;
        }

        if bytes[i].is_ascii_digit() {
            let end = scan_number(bytes, i);
            out.push_range(i, end, palette.warning);
            i = end;
            continue;
        }

        if is_ident_start(bytes[i]) {
            let end = scan_ident(bytes, i);
            let word = &text[i..end];
            if end < len && bytes[end] == b'!' {
                out.push_range(i, end + 1, palette.magenta);
                i = end + 1;
            } else if is_rust_control_keyword(word) {
                out.push_range(i, end, palette.magenta);
                i = end;
            } else if is_rust_decl_keyword(word) {
                out.push_range(i, end, palette.accent);
                i = end;
            } else {
                out.push_range(i, end, palette.text_primary);
                i = end;
            }
            continue;
        }

        let step = next_char_len(text, i);
        out.push_range(i, i + step, palette.text_primary);
        i += step;
    }
}

fn highlight_toml(text: &str, palette: &ThemePalette, out: &mut HighlightBuilder<'_>) {
    let mut offset = 0;

    for segment in text.split_inclusive('\n') {
        let line_len = segment.len();
        let trimmed_start_rel = segment.len() - segment.trim_start().len();
        let trimmed = segment.trim();

        if trimmed.starts_with('#') {
            out.push_range(offset, offset + line_len, palette.text_muted);
            offset += line_len;
            continue;
        }

        if trimmed.starts_with('[') {
            highlight_toml_section_line(segment, offset, trimmed_start_rel, palette, out);
            offset += line_len;
            continue;
        }

        highlight_toml_kv_line(segment, offset, palette, out);
        offset += line_len;
    }
}

fn highlight_toml_section_line(
    segment: &str,
    base: usize,
    start_rel: usize,
    palette: &ThemePalette,
    out: &mut HighlightBuilder<'_>,
) {
    out.push_range(base, base + start_rel, palette.text_primary);
    let bytes = segment.as_bytes();
    let mut i = start_rel;
    while i < bytes.len() {
        if bytes[i] == b'#' {
            out.push_range(base + i, base + bytes.len(), palette.text_muted);
            return;
        }
        if bytes[i] == b'\n' || bytes[i] == b'\r' {
            out.push_range(base + i, base + bytes.len(), palette.text_primary);
            return;
        }
        let step = next_char_len(segment, i);
        out.push_range(base + i, base + i + step, palette.accent);
        i += step;
    }
}

fn highlight_toml_kv_line(
    segment: &str,
    base: usize,
    palette: &ThemePalette,
    out: &mut HighlightBuilder<'_>,
) {
    let bytes = segment.as_bytes();
    let eq_pos = find_unquoted_byte(segment, b'=');
    let mut i = 0;

    if let Some(eq) = eq_pos {
        while i < eq {
            if bytes[i] == b'"' || bytes[i] == b'\'' {
                let end = scan_quoted_string(segment, i, bytes[i], bytes[i] == b'"');
                out.push_range(base + i, base + end, palette.success);
                i = end;
            } else if bytes[i].is_ascii_whitespace() || bytes[i] == b'.' {
                out.push_range(base + i, base + i + 1, palette.text_primary);
                i += 1;
            } else {
                let step = next_char_len(segment, i);
                out.push_range(base + i, base + i + step, palette.accent);
                i += step;
            }
        }
        out.push_range(base + eq, base + eq + 1, palette.text_primary);
        i = eq + 1;
    }

    while i < bytes.len() {
        if bytes[i] == b'#' {
            out.push_range(base + i, base + bytes.len(), palette.text_muted);
            return;
        }
        if bytes[i] == b'"' || bytes[i] == b'\'' {
            let end = scan_quoted_string(segment, i, bytes[i], bytes[i] == b'"');
            out.push_range(base + i, base + end, palette.success);
            i = end;
            continue;
        }
        if bytes[i].is_ascii_digit()
            || ((bytes[i] == b'-' || bytes[i] == b'+')
                && i + 1 < bytes.len()
                && bytes[i + 1].is_ascii_digit())
        {
            let end = scan_signed_number(bytes, i);
            out.push_range(base + i, base + end, palette.warning);
            i = end;
            continue;
        }
        if is_ident_start(bytes[i]) {
            let end = scan_ident(bytes, i);
            let word = &segment[i..end];
            let color = if word == "true" || word == "false" {
                palette.magenta
            } else {
                palette.text_primary
            };
            out.push_range(base + i, base + end, color);
            i = end;
            continue;
        }

        let step = next_char_len(segment, i);
        out.push_range(base + i, base + i + step, palette.text_primary);
        i += step;
    }
}

fn highlight_json(text: &str, palette: &ThemePalette, out: &mut HighlightBuilder<'_>) {
    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut i = 0;

    while i < len {
        if bytes[i] == b'/' && i + 1 < len && bytes[i + 1] == b'/' {
            let end = scan_to_line_end(bytes, i + 2);
            out.push_range(i, end, palette.text_muted);
            i = end;
            continue;
        }

        if bytes[i] == b'"' {
            let end = scan_quoted_string(text, i, b'"', true);
            let is_key = lookahead_is_colon(bytes, end);
            let color = if is_key {
                palette.accent
            } else {
                palette.success
            };
            out.push_range(i, end, color);
            i = end;
            continue;
        }

        if bytes[i].is_ascii_digit()
            || (bytes[i] == b'-' && i + 1 < len && bytes[i + 1].is_ascii_digit())
        {
            let end = scan_signed_number(bytes, i);
            out.push_range(i, end, palette.warning);
            i = end;
            continue;
        }

        if is_ident_start(bytes[i]) {
            let end = scan_ident(bytes, i);
            let word = &text[i..end];
            let color = if matches!(word, "true" | "false" | "null") {
                palette.magenta
            } else {
                palette.text_primary
            };
            out.push_range(i, end, color);
            i = end;
            continue;
        }

        let step = next_char_len(text, i);
        out.push_range(i, i + step, palette.text_primary);
        i += step;
    }
}

fn highlight_markdown(text: &str, palette: &ThemePalette, out: &mut HighlightBuilder<'_>) {
    let mut offset = 0;
    let mut in_fence = false;

    for segment in text.split_inclusive('\n') {
        let len = segment.len();
        let trimmed = segment.trim_start();

        if trimmed.starts_with("```") {
            in_fence = !in_fence;
            out.push_range(offset, offset + len, palette.text_muted);
            offset += len;
            continue;
        }

        if in_fence || trimmed.starts_with('>') {
            out.push_range(offset, offset + len, palette.text_muted);
            offset += len;
            continue;
        }

        if trimmed.starts_with('#') {
            out.push_range(offset, offset + len, palette.accent);
            offset += len;
            continue;
        }

        highlight_markdown_inline(segment, offset, palette, out);
        offset += len;
    }
}

fn highlight_markdown_inline(
    segment: &str,
    base: usize,
    palette: &ThemePalette,
    out: &mut HighlightBuilder<'_>,
) {
    let bytes = segment.as_bytes();
    let len = bytes.len();
    let mut i = 0;

    while i < len {
        if bytes[i] == b'`' {
            let mut end = i + 1;
            while end < len && bytes[end] != b'`' && bytes[end] != b'\n' {
                end += next_char_len(segment, end);
            }
            if end < len && bytes[end] == b'`' {
                end += 1;
            }
            out.push_range(base + i, base + end, palette.success);
            i = end;
            continue;
        }

        if bytes[i] == b'*'
            && i + 1 < len
            && bytes[i + 1] == b'*'
            && let Some(close_rel) = segment[i + 2..].find("**")
        {
            let end = i + 2 + close_rel + 2;
            out.push_range(base + i, base + end, palette.magenta);
            i = end;
            continue;
        }

        let step = next_char_len(segment, i);
        out.push_range(base + i, base + i + step, palette.text_primary);
        i += step;
    }
}

fn next_char_len(text: &str, byte_idx: usize) -> usize {
    if text.as_bytes()[byte_idx] < 0x80 {
        1
    } else {
        text[byte_idx..].chars().next().map_or(1, char::len_utf8)
    }
}

fn scan_to_line_end(bytes: &[u8], mut i: usize) -> usize {
    while i < bytes.len() && bytes[i] != b'\n' {
        i += 1;
    }
    i
}

fn scan_rust_block_comment(bytes: &[u8], mut i: usize) -> usize {
    let mut depth = 1usize;
    while i < bytes.len() && depth > 0 {
        if bytes[i] == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
            depth += 1;
            i += 2;
        } else if bytes[i] == b'*' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
            depth -= 1;
            i += 2;
        } else {
            i += 1;
        }
    }
    i
}

fn scan_quoted_string(text: &str, start: usize, quote: u8, handle_escapes: bool) -> usize {
    let bytes = text.as_bytes();
    let mut i = start + 1;
    while i < bytes.len() {
        if handle_escapes && bytes[i] == b'\\' {
            i += 1;
            if i < bytes.len() {
                i += next_char_len(text, i);
            }
            continue;
        }
        if bytes[i] == quote {
            return i + 1;
        }
        if bytes[i] == b'\n' {
            return i;
        }
        i += next_char_len(text, i);
    }
    bytes.len()
}

fn try_scan_rust_raw_string(bytes: &[u8], start: usize) -> Option<usize> {
    if bytes[start] != b'r' {
        return None;
    }
    let mut i = start + 1;
    let mut hashes = 0usize;
    while i < bytes.len() && bytes[i] == b'#' {
        hashes += 1;
        i += 1;
    }
    if i >= bytes.len() || bytes[i] != b'"' {
        return None;
    }
    i += 1;

    while i < bytes.len() {
        if bytes[i] == b'"' {
            let mut matched = 0usize;
            while matched < hashes
                && i + 1 + matched < bytes.len()
                && bytes[i + 1 + matched] == b'#'
            {
                matched += 1;
            }
            if matched == hashes {
                return Some(i + 1 + hashes);
            }
        }
        i += 1;
    }
    Some(bytes.len())
}

fn try_scan_char_literal(text: &str, start: usize) -> Option<usize> {
    let after = &text[start + 1..];
    let mut chars = after.char_indices();
    let (_, first) = chars.next()?;
    if first == '\n' || first == '\'' {
        return None;
    }
    if first == '\\' {
        let (_, _escaped) = chars.next()?;
        let (close_idx, close) = chars.next()?;
        return (close == '\'').then_some(start + 1 + close_idx + 1);
    }
    let (close_idx, close) = chars.next()?;
    (close == '\'').then_some(start + 1 + close_idx + 1)
}

fn scan_number(bytes: &[u8], start: usize) -> usize {
    let mut i = start;
    while i < bytes.len()
        && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_' || bytes[i] == b'.')
    {
        i += 1;
    }
    i
}

fn scan_signed_number(bytes: &[u8], start: usize) -> usize {
    let mut i = start;
    if i < bytes.len() && (bytes[i] == b'-' || bytes[i] == b'+') {
        i += 1;
    }
    while i < bytes.len()
        && (bytes[i].is_ascii_alphanumeric()
            || bytes[i] == b'_'
            || bytes[i] == b'.'
            || ((bytes[i] == b'+' || bytes[i] == b'-')
                && i > start
                && matches!(bytes[i - 1], b'e' | b'E')))
    {
        i += 1;
    }
    i
}

fn is_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_'
}

fn scan_ident(bytes: &[u8], start: usize) -> usize {
    let mut i = start + 1;
    while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
        i += 1;
    }
    i
}

fn find_unquoted_byte(text: &str, target: u8) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'"' || bytes[i] == b'\'' {
            i = scan_quoted_string(text, i, bytes[i], bytes[i] == b'"');
            continue;
        }
        if bytes[i] == b'#' {
            return None;
        }
        if bytes[i] == target {
            return Some(i);
        }
        i += next_char_len(text, i);
    }
    None
}

fn lookahead_is_colon(bytes: &[u8], mut i: usize) -> bool {
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    i < bytes.len() && bytes[i] == b':'
}

fn is_rust_control_keyword(word: &str) -> bool {
    matches!(
        word,
        "if" | "else"
            | "match"
            | "for"
            | "while"
            | "loop"
            | "break"
            | "continue"
            | "return"
            | "async"
            | "await"
            | "in"
            | "as"
    )
}

fn is_rust_decl_keyword(word: &str) -> bool {
    matches!(
        word,
        "fn" | "let"
            | "mut"
            | "const"
            | "static"
            | "pub"
            | "struct"
            | "enum"
            | "impl"
            | "trait"
            | "type"
            | "where"
            | "use"
            | "mod"
            | "crate"
            | "super"
            | "self"
            | "Self"
            | "move"
            | "ref"
            | "unsafe"
            | "dyn"
            | "true"
            | "false"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::voice::WhisperBackend;

    fn test_palette() -> ThemePalette {
        ThemePalette {
            bg_canvas: Color32::from_rgb(16, 18, 24),
            bg_sidebar: Color32::from_rgb(20, 23, 30),
            bg_card: Color32::from_rgb(26, 30, 38),
            bg_elevated: Color32::from_rgb(34, 38, 48),
            bg_input: Color32::from_rgb(18, 20, 26),
            border: Color32::from_rgb(56, 62, 76),
            border_subtle: Color32::from_rgb(40, 44, 54),
            text_primary: Color32::from_rgb(230, 234, 240),
            text_secondary: Color32::from_rgb(175, 182, 195),
            text_muted: Color32::from_rgb(120, 128, 142),
            accent: Color32::from_rgb(70, 210, 230),
            accent_soft: Color32::from_rgb(35, 75, 90),
            success: Color32::from_rgb(100, 215, 140),
            warning: Color32::from_rgb(245, 190, 65),
            danger: Color32::from_rgb(235, 95, 105),
            magenta: Color32::from_rgb(205, 130, 235),
            user_bubble: Color32::from_rgb(32, 46, 64),
            assistant_bubble: Color32::from_rgb(26, 30, 38),
        }
    }

    #[test]
    fn settings_toml_roundtrip_preserves_values() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let cfg_path = tmp.path().join("nested").join("desktop.toml");

        let mut settings = DesktopSettings {
            default_model: "qwen2.5-coder:32b".to_string(),
            auto_start_daemon: false,
            last_workspace: Some(tmp.path().join("mi-proyecto")),
            show_sidebar: false,
            show_inspector: true,
            ..DesktopSettings::default()
        };
        settings.voice.whisper_backend = WhisperBackend::OpenAiWhisper;
        settings.voice.whisper_language = "en".to_string();
        settings.voice.auto_send_after_stt = true;
        settings.voice.piper_speaker = Some(3);
        settings.voice.piper_length_scale = 1.15;

        save_settings_to(&cfg_path, &settings).expect("guardar settings");
        let loaded = load_settings_from(&cfg_path);
        assert_eq!(loaded, settings);

        let fallback = load_settings_from(&tmp.path().join("no-existe.toml"));
        assert_eq!(fallback, DesktopSettings::default());
    }

    #[test]
    fn invalid_toml_is_backed_up_and_defaults_are_used() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("desktop.toml");
        fs::write(&path, "[appearance]\nui_font_size = \"grande\"\n").expect("write invalid");

        let settings = load_settings_from(&path);
        assert_eq!(settings.appearance.ui_font_size, 14.5);
        assert!(
            tmp.path().join("desktop.toml.invalid").is_file(),
            "la configuración inválida debe respaldarse para poder recuperarla"
        );
    }

    #[test]
    fn save_settings_is_atomic_and_leaves_no_temp_file() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("desktop.toml");
        let mut settings = DesktopSettings::default();
        settings.appearance.ui_font_size = 18.0;

        save_settings_to(&path, &settings).expect("save");
        assert!(path.is_file());
        assert!(
            !tmp.path().join("desktop.toml.tmp").exists(),
            "el temporal debe desaparecer tras el rename atómico"
        );
        let reloaded = load_settings_from(&path);
        assert_eq!(reloaded.appearance.ui_font_size, 18.0);
    }

    #[test]
    fn scan_directory_tree_skips_git_and_target_and_orders_dirs_first() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path();

        fs::create_dir_all(root.join(".git")).expect(".git");
        fs::write(root.join(".git/HEAD"), "ref: refs/heads/main\n").expect("HEAD");
        fs::create_dir_all(root.join("target/debug")).expect("target");
        fs::create_dir_all(root.join("node_modules/pkg")).expect("node_modules");
        fs::create_dir_all(root.join(".corvus-worktrees/wt1")).expect("worktrees");
        fs::create_dir_all(root.join(".hidden_dir")).expect("hidden");
        fs::write(root.join(".env"), "SECRET=1").expect(".env");
        fs::write(root.join(".corvus-policy.toml"), "").expect("policy");

        fs::create_dir_all(root.join("src")).expect("src");
        fs::write(root.join("src/main.rs"), "fn main() {}\n").expect("main.rs");
        fs::create_dir_all(root.join("docs")).expect("docs");
        fs::write(root.join("docs/guide.md"), "# Guía\n").expect("guide.md");
        fs::write(root.join("Cargo.toml"), "[package]\n").expect("Cargo.toml");
        fs::write(root.join("zeta.txt"), "z").expect("zeta");

        let mut expanded = HashSet::new();
        expanded.insert(root.join("src"));

        let entries = scan_directory_tree(root, &expanded, 50).expect("scan tree");
        let summary: Vec<(&str, bool, usize)> = entries
            .iter()
            .map(|e| (e.name.as_str(), e.is_dir, e.depth))
            .collect();

        assert_eq!(
            summary,
            vec![
                ("docs", true, 0),
                ("src", true, 0),
                ("main.rs", false, 1),
                (".corvus-policy.toml", false, 0),
                ("Cargo.toml", false, 0),
                ("zeta.txt", false, 0),
            ]
        );
    }

    #[test]
    fn create_workspace_rejects_traversal_and_writes_valid_policy() {
        let tmp = tempfile::tempdir().expect("tempdir");

        for invalid in [
            "",
            "   ",
            ".",
            "..",
            ".ssh",
            " .ssh",
            ".git",
            ".hidden",
            "a/b",
            "a\\b",
            "../escape",
            "foo..bar",
        ] {
            assert!(validate_workspace_name(invalid.trim()).is_err());
            let err = create_workspace(&NewWorkspaceSpec {
                parent_dir: tmp.path().to_path_buf(),
                name: invalid.to_string(),
                init_git: false,
                write_policy: true,
            })
            .expect_err("debe rechazar nombre inválido");
            assert!(!err.to_string().is_empty());
        }

        let created = create_workspace(&NewWorkspaceSpec {
            parent_dir: tmp.path().to_path_buf(),
            name: "corvus-demo".to_string(),
            init_git: true,
            write_policy: true,
        })
        .expect("crear workspace válido");

        assert!(created.is_dir());
        assert!(created.join("README.md").is_file());
        assert!(created.join(".git").is_dir());

        let policy_raw =
            fs::read_to_string(created.join(".corvus-policy.toml")).expect("leer policy");
        let parsed = ProjectPolicy::from_toml_str(&policy_raw).expect("policy válida");
        assert_eq!(parsed, ProjectPolicy::default());
    }

    #[test]
    fn highlight_code_produces_colored_sections() {
        let palette = test_palette();
        let font = FontId::monospace(13.0);

        let rust_src = "// comentario\nfn saludar() {\n    let count = 42;\n    println!(\"hola\");\n    return;\n}\n";
        let rust_job = highlight_code(rust_src, EditorLanguage::Rust, font.clone(), &palette);
        assert_eq!(rust_job.text, rust_src);
        assert!(
            rust_job
                .sections
                .iter()
                .any(|s| s.format.color == palette.text_muted)
        );
        assert!(
            rust_job
                .sections
                .iter()
                .any(|s| s.format.color == palette.accent)
        );
        assert!(
            rust_job
                .sections
                .iter()
                .any(|s| s.format.color == palette.magenta)
        );
        assert!(
            rust_job
                .sections
                .iter()
                .any(|s| s.format.color == palette.warning)
        );
        assert!(
            rust_job
                .sections
                .iter()
                .any(|s| s.format.color == palette.success)
        );

        let md_src = "# Encabezado\nTexto con `inline` y **negrita**.\n";
        let md_job = highlight_code(md_src, EditorLanguage::Markdown, font.clone(), &palette);
        assert_eq!(md_job.text, md_src);
        assert!(
            md_job
                .sections
                .iter()
                .any(|s| s.format.color == palette.accent)
        );
        assert!(
            md_job
                .sections
                .iter()
                .any(|s| s.format.color == palette.success)
        );
        assert!(
            md_job
                .sections
                .iter()
                .any(|s| s.format.color == palette.magenta)
        );

        let toml_src = "# comentario\n[sandbox]\nretries = 3\nenabled = true\nname = \"corvus\"\n";
        let toml_job = highlight_code(toml_src, EditorLanguage::Toml, font.clone(), &palette);
        assert_eq!(toml_job.text, toml_src);
        assert!(
            toml_job
                .sections
                .iter()
                .any(|s| s.format.color == palette.text_muted)
        );
        assert!(
            toml_job
                .sections
                .iter()
                .any(|s| s.format.color == palette.accent)
        );
        assert!(
            toml_job
                .sections
                .iter()
                .any(|s| s.format.color == palette.warning)
        );
        assert!(
            toml_job
                .sections
                .iter()
                .any(|s| s.format.color == palette.magenta)
        );
        assert!(
            toml_job
                .sections
                .iter()
                .any(|s| s.format.color == palette.success)
        );

        let json_src = "{\"clave\": \"valor\", \"count\": 7, \"ok\": false}";
        let json_job = highlight_code(json_src, EditorLanguage::Json, font, &palette);
        assert_eq!(json_job.text, json_src);
        assert!(
            json_job
                .sections
                .iter()
                .any(|s| s.format.color == palette.accent)
        );
        assert!(
            json_job
                .sections
                .iter()
                .any(|s| s.format.color == palette.success)
        );
        assert!(
            json_job
                .sections
                .iter()
                .any(|s| s.format.color == palette.warning)
        );
        assert!(
            json_job
                .sections
                .iter()
                .any(|s| s.format.color == palette.magenta)
        );

        assert_eq!(
            EditorLanguage::from_path(Path::new("lib.rs")),
            EditorLanguage::Rust
        );
        assert_eq!(
            EditorLanguage::from_path(Path::new("Cargo.toml")),
            EditorLanguage::Toml
        );
        assert_eq!(
            EditorLanguage::from_path(Path::new("data.json")),
            EditorLanguage::Json
        );
        assert_eq!(
            EditorLanguage::from_path(Path::new("README.md")),
            EditorLanguage::Markdown
        );
        assert_eq!(
            EditorLanguage::from_path(Path::new("notes.txt")),
            EditorLanguage::Plain
        );
    }
}
