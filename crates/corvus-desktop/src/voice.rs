//! Soporte local de voz (STT con Whisper y TTS con Piper) sin bloquear la interfaz `egui`.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

const WHISPER_CPP_CANDIDATES: &[&str] = &["whisper-cli", "main", "whisper"];
const OPENAI_WHISPER_CANDIDATES: &[&str] = &["whisper", "whisper-cli", "main"];
const PIPER_CANDIDATES: &[&str] = &["piper", "piper-tts"];
const RECORDER_CANDIDATES: &[&str] = &["pw-record", "arecord"];
const PLAYER_CANDIDATES: &[&str] = &["pw-play", "aplay"];

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Tiempo máximo que puede tardar un backend STT antes de matarlo.
const STT_TIMEOUT: Duration = Duration::from_secs(180);

/// Ejecuta un comando capturando su salida con un límite de tiempo; si expira, mata el proceso.
fn output_with_timeout(
    mut cmd: Command,
    label: &str,
    timeout: Duration,
) -> Result<std::process::Output> {
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("Error ejecutando {label}"))?;

    let deadline = std::time::Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) => {}
            Err(err) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(anyhow::anyhow!("Error esperando a {label}: {err}"));
            }
        }
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            bail!(
                "{label} no terminó en {}s y fue terminado. Revisa el binario configurado en Ajustes de Voz.",
                timeout.as_secs()
            );
        }
        std::thread::sleep(Duration::from_millis(50));
    }

    child
        .wait_with_output()
        .with_context(|| format!("Error leyendo la salida de {label}"))
}

/// Backend local de reconocimiento de voz (Speech-to-Text).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum WhisperBackend {
    /// Binario nativo de `whisper.cpp` (`whisper-cli` / `main`).
    #[default]
    WhisperCpp,
    /// CLI oficial de OpenAI Whisper (`whisper`).
    OpenAiWhisper,
    /// Plantilla de comando personalizada ejecutada mediante `sh -c` usando `{wav}`.
    CustomCommand,
}

impl WhisperBackend {
    /// Lista ordenada de backends disponibles para mostrar en selectores de UI.
    pub const ALL: [Self; 3] = [Self::WhisperCpp, Self::OpenAiWhisper, Self::CustomCommand];

    /// Etiqueta legible para la interfaz de escritorio.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::WhisperCpp => "whisper.cpp",
            Self::OpenAiWhisper => "OpenAI Whisper CLI",
            Self::CustomCommand => "Comando personalizado",
        }
    }
}

/// Preferencias persistibles para grabación, transcripción STT y síntesis TTS local.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct VoiceSettings {
    /// Backend seleccionado para transcribir audio a texto.
    pub whisper_backend: WhisperBackend,
    /// Ruta o nombre explícito del binario Whisper (vacío = autodetección).
    pub whisper_bin: String,
    /// Ruta al modelo Whisper (archivo `.bin`/`.gguf` para `whisper.cpp` o nombre/ruta para OpenAI Whisper).
    pub whisper_model: String,
    /// Código ISO del idioma esperado en la transcripción (p. ej. `"es"`).
    pub whisper_language: String,
    /// Plantilla de comando personalizado para STT usando el marcador `{wav}`.
    pub whisper_custom_cmd: String,
    /// Envía automáticamente el prompt tras completar la transcripción de voz.
    pub auto_send_after_stt: bool,
    /// Ruta o nombre explícito del binario Piper (vacío = autodetección).
    pub piper_bin: String,
    /// Ruta al modelo de voz `.onnx` de Piper.
    pub piper_model: String,
    /// Identificador opcional de hablante para modelos multi-speaker de Piper.
    pub piper_speaker: Option<u32>,
    /// Factor de duración/velocidad del habla en Piper (`1.0` = velocidad normal).
    pub piper_length_scale: f32,
    /// Lee en voz alta automáticamente las respuestas nuevas del asistente.
    pub auto_speak_responses: bool,
    /// Ruta o nombre explícito del grabador de audio (vacío = autodetección `pw-record` / `arecord`).
    pub recorder_bin: String,
    /// Ruta o nombre explícito del reproductor de audio (vacío = autodetección `pw-play` / `aplay`).
    pub player_bin: String,
}

impl Default for VoiceSettings {
    fn default() -> Self {
        Self {
            whisper_backend: WhisperBackend::default(),
            whisper_bin: String::new(),
            whisper_model: String::new(),
            whisper_language: "es".to_string(),
            whisper_custom_cmd: String::new(),
            auto_send_after_stt: false,
            piper_bin: String::new(),
            piper_model: String::new(),
            piper_speaker: None,
            piper_length_scale: 1.0,
            auto_speak_responses: false,
            recorder_bin: String::new(),
            player_bin: String::new(),
        }
    }
}

/// Resultado de inspección del entorno local de audio, Whisper y Piper.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VoiceDiagnostics {
    /// Grabador detectado (`pw-record`, `arecord` o ruta explícita).
    pub recorder: Option<String>,
    /// Reproductor detectado (`pw-play`, `aplay` o ruta explícita).
    pub player: Option<String>,
    /// Binario STT detectado para el backend configurado.
    pub whisper_bin: Option<String>,
    /// Indica si el modelo STT o plantilla personalizada es utilizable.
    pub whisper_model_ok: bool,
    /// Binario Piper detectado.
    pub piper_bin: Option<String>,
    /// Indica si existe el archivo `.onnx` configurado para Piper.
    pub piper_model_ok: bool,
    /// Notas diagnósticas en español con los elementos faltantes o advertencias.
    pub notes: Vec<String>,
}

/// Proceso activo de grabación de micrófono hacia un archivo WAV temporal.
#[derive(Debug)]
pub struct ActiveRecording {
    child: Child,
    /// Ruta del archivo WAV que está siendo grabado.
    pub wav_path: PathBuf,
}

impl ActiveRecording {
    /// Inicia la captura de audio mono 16 kHz PCM16 usando `pw-record` o `arecord`.
    pub fn start_recording(settings: &VoiceSettings, wav_path: PathBuf) -> Result<Self> {
        let recorder = find_binary(RECORDER_CANDIDATES, &settings.recorder_bin).ok_or_else(|| {
            anyhow::anyhow!(
                "No se encontró grabador de audio local (`pw-record` o `arecord`). \
                 Instala PipeWire (`pipewire-utils`) o ALSA (`alsa-utils`), o configura la ruta manualmente."
            )
        })?;

        if let Some(parent) = wav_path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent).with_context(|| {
                format!(
                    "No se pudo crear el directorio para la grabación WAV {}",
                    parent.display()
                )
            })?;
        }

        let mut cmd = Command::new(&recorder);
        if binary_name_matches(&recorder, "pw-record") {
            cmd.args(["--format=s16", "--rate=16000", "--channels=1"])
                .arg(&wav_path);
        } else if binary_name_matches(&recorder, "arecord") {
            cmd.args(["-q", "-f", "S16_LE", "-r", "16000", "-c", "1"])
                .arg(&wav_path);
        } else {
            cmd.arg(&wav_path);
        }

        let child = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .with_context(|| format!("Error al iniciar el grabador de audio `{recorder}`"))?;

        Ok(Self { child, wav_path })
    }

    /// Detiene la grabación enviando `SIGINT` para cerrar limpiamente la cabecera WAV.
    pub fn stop(mut self) -> Result<PathBuf> {
        #[cfg(unix)]
        {
            let pid = self.child.id().to_string();
            let _ = Command::new("kill")
                .args(["-INT", &pid])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }

        let mut exited = false;
        for _ in 0..30 {
            if self
                .child
                .try_wait()
                .context("Error comprobando el estado del proceso de grabación")?
                .is_some()
            {
                exited = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }

        if !exited {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }

        if !self.wav_path.is_file() {
            bail!(
                "La grabación finalizó, pero no se generó el archivo WAV esperado en {}",
                self.wav_path.display()
            );
        }

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&self.wav_path, fs::Permissions::from_mode(0o600));
        }

        Ok(self.wav_path)
    }
}

/// Busca un binario ejecutable a partir de una ruta explícita o una lista de candidatos en `PATH`.
#[must_use]
pub fn find_binary(candidates: &[&str], explicit: &str) -> Option<String> {
    let trimmed = explicit.trim();
    if !trimmed.is_empty() {
        if trimmed.contains('/') {
            return Path::new(trimmed).is_file().then(|| trimmed.to_string());
        }
        return find_in_path(trimmed);
    }

    candidates.iter().find_map(|cand| find_in_path(cand))
}

fn find_in_path(name: &str) -> Option<String> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let full = dir.join(name);
        if is_executable_file(&full) {
            return Some(full.to_string_lossy().into_owned());
        }
    }
    None
}

fn is_executable_file(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::metadata(path)
            .map(|meta| meta.is_file() && (meta.permissions().mode() & 0o111 != 0))
            .unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        path.is_file()
    }
}

fn binary_name_matches(bin: &str, expected: &str) -> bool {
    bin.ends_with(expected)
        || Path::new(bin)
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name == expected)
}

/// Sondea los binarios y modelos locales necesarios para voz sin ejecutar ninguna inferencia.
#[must_use]
pub fn probe_voice_environment(settings: &VoiceSettings) -> VoiceDiagnostics {
    let mut notes = Vec::new();

    let recorder = find_binary(RECORDER_CANDIDATES, &settings.recorder_bin);
    if recorder.is_none() {
        notes.push(
            "Falta grabador de audio (`pw-record` o `arecord`) en PATH o ruta explícita."
                .to_string(),
        );
    }

    let player = find_binary(PLAYER_CANDIDATES, &settings.player_bin);
    if player.is_none() {
        notes.push(
            "Falta reproductor de audio (`pw-play` o `aplay`) en PATH o ruta explícita."
                .to_string(),
        );
    }

    let (whisper_bin, whisper_model_ok) = match settings.whisper_backend {
        WhisperBackend::WhisperCpp => {
            let bin = find_binary(WHISPER_CPP_CANDIDATES, &settings.whisper_bin);
            if bin.is_none() {
                notes.push(
                    "No se encontró el binario de whisper.cpp (`whisper-cli`, `main` o `whisper`)."
                        .to_string(),
                );
            }
            let model = settings.whisper_model.trim();
            let model_ok = !model.is_empty() && Path::new(model).is_file();
            if !model_ok {
                notes.push(
                    "Falta un modelo GGML válido para whisper.cpp (configura la ruta al archivo `.bin`/`.gguf`)."
                        .to_string(),
                );
            }
            (bin, model_ok)
        }
        WhisperBackend::OpenAiWhisper => {
            let bin = find_binary(OPENAI_WHISPER_CANDIDATES, &settings.whisper_bin);
            if bin.is_none() {
                notes.push("No se encontró el binario `whisper` (OpenAI Whisper CLI).".to_string());
            }
            let model = settings.whisper_model.trim();
            let model_ok = model.is_empty()
                || (!model.contains('/') && !model.contains('\\'))
                || Path::new(model).is_file();
            if !model_ok {
                notes.push(
                    "La ruta de modelo configurada para OpenAI Whisper no existe.".to_string(),
                );
            }
            (bin, model_ok)
        }
        WhisperBackend::CustomCommand => {
            let bin = if settings.whisper_bin.trim().is_empty() {
                find_binary(&["sh"], "")
            } else {
                find_binary(&[], &settings.whisper_bin)
            };
            let cmd = settings.whisper_custom_cmd.trim();
            let model_ok = !cmd.is_empty();
            if !model_ok {
                notes.push(
                    "Configura la plantilla de comando STT personalizado usando `{wav}`."
                        .to_string(),
                );
            } else if !cmd.contains("{wav}") {
                notes.push(
                    "La plantilla de comando STT personalizado no contiene `{wav}`.".to_string(),
                );
            }
            (bin, model_ok)
        }
    };

    let piper_bin = find_binary(PIPER_CANDIDATES, &settings.piper_bin);
    if piper_bin.is_none() {
        notes.push("No se encontró el binario de Piper (`piper` o `piper-tts`).".to_string());
    }

    let piper_model = settings.piper_model.trim();
    let piper_model_ok = !piper_model.is_empty() && Path::new(piper_model).is_file();
    if !piper_model_ok {
        notes.push("Falta el modelo `.onnx` de Piper para síntesis de voz local.".to_string());
    }

    VoiceDiagnostics {
        recorder,
        player,
        whisper_bin,
        whisper_model_ok,
        piper_bin,
        piper_model_ok,
        notes,
    }
}

/// Transcribe un archivo WAV local usando el backend Whisper configurado en `settings`.
pub fn transcribe_wav(wav_path: &Path, settings: &VoiceSettings) -> Result<String> {
    if !wav_path.is_file() {
        bail!(
            "No existe el archivo WAV a transcribir: {}",
            wav_path.display()
        );
    }

    let language = if settings.whisper_language.trim().is_empty() {
        "es"
    } else {
        settings.whisper_language.trim()
    };

    match settings.whisper_backend {
        WhisperBackend::WhisperCpp => {
            let bin = find_binary(WHISPER_CPP_CANDIDATES, &settings.whisper_bin).ok_or_else(|| {
                anyhow::anyhow!(
                    "No se encontró el binario de whisper.cpp (`whisper-cli`, `main` o `whisper`). \
                     Instálalo o indica su ruta en Ajustes de Voz."
                )
            })?;

            let model = settings.whisper_model.trim();
            if model.is_empty() || !Path::new(model).is_file() {
                bail!(
                    "Falta un modelo GGML válido para whisper.cpp. \
                     Descarga p. ej. `ggml-base.bin` y configura su ruta en Ajustes de Voz."
                );
            }

            let mut cmd = Command::new(&bin);
            cmd.args(["-m", model, "-l", language, "-nt", "-f"]).arg(wav_path);
            let output = output_with_timeout(cmd, "whisper.cpp", STT_TIMEOUT)?;

            if !output.status.success() {
                let stderr = String::from_utf8_lossy(&output.stderr);
                bail!(
                    "whisper.cpp falló (código {:?}): {}",
                    output.status.code(),
                    stderr.trim()
                );
            }

            Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
        }
        WhisperBackend::OpenAiWhisper => {
            let bin =
                find_binary(OPENAI_WHISPER_CANDIDATES, &settings.whisper_bin).ok_or_else(|| {
                    anyhow::anyhow!(
                        "No se encontró el binario de OpenAI Whisper (`whisper`). \
                         Instálalo o configura su ruta en Ajustes de Voz."
                    )
                })?;

            let tmp_guard = TempDirGuard::new("corvus-whisper")?;
            let mut cmd = Command::new(&bin);
            cmd.arg(wav_path)
                .args([
                    "--language",
                    language,
                    "--output_format",
                    "txt",
                    "--output_dir",
                ])
                .arg(tmp_guard.path());

            let model = settings.whisper_model.trim();
            if !model.is_empty() {
                cmd.args(["--model", model]);
            }

            let output = output_with_timeout(cmd, "OpenAI Whisper", STT_TIMEOUT)?;

            if !output.status.success() {
                let stderr = String::from_utf8_lossy(&output.stderr);
                bail!(
                    "OpenAI Whisper falló (código {:?}): {}",
                    output.status.code(),
                    stderr.trim()
                );
            }

            let stem = wav_path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("audio");
            let txt_path = tmp_guard.path().join(format!("{stem}.txt"));
            if txt_path.is_file() {
                let text = fs::read_to_string(&txt_path).with_context(|| {
                    format!(
                        "Error leyendo la transcripción generada en {}",
                        txt_path.display()
                    )
                })?;
                return Ok(text.trim().to_string());
            }

            Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
        }
        WhisperBackend::CustomCommand => {
            let template = settings.whisper_custom_cmd.trim();
            if template.is_empty() {
                bail!(
                    "El comando STT personalizado está vacío. \
                     Configura una plantilla con `{{wav}}` en Ajustes de Voz."
                );
            }

            let escaped_wav = shell_escape_posix(&wav_path.to_string_lossy());
            let command_line = template.replace("{wav}", &escaped_wav);

            let mut cmd = Command::new("sh");
            cmd.args(["-c", &command_line]);
            let output = output_with_timeout(cmd, "el comando STT personalizado", STT_TIMEOUT)?;

            if !output.status.success() {
                let stderr = String::from_utf8_lossy(&output.stderr);
                bail!(
                    "El comando STT personalizado falló (código {:?}): {}",
                    output.status.code(),
                    stderr.trim()
                );
            }

            Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
        }
    }
}

/// Limpia formato Markdown y bloques de código para obtener texto natural apto para TTS.
#[must_use]
pub fn sanitize_text_for_tts(raw: &str) -> String {
    let without_fences = replace_fenced_code_blocks(raw);
    let without_links = replace_markdown_links(&without_fences);
    let stripped: String = without_links
        .chars()
        .filter(|&c| !matches!(c, '#' | '*' | '_' | '`'))
        .collect();

    stripped.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn replace_fenced_code_blocks(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut cursor = 0;

    while let Some(rel_start) = raw[cursor..].find("```") {
        let start = cursor + rel_start;
        out.push_str(&raw[cursor..start]);
        out.push_str(" bloque de código ");

        let after_open = start + 3;
        if let Some(rel_end) = raw[after_open..].find("```") {
            cursor = after_open + rel_end + 3;
        } else {
            cursor = raw.len();
            break;
        }
    }

    out.push_str(&raw[cursor..]);
    out
}

fn replace_markdown_links(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut i = 0;

    while i < input.len() {
        let rest = &input[i..];
        let Some(rel_open) = rest.find('[') else {
            out.push_str(rest);
            break;
        };

        let open_br = i + rel_open;
        out.push_str(&input[i..open_br]);

        if let Some((label, after_link)) = parse_markdown_link(&input[open_br..]) {
            out.push_str(label);
            i = open_br + after_link;
        } else {
            out.push('[');
            i = open_br + 1;
        }
    }

    out
}

fn parse_markdown_link(slice: &str) -> Option<(&str, usize)> {
    let after_open = slice.strip_prefix('[')?;
    let close_br_rel = after_open.find(']')?;
    let label = &after_open[..close_br_rel];
    if label.contains('\n') {
        return None;
    }

    let after_close_br = &after_open[close_br_rel + 1..];
    if !after_close_br.starts_with('(') {
        return None;
    }

    let mut depth = 0usize;
    let mut url_end = None;
    for (offset, ch) in after_close_br.char_indices() {
        match ch {
            '(' => depth += 1,
            ')' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    url_end = Some(offset + 1);
                    break;
                }
            }
            '\n' => return None,
            _ => {}
        }
    }

    let consumed_url = url_end?;
    let total_consumed = 1 + close_br_rel + 1 + consumed_url;
    Some((label, total_consumed))
}

/// Sintetiza texto limpio a un archivo WAV usando Piper en ejecución local.
pub fn synthesize_with_piper(text: &str, settings: &VoiceSettings, out_wav: &Path) -> Result<()> {
    let piper = find_binary(PIPER_CANDIDATES, &settings.piper_bin).ok_or_else(|| {
        anyhow::anyhow!(
            "No se encontró el binario de Piper (`piper` o `piper-tts`). \
             Instálalo o indica su ruta en Ajustes de Voz."
        )
    })?;

    let model = settings.piper_model.trim();
    if model.is_empty() || !Path::new(model).is_file() {
        bail!(
            "Falta un modelo Piper (`.onnx`) válido. \
             Descarga una voz `.onnx` + `.onnx.json` y configúrala en Ajustes de Voz."
        );
    }

    let clean_text = sanitize_text_for_tts(text);
    if clean_text.is_empty() {
        bail!("No hay texto legible para sintetizar con Piper.");
    }

    if let Some(parent) = out_wav.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent).with_context(|| {
            format!(
                "No se pudo crear el directorio de salida para el WAV {}",
                parent.display()
            )
        })?;
    }

    let mut cmd = Command::new(&piper);
    cmd.args(["--model", model, "--output_file"]).arg(out_wav);

    if let Some(speaker) = settings.piper_speaker {
        cmd.args(["--speaker", &speaker.to_string()]);
    }

    if settings.piper_length_scale.is_finite()
        && settings.piper_length_scale > 0.0
        && (settings.piper_length_scale - 1.0).abs() > 0.001
    {
        cmd.args(["--length_scale", &settings.piper_length_scale.to_string()]);
    }

    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("Error al lanzar Piper (`{piper}`)"))?;

    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(clean_text.as_bytes())
            .context("Error escribiendo el texto en stdin de Piper")?;
        stdin
            .write_all(b"\n")
            .context("Error cerrando la línea en stdin de Piper")?;
    }

    let output = child
        .wait_with_output()
        .context("Error esperando la finalización de Piper")?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!(
            "Piper falló al sintetizar audio (código {:?}): {}",
            output.status.code(),
            stderr.trim()
        );
    }

    #[cfg(unix)]
    if out_wav.is_file() {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(out_wav, fs::Permissions::from_mode(0o600));
    }

    Ok(())
}

/// Reproduce un archivo WAV en segundo plano sin bloquear el hilo de la interfaz.
pub fn spawn_audio_playback(wav_path: &Path, settings: &VoiceSettings) -> Result<Child> {
    if !wav_path.is_file() {
        bail!(
            "No existe el archivo WAV a reproducir: {}",
            wav_path.display()
        );
    }

    let player = find_binary(PLAYER_CANDIDATES, &settings.player_bin).ok_or_else(|| {
        anyhow::anyhow!(
            "No se encontró reproductor de audio local (`pw-play` o `aplay`). \
             Configura la ruta manualmente en Ajustes de Voz."
        )
    })?;

    let mut cmd = Command::new(&player);
    if binary_name_matches(&player, "aplay") {
        cmd.arg("-q");
    }
    cmd.arg(wav_path);

    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .with_context(|| format!("Error iniciando la reproducción de audio con `{player}`"))
}

fn shell_escape_posix(raw: &str) -> String {
    let mut escaped = String::with_capacity(raw.len() + 2);
    escaped.push('\'');
    for ch in raw.chars() {
        if ch == '\'' {
            escaped.push_str("'\\''");
        } else {
            escaped.push(ch);
        }
    }
    escaped.push('\'');
    escaped
}

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(prefix: &str) -> Result<Self> {
        let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir =
            std::env::temp_dir().join(format!("{prefix}-{}-{nanos}-{seq}", std::process::id()));
        fs::create_dir_all(&dir).with_context(|| {
            format!("No se pudo crear el directorio temporal {}", dir.display())
        })?;
        Ok(Self(dir))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_mock_script(dir: &Path, name: &str, body: &str) -> PathBuf {
        let path = dir.join(name);
        fs::write(&path, body).expect("debe escribir script mock");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = fs::metadata(&path).expect("metadata").permissions();
            perms.set_mode(0o755);
            fs::set_permissions(&path, perms).expect("chmod +x");
        }
        path
    }

    #[test]
    fn sanitize_text_for_tts_removes_markdown_and_code_blocks() {
        let input = "# Título principal\n\nRevisa **este texto** con `código inline` y _énfasis_.\n\
                     ```rust\nfn main() {\n    println!(\"hola\");\n}\n```\n\
                     Consulta la [documentación oficial](https://example.com/docs_(v1)) para más detalles.";
        let sanitized = sanitize_text_for_tts(input);
        assert_eq!(
            sanitized,
            "Título principal Revisa este texto con código inline y énfasis. \
             bloque de código Consulta la documentación oficial para más detalles."
        );
    }

    #[test]
    fn probe_voice_environment_detects_custom_binaries() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let rec = write_mock_script(tmp.path(), "pw-record", "#!/bin/sh\nexit 0\n");
        let play = write_mock_script(tmp.path(), "pw-play", "#!/bin/sh\nexit 0\n");
        let whisper = write_mock_script(tmp.path(), "whisper-cli", "#!/bin/sh\nexit 0\n");
        let piper = write_mock_script(tmp.path(), "piper", "#!/bin/sh\nexit 0\n");

        let whisper_model = tmp.path().join("ggml-base.bin");
        fs::write(&whisper_model, b"ggml").expect("whisper model");
        let piper_model = tmp.path().join("es_ES-sharvard-medium.onnx");
        fs::write(&piper_model, b"onnx").expect("piper model");

        let settings = VoiceSettings {
            whisper_backend: WhisperBackend::WhisperCpp,
            whisper_bin: whisper.to_string_lossy().into_owned(),
            whisper_model: whisper_model.to_string_lossy().into_owned(),
            piper_bin: piper.to_string_lossy().into_owned(),
            piper_model: piper_model.to_string_lossy().into_owned(),
            recorder_bin: rec.to_string_lossy().into_owned(),
            player_bin: play.to_string_lossy().into_owned(),
            ..VoiceSettings::default()
        };

        let diag = probe_voice_environment(&settings);
        assert_eq!(
            diag.recorder.as_deref(),
            Some(rec.to_string_lossy().as_ref())
        );
        assert_eq!(
            diag.player.as_deref(),
            Some(play.to_string_lossy().as_ref())
        );
        assert_eq!(
            diag.whisper_bin.as_deref(),
            Some(whisper.to_string_lossy().as_ref())
        );
        assert!(diag.whisper_model_ok);
        assert_eq!(
            diag.piper_bin.as_deref(),
            Some(piper.to_string_lossy().as_ref())
        );
        assert!(diag.piper_model_ok);
        assert!(diag.notes.is_empty(), "notas inesperadas: {:?}", diag.notes);
    }

    #[test]
    fn output_with_timeout_kills_a_hanging_command() {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "sleep 30"]);
        let started = std::time::Instant::now();
        let err = output_with_timeout(cmd, "sleep de prueba", Duration::from_secs(1)).expect_err("debe expirar");
        assert!(err.to_string().contains("no terminó"), "error: {err}");
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "el proceso colgado debe matarse mucho antes de los 30s"
        );
    }

    #[test]
    fn transcribe_wav_works_with_mock_whisper_cpp_and_custom() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let wav = tmp.path().join("entrada con espacios.wav");
        fs::write(&wav, b"RIFF0000WAVE").expect("wav mock");

        let model = tmp.path().join("ggml-small.bin");
        fs::write(&model, b"model").expect("model mock");

        let whisper_cpp = write_mock_script(
            tmp.path(),
            "whisper-cli",
            "#!/bin/sh\necho \"  transcripcion desde whisper.cpp ($*)  \"\n",
        );

        let cpp_settings = VoiceSettings {
            whisper_backend: WhisperBackend::WhisperCpp,
            whisper_bin: whisper_cpp.to_string_lossy().into_owned(),
            whisper_model: model.to_string_lossy().into_owned(),
            whisper_language: "es".to_string(),
            ..VoiceSettings::default()
        };
        let cpp_text = transcribe_wav(&wav, &cpp_settings).expect("whisper.cpp ok");
        assert!(cpp_text.starts_with("transcripcion desde whisper.cpp"));
        assert!(cpp_text.contains("-l es"));
        assert!(cpp_text.contains("-nt"));

        let custom_bin = write_mock_script(
            tmp.path(),
            "custom-stt",
            "#!/bin/sh\nif [ -f \"$1\" ]; then echo \"custom ok\"; else exit 1; fi\n",
        );
        let custom_settings = VoiceSettings {
            whisper_backend: WhisperBackend::CustomCommand,
            whisper_custom_cmd: format!("{} {{wav}}", custom_bin.display()),
            ..VoiceSettings::default()
        };
        let custom_text = transcribe_wav(&wav, &custom_settings).expect("custom ok");
        assert_eq!(custom_text, "custom ok");
    }

    #[test]
    fn synthesize_with_piper_and_spawn_playback_work_with_mocks() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let model = tmp.path().join("es-voice.onnx");
        fs::write(&model, b"onnx").expect("model mock");
        let captured_stdin = tmp.path().join("stdin.txt");
        let out_wav = tmp.path().join("tts_out.wav");

        let piper_script = format!(
            "#!/bin/sh\nout=\"\"\nprev=\"\"\nfor arg in \"$@\"; do\n  if [ \"$prev\" = \"--output_file\" ]; then out=\"$arg\"; fi\n  prev=\"$arg\"\ndone\ncat > \"{}\"\nprintf 'ARGS:%s\\n' \"$*\" >> \"{}\"\nprintf 'RIFFWAVE' > \"$out\"\n",
            captured_stdin.display(),
            captured_stdin.display()
        );
        let piper_bin = write_mock_script(tmp.path(), "piper", &piper_script);

        let play_log = tmp.path().join("play.log");
        let player_script = format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" > \"{}\"\n",
            play_log.display()
        );
        let player_bin = write_mock_script(tmp.path(), "aplay", &player_script);

        let settings = VoiceSettings {
            piper_bin: piper_bin.to_string_lossy().into_owned(),
            piper_model: model.to_string_lossy().into_owned(),
            piper_speaker: Some(2),
            piper_length_scale: 1.25,
            player_bin: player_bin.to_string_lossy().into_owned(),
            ..VoiceSettings::default()
        };

        synthesize_with_piper("## Hola\nLee **esto**", &settings, &out_wav).expect("piper ok");
        assert!(out_wav.is_file());
        let recorded = fs::read_to_string(&captured_stdin).expect("read stdin log");
        assert!(recorded.contains("Hola Lee esto"));
        assert!(recorded.contains("--speaker 2"));
        assert!(recorded.contains("--length_scale 1.25"));

        let mut child = spawn_audio_playback(&out_wav, &settings).expect("playback ok");
        let status = child.wait().expect("wait playback");
        assert!(status.success());
        let played = fs::read_to_string(&play_log).expect("play log");
        assert!(played.contains("-q"));
        assert!(played.contains(out_wav.to_string_lossy().as_ref()));
    }

    #[test]
    fn openai_whisper_and_active_recording_work_with_mocks() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let wav_path = tmp.path().join("voz.wav");

        let pw_record = write_mock_script(
            tmp.path(),
            "pw-record",
            "#!/bin/sh\nout=\"\"\nfor arg in \"$@\"; do out=\"$arg\"; done\nprintf 'RIFFWAVE' > \"$out\"\ntrap 'exit 0' INT TERM\nwhile true; do sleep 0.05; done\n",
        );
        let openai_whisper = write_mock_script(
            tmp.path(),
            "whisper",
            "#!/bin/sh\nwav=\"$1\"\nout_dir=\"\"\nprev=\"\"\nfor arg in \"$@\"; do\n  if [ \"$prev\" = \"--output_dir\" ]; then out_dir=\"$arg\"; fi\n  prev=\"$arg\"\ndone\nstem=\"$(basename \"$wav\" .wav)\"\nprintf '  hola mundo openai  \\n' > \"$out_dir/$stem.txt\"\n",
        );

        let settings = VoiceSettings {
            whisper_backend: WhisperBackend::OpenAiWhisper,
            whisper_bin: openai_whisper.to_string_lossy().into_owned(),
            whisper_model: "base".to_string(),
            whisper_language: "es".to_string(),
            recorder_bin: pw_record.to_string_lossy().into_owned(),
            ..VoiceSettings::default()
        };

        let rec = ActiveRecording::start_recording(&settings, wav_path.clone()).expect("start rec");
        std::thread::sleep(Duration::from_millis(80));
        let stopped_wav = rec.stop().expect("stop rec");
        assert_eq!(stopped_wav, wav_path);
        assert!(stopped_wav.is_file());

        let text = transcribe_wav(&stopped_wav, &settings).expect("openai whisper ok");
        assert_eq!(text, "hola mundo openai");
    }
}
