//! Binario CLI y TUI `corvus` para interactuar con el daemon `corvusd`.

mod client;
mod doctor;
mod tui;

use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::str::FromStr;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use corvus_core::{
    AgentEvent, ByoaPreset, CapabilityProfile, CheckpointId, ExternalIssue, ExternalProvider,
    FanOutCandidateSpec, FanOutSpec, FileChangeStatus, GraphView, InboxProposalStatus, MemoryLayer,
    MemoryScope, NetworkPolicy, PairedDeviceInfo, SessionId, SkillRecord, SkillStatus,
    SystemOneMetrics, default_socket_path,
};
use tracing_subscriber::EnvFilter;

use crate::client::{IpcClient, MemoryAddInput, PromptOutcome, SkillInstallOutcome};

const DEFAULT_MODEL: &str = "gemma4:e4b-it-qat";
const DEFAULT_OLLAMA_URL: &str = "http://127.0.0.1:11434";
const DAEMON_START_TIMEOUT: Duration = Duration::from_secs(3);
const DAEMON_POLL_INTERVAL: Duration = Duration::from_millis(100);

/// Cliente CLI y TUI para el Entorno de Desarrollo Agéntico (ADE) Zero-Trust `corvus`.
#[derive(Debug, Parser)]
#[command(name = "corvus", version, about = "Cliente CLI y TUI para corvusd")]
struct Cli {
    /// Ruta al Unix Domain Socket de `corvusd`.
    #[arg(long, global = true, value_name = "PATH")]
    socket: Option<PathBuf>,

    /// URL base del servidor local o remoto de Ollama.
    #[arg(long, global = true, value_name = "URL")]
    ollama_url: Option<String>,

    #[command(subcommand)]
    command: Commands,
}

impl Cli {
    fn effective_socket_path(&self) -> PathBuf {
        self.socket.clone().unwrap_or_else(default_socket_path)
    }

    fn effective_ollama_url(&self) -> &str {
        self.ollama_url.as_deref().unwrap_or(DEFAULT_OLLAMA_URL)
    }
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Verifica el entorno local (kernel, Git, bwrap, Ollama y corvusd).
    Doctor,

    /// Gestiona el ciclo de vida del daemon `corvusd`.
    Daemon {
        #[command(subcommand)]
        command: DaemonCommand,
    },

    /// Crea y administra sesiones aisladas en Git worktrees.
    Session {
        #[command(subcommand)]
        command: SessionCommand,
    },

    /// Administra secretos de la bóveda secretless sin exponer valores al LLM/sandbox.
    Vault {
        #[command(subcommand)]
        command: VaultCommand,
    },

    /// Consulta, añade, corrige y sincroniza memoria en el Context Graph temporal.
    Memory {
        #[command(subcommand)]
        command: MemoryCommand,
    },

    /// Revisa, aprueba o rechaza propuestas del Inbox de aprendizaje (1 tecla / CLI).
    Inbox {
        #[command(subcommand)]
        command: InboxCommand,
    },

    /// Inspecciona y entrena el plano de decisiones local System-One.
    System1 {
        #[command(subcommand)]
        command: System1Command,
    },

    /// Gestiona skills Zero-Trust (cuarentena, auditoría, aprobación y ejecución aislada).
    Skill {
        #[command(subcommand)]
        command: SkillCommand,
    },

    /// Ejecuta y diagnostica adaptadores externos BYOA (*Bring Your Own Agent*) sobre PTY + `bwrap`.
    Byoa {
        #[command(subcommand)]
        command: ByoaCommand,
    },

    /// Ejecuta carreras paralelas Fan-Out ("Best-of-N") sobre múltiples worktrees aislados.
    Fanout {
        #[command(subcommand)]
        command: FanoutCommand,
    },

    /// Ejecuta pipelines DAG declarativos en TOML sobre una sesión aislada.
    Dag {
        #[command(subcommand)]
        command: DagCommand,
    },

    /// Anota líneas del diff de una sesión y solicita revisión automática al agente.
    Diff {
        #[command(subcommand)]
        command: DiffCommand,
    },

    /// Puente JSON-RPC 2.0 MCP (*Model Context Protocol*) sobre stdio hacia `corvusd`.
    Mcp {
        #[command(subcommand)]
        command: McpCommand,
    },

    /// Inspecciona interfaces web vía Chrome DevTools Protocol (Design Mode).
    Design {
        #[command(subcommand)]
        command: DesignCommand,
    },

    /// Conecta con proveedores externos de incidencias (GitHub/Linear) sin exponer secretos.
    Connector {
        #[command(subcommand)]
        command: ConnectorCommand,
    },

    /// Gestiona el emparejamiento, dispositivos y alertas del acceso remoto E2EE.
    Remote {
        #[command(subcommand)]
        command: RemoteCommand,
    },

    /// Lanza la interfaz gráfica `corvus-desktop` (Workbench tipo VS Code / PWA o modo nativo).
    Desktop {
        /// Ruta de carpeta o archivo inicial a abrir (ej. `corvus desktop .` o `corvus desktop src/main.rs`).
        #[arg(value_name = "PATH")]
        path: Option<PathBuf>,

        /// Modelo LLM por defecto al crear sesiones nuevas desde la app de escritorio.
        #[arg(long, default_value = DEFAULT_MODEL, value_name = "MODEL")]
        model: String,

        /// Dirección IP:PUERTO para el Studio Web/Remoto (ej. 0.0.0.0:7878 en servidor Linux para conectar desde Windows).
        #[arg(long, default_value = "127.0.0.1:7878", value_name = "ADDR")]
        bind: String,

        /// Token de seguridad opcional requerido para conexiones remotas (Windows -> Servidor Linux).
        #[arg(long, value_name = "TOKEN")]
        token: Option<String>,

        /// No abrir automáticamente el navegador local al arrancar el servidor Studio.
        #[arg(long)]
        no_open: bool,

        /// Instala el lanzador `.desktop` e icono SVG de Corvus ADE en Linux.
        #[arg(long)]
        install_desktop: bool,

        /// Lanza la interfaz en el navegador web/PWA del sistema en lugar de la ventana nativa de escritorio.
        #[arg(long)]
        web: bool,

        /// Lanza la ventana nativa ligera `egui` en lugar del Workbench Web/PWA.
        #[arg(long)]
        native: bool,
    },

    /// Inicia la interfaz interactiva en terminal (TUI).
    Tui {
        /// Modelo LLM por defecto al crear sesiones nuevas desde la TUI.
        #[arg(long, default_value = DEFAULT_MODEL, value_name = "MODEL")]
        model: String,
    },
}

#[derive(Debug, Subcommand)]
enum DaemonCommand {
    /// Inicia `corvusd` en segundo plano y espera a que acepte peticiones IPC.
    Start {
        /// Ruta personalizada a la base de datos SQLite de `corvusd`.
        #[arg(long, value_name = "PATH")]
        db: Option<PathBuf>,
        /// Ruta personalizada a la bóveda Markdown Obsidian de `corvusd`.
        #[arg(long, value_name = "PATH")]
        vault: Option<PathBuf>,
        /// Ruta personalizada del repositorio de skills Zero-Trust de `corvusd`.
        #[arg(long, value_name = "PATH")]
        skills_dir: Option<PathBuf>,
        /// Dirección TCP opcional para habilitar el gateway remoto E2EE de `corvusd`.
        #[arg(long, value_name = "ADDR")]
        remote_bind: Option<String>,
    },
    /// Consulta el estado de salud de `corvusd`.
    Status,
    /// Detiene ordenadamente el daemon `corvusd`.
    Stop,
}

#[derive(Debug, Subcommand)]
enum SessionCommand {
    /// Crea una nueva sesión con worktree aislado y política Zero-Trust.
    Create {
        /// Ruta del repositorio Git base.
        #[arg(long, value_name = "PATH")]
        repo: PathBuf,
        /// Nombre opcional de rama para el worktree.
        #[arg(long, value_name = "NAME")]
        branch: Option<String>,
        /// Modelo LLM asignado a la sesión.
        #[arg(long, default_value = DEFAULT_MODEL, value_name = "MODEL")]
        model: String,
        /// Perfil de capacidades (`local-compact`, `local-medium` o `frontier`).
        #[arg(long, default_value_t = CapabilityProfile::LocalCompact, value_name = "PROFILE")]
        profile: CapabilityProfile,
        /// Hosts permitidos en el sandbox (si se omite, se aplica `DENY_ALL`).
        #[arg(long = "allow-host", value_name = "HOST", num_args = 1..)]
        allow_hosts: Vec<String>,
    },
    /// Lista todas las sesiones registradas en `corvusd`.
    List,
    /// Envía un prompt a una sesión existente.
    Prompt {
        /// Identificador UUID de la sesión.
        session_id: SessionId,
        /// Instrucción o prompt para el agente.
        prompt: String,
    },
    /// Muestra el diff acumulado del worktree de una sesión.
    Diff {
        /// Identificador UUID de la sesión.
        session_id: SessionId,
    },
    /// Lista los checkpoints sombra (*time-travel*) de una sesión.
    Checkpoints {
        /// Identificador UUID de la sesión.
        session_id: SessionId,
    },
    /// Revierte el worktree de la sesión a un checkpoint sombra anterior.
    Rollback {
        /// Identificador UUID de la sesión.
        session_id: SessionId,
        /// Identificador del checkpoint sombra (p. ej. `0001-init`).
        checkpoint_id: CheckpointId,
    },
    /// Muestra el historial de eventos de una sesión.
    Events {
        /// Identificador UUID de la sesión.
        session_id: SessionId,
        /// Número máximo de eventos a mostrar.
        #[arg(long, default_value_t = 50, value_name = "N")]
        limit: usize,
    },
    /// Cierra una sesión y opcionalmente conserva su worktree.
    Close {
        /// Identificador UUID de la sesión.
        session_id: SessionId,
        /// Conserva el directorio de worktree en disco tras cerrar la sesión.
        #[arg(long)]
        keep_worktree: bool,
    },
}

#[derive(Debug, Subcommand)]
enum VaultCommand {
    /// Registra o actualiza un secreto asociado a una lista blanca de hosts.
    Set {
        /// Nombre lógico del secreto (p. ej. `GITHUB_TOKEN`).
        name: String,
        /// Lista de hosts permitidos separados por coma (p. ej. `api.github.com,github.com`).
        #[arg(
            long = "hosts",
            value_name = "HOST1,HOST2",
            value_delimiter = ',',
            required = true
        )]
        hosts: Vec<String>,
        /// Lee el secreto directamente desde la entrada estándar sin mostrar prompt interactivo.
        #[arg(long)]
        value_stdin: bool,
    },
    /// Lista los secretos almacenados en la bóveda (solo metadatos, nunca valores).
    List,
}

#[derive(Debug, Subcommand)]
enum MemoryCommand {
    /// Añade manualmente un nodo al Context Graph (proyecto o global).
    Add {
        /// Ruta del repositorio Git para memoria de proyecto.
        #[arg(long, value_name = "PATH")]
        repo: Option<PathBuf>,
        /// Guarda el nodo en la capa de memoria global (sanitizada).
        #[arg(long)]
        global: bool,
        /// Vista del Context Graph (`semantic`, `temporal`, `causal`, `entity`).
        #[arg(long, default_value = "semantic", value_name = "VIEW")]
        view: GraphView,
        /// Capa cognitiva (`episodic`, `semantic`, `procedural`).
        #[arg(long, default_value = "semantic", value_name = "LAYER")]
        layer: MemoryLayer,
        /// Título breve del nodo.
        #[arg(long, value_name = "TITLE")]
        title: String,
        /// Resumen compacto del nodo.
        #[arg(long, value_name = "SUMMARY")]
        summary: String,
        /// Cuerpo detallado opcional (si se omite, se reutiliza `--summary`).
        #[arg(long, value_name = "BODY")]
        body: Option<String>,
        /// Etiquetas asociadas al nodo (puede repetirse).
        #[arg(long = "tag", value_name = "TAG")]
        tags: Vec<String>,
    },
    /// Consulta nodos relevantes en el Context Graph mediante enrutamiento Jev-Mem y PPR.
    Query {
        /// Ruta del repositorio Git del proyecto.
        #[arg(long, value_name = "PATH")]
        repo: PathBuf,
        /// Texto de consulta semántica, temporal o causal.
        query: String,
        /// Vistas explícitas a consultar (si se omite, enruta automáticamente).
        #[arg(long = "view", value_name = "VIEW")]
        views: Vec<GraphView>,
        /// Límite máximo de nodos devueltos.
        #[arg(long, value_name = "N")]
        max_nodes: Option<usize>,
        /// Incluye también nodos aprobados de la memoria global.
        #[arg(long, default_value_t = true, action = clap::ArgAction::Set, value_name = "BOOL")]
        include_global: bool,
    },
    /// Corrige un nodo existente invalidándolo temporalmente mediante un nuevo nodo causal.
    Correct {
        /// Ruta del repositorio Git del proyecto propietario del nodo.
        #[arg(long, value_name = "PATH")]
        repo: PathBuf,
        /// Identificador del nodo antiguo a invalidar.
        target_node_id: String,
        /// Título del nodo corregido.
        #[arg(long, value_name = "TITLE")]
        title: String,
        /// Resumen compacto actualizado.
        #[arg(long, value_name = "SUMMARY")]
        summary: String,
        /// Cuerpo detallado opcional (si se omite, se reutiliza `--summary`).
        #[arg(long, value_name = "BODY")]
        body: Option<String>,
        /// Motivo de la corrección temporal.
        #[arg(long, value_name = "REASON")]
        reason: String,
    },
    /// Muestra estadísticas del Context Graph y de la bóveda Obsidian.
    Stats {
        /// Ruta opcional del repositorio Git para incluir conteo de proyecto.
        #[arg(long, value_name = "PATH")]
        repo: Option<PathBuf>,
    },
    /// Sincroniza bidireccionalmente el grafo SQLite con la bóveda Markdown Obsidian.
    Sync,
}

#[derive(Debug, Subcommand)]
enum InboxCommand {
    /// Lista propuestas del Inbox (por defecto solo las pendientes).
    List {
        /// Muestra todas las propuestas, incluidas aprobadas y rechazadas.
        #[arg(long)]
        all: bool,
    },
    /// Aprueba una propuesta del Inbox y entrena System-One con la etiqueta positiva.
    Approve {
        /// Identificador de la propuesta a aprobar.
        proposal_id: String,
        /// Nota opcional de auditoría.
        #[arg(long, value_name = "NOTE")]
        note: Option<String>,
    },
    /// Rechaza una propuesta del Inbox y entrena System-One con la etiqueta negativa.
    Reject {
        /// Identificador de la propuesta a rechazar.
        proposal_id: String,
        /// Nota opcional de auditoría.
        #[arg(long, value_name = "NOTE")]
        note: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
enum System1Command {
    /// Muestra las métricas calibradas actuales de System-One.
    Status,
    /// Reentrena el clasificador local System-One con los ejemplos etiquetados.
    Train,
}

#[derive(Debug, Subcommand)]
enum SkillCommand {
    /// Lista las skills registradas (opcionalmente filtradas por estado).
    List {
        /// Filtra por estado (`quarantined`, `active`, `rejected`, `superseded`).
        #[arg(long, value_name = "STATUS")]
        status: Option<SkillStatus>,
    },
    /// Instala una skill local en cuarentena desde un directorio con `skill.toml`.
    Install {
        /// Directorio fuente que contiene `skill.toml` y `SKILL.md`.
        source_dir: PathBuf,
    },
    /// Descarga una skill remota verificando SHA-256 y lista blanca de hosts.
    Download {
        /// URL HTTPS de descarga del paquete de skill.
        #[arg(long, value_name = "URL")]
        url: String,
        /// Huella SHA-256 esperada en hexadecimal.
        #[arg(long, value_name = "SHA256")]
        sha256: String,
        /// Host permitido para la descarga (puede repetirse).
        #[arg(long = "allow-host", value_name = "HOST")]
        allow_hosts: Vec<String>,
    },
    /// Ejecuta la auditoría estática anti-prompt-injection sobre una skill.
    Audit {
        /// Nombre lógico de la skill.
        name: String,
    },
    /// Aprueba una skill en cuarentena pasándola a estado `active`.
    Approve {
        /// Nombre lógico de la skill a aprobar.
        name: String,
        /// Nota opcional de auditoría.
        #[arg(long, value_name = "NOTE")]
        note: Option<String>,
    },
    /// Rechaza una skill en cuarentena marcándola como `rejected`.
    Reject {
        /// Nombre lógico de la skill a rechazar.
        name: String,
        /// Nota opcional de auditoría.
        #[arg(long, value_name = "NOTE")]
        note: Option<String>,
    },
    /// Ejecuta una skill activa dentro de su sandbox (`wasmtime`, `bwrap` o `prompt_only`).
    Run {
        /// Nombre lógico de la skill activa.
        name: String,
        /// Entrada JSON o texto entregada a la skill.
        #[arg(long, default_value = "", value_name = "INPUT")]
        input: String,
        /// Sesión opcional cuyo worktree se expone en solo lectura/aislado.
        #[arg(long, value_name = "SESSION_ID")]
        session: Option<SessionId>,
    },
    /// Redacta un borrador de skill en cuarentena a partir del Context Graph del proyecto.
    Draft {
        /// Ruta del repositorio Git base.
        #[arg(long, value_name = "PATH")]
        repo: PathBuf,
        /// Nombre de la skill a generar.
        #[arg(long, value_name = "NAME")]
        name: String,
        /// Consulta al grafo para extraer conocimiento procedimental.
        #[arg(long, value_name = "QUERY")]
        query: String,
    },
}

#[derive(Debug, Subcommand)]
enum ByoaCommand {
    /// Lista los adaptadores BYOA soportados y comprueba su disponibilidad local.
    Presets,
    /// Ejecuta un adaptador BYOA dentro de un PTY aislado sobre el worktree de una sesión.
    Run {
        /// Identificador UUID de la sesión.
        session_id: SessionId,
        /// Preset BYOA (`claude`, `codex`, `gemini`, `opencode` o `custom`).
        #[arg(long, default_value = "claude", value_name = "PRESET")]
        preset: String,
        /// Binario personalizado requerido cuando `--preset custom`.
        #[arg(long, value_name = "BIN")]
        binary: Option<String>,
        /// Argumentos extra para `--preset custom` (puede repetirse).
        #[arg(long = "arg", value_name = "ARG", allow_hyphen_values = true)]
        args: Vec<String>,
        /// Límite de tiempo en segundos para la ejecución PTY.
        #[arg(long, value_name = "SECS")]
        timeout: Option<u64>,
        /// Prompt enviado al agente BYOA.
        prompt: String,
    },
}

#[derive(Debug, Subcommand)]
enum FanoutCommand {
    /// Ejecuta N candidatos en paralelo sobre worktrees aislados y selecciona al ganador.
    Run {
        /// Ruta del repositorio Git base.
        #[arg(long, value_name = "PATH")]
        repo: PathBuf,
        /// Prompt común enviado a todos los candidatos.
        #[arg(long, value_name = "PROMPT")]
        prompt: String,
        /// Candidato en formato `LABEL=MODEL[@PROFILE]` (o `LABEL:MODEL[@PROFILE]`).
        #[arg(
            long = "candidate",
            required = true,
            value_name = "LABEL=MODEL[@PROFILE]"
        )]
        candidates: Vec<String>,
        /// Hosts permitidos en el sandbox (si se omite, se aplica `DENY_ALL`).
        #[arg(long = "allow-host", value_name = "HOST")]
        allow_hosts: Vec<String>,
        /// Comando y argumentos de verificación automática tras cada candidato.
        #[arg(long = "verify", value_name = "ARG", num_args = 1..)]
        verify: Vec<String>,
        /// Argumento adicional para `--verify` que permite valores con guion (p. ej. `-c`).
        #[arg(long = "verify-arg", value_name = "ARG", allow_hyphen_values = true)]
        verify_args: Vec<String>,
        /// Elimina automáticamente los worktrees temporales al finalizar la carrera.
        #[arg(long)]
        cleanup: bool,
    },
}

#[derive(Debug, Subcommand)]
enum DagCommand {
    /// Ejecuta un pipeline DAG declarativo desde un archivo TOML sobre una sesión.
    Run {
        /// Identificador UUID de la sesión.
        session_id: SessionId,
        /// Ruta al archivo TOML que define el pipeline DAG.
        #[arg(long, value_name = "PATH")]
        file: PathBuf,
    },
}

#[derive(Debug, Subcommand)]
enum DiffCommand {
    /// Añade una anotación en línea sobre un archivo y línea del diff de una sesión.
    Annotate {
        /// Identificador UUID de la sesión.
        session_id: SessionId,
        /// Ruta relativa del archivo anotado.
        #[arg(long, value_name = "FILE")]
        file: String,
        /// Número de línea en el archivo.
        #[arg(long, value_name = "LINE")]
        line: u32,
        /// Comentario o instrucción de corrección.
        #[arg(long, value_name = "COMMENT")]
        comment: String,
    },
    /// Lista las anotaciones del diff de una sesión (por defecto solo las pendientes).
    Annotations {
        /// Identificador UUID de la sesión.
        session_id: SessionId,
        /// Incluye también anotaciones ya resueltas.
        #[arg(long)]
        all: bool,
    },
    /// Envía las anotaciones pendientes al agente para aplicar las correcciones en el worktree.
    Review {
        /// Identificador UUID de la sesión.
        session_id: SessionId,
    },
}

#[derive(Debug, Subcommand)]
enum McpCommand {
    /// Inicia el servidor puente MCP JSON-RPC 2.0 sobre stdin/stdout hacia `corvusd`.
    Stdio,
}

#[derive(Debug, Subcommand)]
enum DesignCommand {
    /// Descubre objetivos Chrome DevTools Protocol (CDP) en un navegador local.
    Targets {
        /// URL HTTP del endpoint CDP de depuración.
        #[arg(long, default_value = "http://127.0.0.1:9222", value_name = "URL")]
        cdp_url: String,
    },
    /// Captura un elemento DOM y sus estilos computados vía CDP, opcionalmente inyectándolo en una sesión.
    Inspect {
        /// URL WebSocket del objetivo CDP (`webSocketDebuggerUrl`).
        #[arg(long, value_name = "WS_URL")]
        ws_url: String,
        /// Selector CSS del elemento a inspeccionar.
        #[arg(long, value_name = "CSS")]
        selector: String,
        /// Sesión opcional a la que enviar el contexto visual capturado.
        #[arg(long, value_name = "SESSION")]
        session: Option<SessionId>,
        /// Instrucción adicional opcional para el agente sobre el elemento inspeccionado.
        #[arg(long, value_name = "TEXT")]
        instruction: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
enum ConnectorCommand {
    /// Lista incidencias de un proveedor externo sin exponer credenciales al agente.
    List {
        /// Proveedor externo (`github` o `linear`).
        #[arg(long, value_name = "PROVIDER")]
        provider: ExternalProvider,
        /// Repositorio (`owner/repo`) o equipo destino.
        #[arg(long, value_name = "TARGET")]
        target: String,
        /// Nombre del secreto en la bóveda de `corvusd`.
        #[arg(long, value_name = "SECRET")]
        secret: String,
        /// URL base alternativa de la API externa.
        #[arg(long, value_name = "URL")]
        api_base: Option<String>,
        /// Número máximo de incidencias a listar.
        #[arg(long, value_name = "N")]
        limit: Option<usize>,
    },
    /// Obtiene el detalle de una incidencia externa y opcionalmente lo envía a una sesión.
    Fetch {
        /// Proveedor externo (`github` o `linear`).
        #[arg(long, value_name = "PROVIDER")]
        provider: ExternalProvider,
        /// Repositorio (`owner/repo`) o equipo destino.
        #[arg(long, value_name = "TARGET")]
        target: String,
        /// Identificador o número de la incidencia.
        #[arg(long, value_name = "ID")]
        issue: String,
        /// Nombre del secreto en la bóveda de `corvusd`.
        #[arg(long, value_name = "SECRET")]
        secret: String,
        /// URL base alternativa de la API externa.
        #[arg(long, value_name = "URL")]
        api_base: Option<String>,
        /// Sesión opcional a la que enviar la incidencia formateada como prompt.
        #[arg(long, value_name = "SESSION")]
        session: Option<SessionId>,
    },
    /// Publica un comentario en una incidencia externa mediante el proxy egress secretless.
    Comment {
        /// Proveedor externo (`github` o `linear`).
        #[arg(long, value_name = "PROVIDER")]
        provider: ExternalProvider,
        /// Repositorio (`owner/repo`) o equipo destino.
        #[arg(long, value_name = "TARGET")]
        target: String,
        /// Identificador o número de la incidencia.
        #[arg(long, value_name = "ID")]
        issue: String,
        /// Texto del comentario a publicar.
        #[arg(long, value_name = "TEXT")]
        body: String,
        /// Nombre del secreto en la bóveda de `corvusd`.
        #[arg(long, value_name = "SECRET")]
        secret: String,
        /// URL base alternativa de la API externa.
        #[arg(long, value_name = "URL")]
        api_base: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
enum RemoteCommand {
    /// Consulta el estado del subsistema remoto E2EE y su gateway TCP.
    Status,
    /// Genera un ticket temporal de emparejamiento E2EE.
    PairStart {
        /// Tiempo de expiración en segundos del código de emparejamiento.
        #[arg(long, value_name = "SECS")]
        ttl_secs: Option<u64>,
    },
    /// Completa el emparejamiento registrando un dispositivo remoto por código y clave pública.
    PairComplete {
        /// Código temporal generado por `pair-start`.
        #[arg(long, value_name = "CODE")]
        code: String,
        /// Nombre legible del dispositivo remoto.
        #[arg(long, value_name = "NAME")]
        name: String,
        /// Clave pública X25519 del dispositivo en Base64.
        #[arg(long, value_name = "PUBKEY")]
        pubkey: String,
    },
    /// Lista todos los dispositivos remotos emparejados.
    Devices,
    /// Revoca el acceso remoto E2EE de un dispositivo emparejado.
    Revoke {
        /// Identificador del dispositivo a revocar.
        #[arg(value_name = "DEVICE_ID")]
        device_id: String,
    },
    /// Lista las alertas sanitizadas para dispositivos remotos.
    Alerts,
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    if !matches!(cli.command, Commands::Tui { .. }) {
        let _ = tracing_subscriber::fmt()
            .with_env_filter(EnvFilter::from_default_env())
            .with_writer(io::stderr)
            .try_init();
    }

    run_cli(cli).await
}

async fn run_cli(cli: Cli) -> Result<()> {
    let socket_path = cli.effective_socket_path();
    let ollama_url = cli.effective_ollama_url().to_string();
    let client = IpcClient::new(&socket_path);

    match cli.command {
        Commands::Doctor => {
            let report = doctor::run_doctor(&socket_path, &ollama_url).await;
            print!("{}", doctor::format_doctor_report(&report));
            Ok(())
        }
        Commands::Daemon { command } => {
            handle_daemon_command(
                command,
                &client,
                cli.socket.as_deref(),
                cli.ollama_url.as_deref(),
            )
            .await
        }
        Commands::Session { command } => handle_session_command(command, &client).await,
        Commands::Vault { command } => handle_vault_command(command, &client).await,
        Commands::Memory { command } => handle_memory_command(command, &client).await,
        Commands::Inbox { command } => handle_inbox_command(command, &client).await,
        Commands::System1 { command } => handle_system1_command(command, &client).await,
        Commands::Skill { command } => handle_skill_command(command, &client).await,
        Commands::Byoa { command } => handle_byoa_command(command, &client).await,
        Commands::Fanout { command } => handle_fanout_command(command, &client).await,
        Commands::Dag { command } => handle_dag_command(command, &client).await,
        Commands::Diff { command } => handle_diff_command(command, &client).await,
        Commands::Mcp { command } => handle_mcp_command(command, &client).await,
        Commands::Design { command } => handle_design_command(command, &client).await,
        Commands::Connector { command } => handle_connector_command(command, &client).await,
        Commands::Remote { command } => handle_remote_command(command, &client).await,
        Commands::Desktop {
            path,
            model,
            bind,
            token,
            no_open,
            install_desktop,
            web,
            native,
        } => handle_desktop_command(
            &socket_path,
            path,
            model,
            bind,
            token,
            no_open,
            install_desktop,
            web,
            native,
        ),
        Commands::Tui { model } => tui::run_tui(client, model).await,
    }
}

async fn handle_daemon_command(
    command: DaemonCommand,
    client: &IpcClient,
    explicit_socket: Option<&Path>,
    explicit_ollama_url: Option<&str>,
) -> Result<()> {
    match command {
        DaemonCommand::Start {
            db,
            vault,
            skills_dir,
            remote_bind,
        } => {
            if matches!(
                tokio::time::timeout(Duration::from_millis(250), client.ping()).await,
                Ok(Ok(()))
            ) {
                println!(
                    "`corvusd` ya está en ejecución en {}",
                    client.socket_path().display()
                );
                return Ok(());
            }

            let bin = resolve_corvusd_binary();
            let mut cmd = Command::new(&bin);
            if let Some(socket) = explicit_socket {
                cmd.arg("--socket").arg(socket);
            }
            if let Some(db_path) = db {
                cmd.arg("--db").arg(db_path);
            }
            if let Some(vault_path) = vault {
                cmd.arg("--vault").arg(vault_path);
            }
            if let Some(skills_path) = skills_dir {
                cmd.arg("--skills-dir").arg(skills_path);
            }
            if let Some(addr) = remote_bind {
                cmd.arg("--remote-bind").arg(addr);
            }
            if let Some(url) = explicit_ollama_url {
                cmd.arg("--ollama-url").arg(url);
            }
            cmd.stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());

            let mut child = cmd.spawn().with_context(|| {
                format!(
                    "No se pudo iniciar `corvusd` ({}). Asegúrate de que esté compilado junto a `corvus` o en PATH.",
                    bin.display()
                )
            })?;
            let pid = child.id();

            let deadline = Instant::now() + DAEMON_START_TIMEOUT;
            while Instant::now() < deadline {
                if let Some(status) = child
                    .try_wait()
                    .context("Error consultando el estado del proceso `corvusd`")?
                {
                    bail!("`corvusd` terminó prematuramente con estado {status}");
                }

                if matches!(
                    tokio::time::timeout(Duration::from_millis(250), client.ping()).await,
                    Ok(Ok(()))
                ) {
                    println!(
                        "`corvusd` iniciado (PID {pid}) en {}",
                        client.socket_path().display()
                    );
                    return Ok(());
                }

                tokio::time::sleep(DAEMON_POLL_INTERVAL).await;
            }

            bail!(
                "Tiempo de espera agotado (3s) esperando a que `corvusd` responda en {}",
                client.socket_path().display()
            );
        }
        DaemonCommand::Status => {
            let health = client.health().await?;
            println!("Estado de corvusd: ACTIVO");
            println!("  Versión:          {}", health.version);
            println!("  PID:              {}", health.pid);
            println!("  Socket:           {}", health.socket_path.display());
            println!("  Git disponible:   {}", bool_si_no(health.git_available));
            println!("  bwrap disponible: {}", bool_si_no(health.bwrap_available));
            println!(
                "  Ollama accesible: {}",
                bool_si_no(health.ollama_reachable)
            );
            println!("  Sesiones activas: {}", health.active_sessions);
            Ok(())
        }
        DaemonCommand::Stop => {
            client.shutdown().await?;
            println!(
                "Señal de apagado enviada a `corvusd` ({}).",
                client.socket_path().display()
            );
            Ok(())
        }
    }
}

async fn handle_session_command(command: SessionCommand, client: &IpcClient) -> Result<()> {
    match command {
        SessionCommand::Create {
            repo,
            branch,
            model,
            profile,
            allow_hosts,
        } => {
            let network_policy = network_policy_from_hosts(allow_hosts);
            let summary = client
                .create_session(repo, branch, model, profile, network_policy)
                .await?;
            println!("Sesión creada:");
            print_session_summary(&summary);
            Ok(())
        }
        SessionCommand::List => {
            let sessions = client.list_sessions().await?;
            if sessions.is_empty() {
                println!("No hay sesiones registradas.");
                return Ok(());
            }
            for (idx, session) in sessions.iter().enumerate() {
                if idx > 0 {
                    println!();
                }
                print_session_summary(session);
            }
            Ok(())
        }
        SessionCommand::Prompt { session_id, prompt } => {
            let outcome = client.send_prompt(session_id, prompt).await?;
            print_prompt_outcome(&outcome);
            Ok(())
        }
        SessionCommand::Diff { session_id } => {
            let diff = client.get_diff(session_id).await?;
            println!(
                "Archivos modificados: {} (+{} -{})",
                diff.files.len(),
                diff.total_additions,
                diff.total_deletions
            );
            for file in &diff.files {
                let kind = match file.status {
                    FileChangeStatus::Modified => "M",
                    FileChangeStatus::Added => "A",
                    FileChangeStatus::Deleted => "D",
                    FileChangeStatus::Renamed => "R",
                    FileChangeStatus::Untracked => "?",
                };
                println!(
                    "  [{kind}] {} (+{} -{})",
                    file.path, file.additions, file.deletions
                );
            }
            if !diff.unified_patch.trim().is_empty() {
                println!();
                print!("{}", diff.unified_patch);
                if !diff.unified_patch.ends_with('\n') {
                    println!();
                }
            }
            Ok(())
        }
        SessionCommand::Checkpoints { session_id } => {
            let checkpoints = client.list_checkpoints(session_id).await?;
            if checkpoints.is_empty() {
                println!("No hay checkpoints sombra para la sesión {session_id}.");
                return Ok(());
            }
            for cp in checkpoints {
                println!(
                    "#{:03} | {} | {} | tree={} | {}",
                    cp.seq,
                    cp.id,
                    cp.label,
                    cp.tree_hash,
                    cp.created_at.format("%Y-%m-%d %H:%M:%S UTC")
                );
            }
            Ok(())
        }
        SessionCommand::Rollback {
            session_id,
            checkpoint_id,
        } => {
            let (sid, cpid) = client.rollback(session_id, checkpoint_id).await?;
            println!("Rollback aplicado en sesión {sid} al checkpoint {cpid}.");
            Ok(())
        }
        SessionCommand::Events { session_id, limit } => {
            let events = client.get_events(session_id, Some(limit)).await?;
            if events.is_empty() {
                println!("No hay eventos registrados para la sesión {session_id}.");
                return Ok(());
            }
            for env in events {
                println!(
                    "[{}] {}",
                    env.timestamp.format("%Y-%m-%d %H:%M:%S"),
                    describe_event(&env.event)
                );
            }
            Ok(())
        }
        SessionCommand::Close {
            session_id,
            keep_worktree,
        } => {
            let closed_id = client.close_session(session_id, !keep_worktree).await?;
            if keep_worktree {
                println!("Sesión {closed_id} cerrada (worktree conservado).");
            } else {
                println!("Sesión {closed_id} cerrada y worktree eliminado.");
            }
            Ok(())
        }
    }
}

async fn handle_vault_command(command: VaultCommand, client: &IpcClient) -> Result<()> {
    match command {
        VaultCommand::Set {
            name,
            hosts,
            value_stdin,
        } => {
            let cleaned_hosts: Vec<String> = hosts
                .into_iter()
                .map(|h| h.trim().to_string())
                .filter(|h| !h.is_empty())
                .collect();
            if cleaned_hosts.is_empty() {
                bail!("Debes especificar al menos un host permitido con --hosts.");
            }

            let secret_value = read_secret_from_stdin(&name, value_stdin)?;
            let meta = client.vault_set(name, secret_value, cleaned_hosts).await?;
            println!(
                "Secreto `{}` guardado en la bóveda (placeholder: {}, hosts: {}).",
                meta.name,
                meta.placeholder,
                meta.allowed_hosts.join(", ")
            );
            Ok(())
        }
        VaultCommand::List => {
            let entries = client.vault_list().await?;
            if entries.is_empty() {
                println!("La bóveda secretless está vacía.");
                return Ok(());
            }
            for entry in entries {
                println!(
                    "- {} | placeholder={} | hosts=[{}]",
                    entry.name,
                    entry.placeholder,
                    entry.allowed_hosts.join(", ")
                );
            }
            Ok(())
        }
    }
}

async fn handle_memory_command(command: MemoryCommand, client: &IpcClient) -> Result<()> {
    match command {
        MemoryCommand::Add {
            repo,
            global,
            view,
            layer,
            title,
            summary,
            body,
            tags,
        } => {
            let effective_body = body.unwrap_or_else(|| summary.clone());
            let node = client
                .memory_add(MemoryAddInput {
                    repo_path: repo,
                    global,
                    view,
                    layer,
                    title,
                    short_summary: summary,
                    body: effective_body,
                    tags,
                })
                .await?;
            println!("Nodo de memoria registrado:");
            print_memory_node(&node);
            Ok(())
        }
        MemoryCommand::Query {
            repo,
            query,
            views,
            max_nodes,
            include_global,
        } => {
            let outcome = client
                .memory_query(repo, query, views, max_nodes, include_global)
                .await?;
            let routed: Vec<String> = outcome
                .routed_views
                .iter()
                .map(ToString::to_string)
                .collect();
            println!(
                "Vistas consultadas: [{}] | Nodos recuperados: {}",
                routed.join(", "),
                outcome.nodes.len()
            );
            if outcome.nodes.is_empty() {
                println!("No se encontraron nodos relevantes.");
                return Ok(());
            }
            for node in &outcome.nodes {
                println!();
                print_memory_node(node);
            }
            Ok(())
        }
        MemoryCommand::Correct {
            repo,
            target_node_id,
            title,
            summary,
            body,
            reason,
        } => {
            let effective_body = body.unwrap_or_else(|| summary.clone());
            let (new_node, superseded_id) = client
                .memory_correct(repo, target_node_id, title, summary, effective_body, reason)
                .await?;
            println!("Corrección temporal aplicada (nodo invalidado: {superseded_id}):");
            print_memory_node(&new_node);
            Ok(())
        }
        MemoryCommand::Stats { repo } => {
            let stats = client.memory_stats(repo).await?;
            println!("Estadísticas del Context Graph:");
            println!("  Nodos totales:      {}", stats.total_nodes);
            println!("  Nodos activos:      {}", stats.active_nodes);
            println!("  Nodos invalidados:  {}", stats.superseded_nodes);
            println!("  Aristas totales:    {}", stats.total_edges);
            println!("  Memoria proyecto:   {}", stats.project_nodes);
            println!("  Memoria global:     {}", stats.global_nodes);
            println!("  Inbox pendiente:    {}", stats.pending_inbox);
            println!("  Bóveda Obsidian:    {}", stats.vault_path.display());
            Ok(())
        }
        MemoryCommand::Sync => {
            let report = client.memory_sync_vault().await?;
            println!(
                "Bóveda sincronizada ({}): {} archivos exportados, {} actualizaciones importadas.",
                report.vault_path.display(),
                report.exported_files,
                report.imported_updates
            );
            Ok(())
        }
    }
}

async fn handle_inbox_command(command: InboxCommand, client: &IpcClient) -> Result<()> {
    match command {
        InboxCommand::List { all } => {
            let status = if all {
                None
            } else {
                Some(InboxProposalStatus::Pending)
            };
            let proposals = client.inbox_list(status).await?;
            if proposals.is_empty() {
                println!("No hay propuestas en el Inbox.");
                return Ok(());
            }
            for prop in proposals {
                println!(
                    "[{}] {} | {} | {}",
                    prop.status.to_string().to_uppercase(),
                    prop.id,
                    prop.kind,
                    prop.title
                );
                println!("  Resumen: {}", prop.sanitized_summary);
                println!(
                    "  System-One: {} ({:.0}%) | {}",
                    prop.recommended_action,
                    prop.confidence * 100.0,
                    prop.rationale
                );
            }
            Ok(())
        }
        InboxCommand::Approve { proposal_id, note } => {
            let outcome = client.inbox_decide(proposal_id, true, note).await?;
            println!(
                "Propuesta {} marcada como {}.",
                outcome.proposal.id, outcome.proposal.status
            );
            if let Some(node) = outcome.promoted_node {
                println!("Promovido a memoria global:");
                print_memory_node(&node);
            }
            print_system1_metrics(&outcome.system1_metrics);
            Ok(())
        }
        InboxCommand::Reject { proposal_id, note } => {
            let outcome = client.inbox_decide(proposal_id, false, note).await?;
            println!(
                "Propuesta {} marcada como {}.",
                outcome.proposal.id, outcome.proposal.status
            );
            print_system1_metrics(&outcome.system1_metrics);
            Ok(())
        }
    }
}

async fn handle_system1_command(command: System1Command, client: &IpcClient) -> Result<()> {
    match command {
        System1Command::Status => {
            let metrics = client.system1_status().await?;
            print_system1_metrics(&metrics);
            Ok(())
        }
        System1Command::Train => {
            let metrics = client.system1_train().await?;
            println!("Modelo System-One reentrenado:");
            print_system1_metrics(&metrics);
            Ok(())
        }
    }
}

async fn handle_skill_command(command: SkillCommand, client: &IpcClient) -> Result<()> {
    match command {
        SkillCommand::List { status } => {
            let skills = client.skill_list(status).await?;
            if skills.is_empty() {
                println!("No hay skills registradas.");
                return Ok(());
            }
            for skill in &skills {
                print_skill_record(skill);
            }
            Ok(())
        }
        SkillCommand::Install { source_dir } => {
            let outcome = client.skill_install_local(source_dir).await?;
            print_skill_install_outcome("Skill local instalada en cuarentena", &outcome);
            Ok(())
        }
        SkillCommand::Download {
            url,
            sha256,
            allow_hosts,
        } => {
            let outcome = client.skill_download(url, sha256, allow_hosts).await?;
            print_skill_install_outcome("Skill descargada en cuarentena", &outcome);
            Ok(())
        }
        SkillCommand::Audit { name } => {
            let skill = client.skill_audit(name).await?;
            print_skill_record(&skill);
            if skill.scan_report.findings.is_empty() {
                println!("  Hallazgos: ninguno.");
            } else {
                println!("  Hallazgos ({}):", skill.scan_report.findings.len());
                for finding in &skill.scan_report.findings {
                    println!(
                        "    - [{}] {}: {}",
                        finding.severity, finding.code, finding.message
                    );
                }
            }
            Ok(())
        }
        SkillCommand::Approve { name, note } => handle_skill_decide(client, name, true, note).await,
        SkillCommand::Reject { name, note } => handle_skill_decide(client, name, false, note).await,
        SkillCommand::Run {
            name,
            input,
            session,
        } => {
            let out = client.skill_run(name, input, session).await?;
            if !out.output.is_empty() {
                println!("{}", out.output);
            }
            let fuel_info = out
                .fuel_consumed
                .map(|f| format!(", fuel={f}"))
                .unwrap_or_default();
            println!(
                "--- Skill `{}` ({}, exit={}, {} ms{fuel_info}) ---",
                out.skill_name, out.mode, out.exit_code, out.duration_ms
            );
            Ok(())
        }
        SkillCommand::Draft { repo, name, query } => {
            let outcome = client.skill_draft(repo, name, query).await?;
            print_skill_install_outcome("Borrador de skill generado en cuarentena", &outcome);
            Ok(())
        }
    }
}

async fn handle_skill_decide(
    client: &IpcClient,
    name: String,
    approve: bool,
    note: Option<String>,
) -> Result<()> {
    let outcome = client.skill_decide(name, approve, note).await?;
    println!(
        "Skill `{}` marcada como {}.",
        outcome.skill.manifest.name, outcome.skill.status
    );
    if let Some(metrics) = &outcome.system1_metrics {
        print_system1_metrics(metrics);
    }
    Ok(())
}

fn print_skill_install_outcome(heading: &str, outcome: &SkillInstallOutcome) {
    println!("{heading}:");
    print_skill_record(&outcome.skill);
    if let Some(prop_id) = &outcome.proposal_id {
        println!("  Propuesta Inbox asociada: {prop_id}");
    }
}

fn print_skill_record(skill: &SkillRecord) {
    let short_sha: String = skill.sha256.chars().take(12).collect();
    println!(
        "[{}] {} v{} | modo={} | veredicto={} (riesgo {}) | sha256={}...",
        skill.status.to_string().to_uppercase(),
        skill.manifest.name,
        skill.manifest.version,
        skill.manifest.execution_mode,
        skill.scan_report.verdict,
        skill.scan_report.risk_score,
        short_sha
    );
    println!("  Descripción: {}", skill.manifest.description);
    println!("  Directorio:  {}", skill.install_dir.display());
}

async fn handle_byoa_command(command: ByoaCommand, client: &IpcClient) -> Result<()> {
    match command {
        ByoaCommand::Presets => {
            let presets = client.byoa_presets().await?;
            if presets.is_empty() {
                println!("No hay presets BYOA configurados.");
                return Ok(());
            }
            for preset in presets {
                let status = if preset.available_on_host {
                    "DISPONIBLE"
                } else {
                    "NO DETECTADO"
                };
                println!(
                    "[{status}] {} ({}) | bin={} | {}",
                    preset.id, preset.display_name, preset.binary, preset.description
                );
            }
            Ok(())
        }
        ByoaCommand::Run {
            session_id,
            preset,
            binary,
            args,
            timeout,
            prompt,
        } => {
            let resolved_preset = resolve_byoa_preset(&preset, binary, args)?;
            let result = client
                .byoa_run(session_id, resolved_preset, prompt, timeout)
                .await?;
            if !result.output.is_empty() {
                println!("{}", result.output);
                println!();
            }
            println!(
                "--- BYOA `{}` (sesión {}, exit={}, {} ms, timeout={}, diff +{} -{}) ---",
                result.preset,
                result.session_id,
                result.exit_code,
                result.duration_ms,
                bool_si_no(result.timed_out),
                result.diff.total_additions,
                result.diff.total_deletions
            );
            Ok(())
        }
    }
}

fn resolve_byoa_preset(
    preset: &str,
    binary: Option<String>,
    args: Vec<String>,
) -> Result<ByoaPreset> {
    if preset.trim().eq_ignore_ascii_case("custom") {
        let Some(binary) = binary
            .map(|b| b.trim().to_string())
            .filter(|b| !b.is_empty())
        else {
            bail!("El preset `custom` requiere especificar `--binary <BIN>`.");
        };
        return Ok(ByoaPreset::Custom {
            binary,
            extra_args: args,
        });
    }
    if binary.is_some() || !args.is_empty() {
        bail!("Las opciones `--binary` y `--arg` solo pueden usarse con `--preset custom`.");
    }
    ByoaPreset::from_str(preset).map_err(Into::into)
}

async fn handle_fanout_command(command: FanoutCommand, client: &IpcClient) -> Result<()> {
    match command {
        FanoutCommand::Run {
            repo,
            prompt,
            candidates,
            allow_hosts,
            mut verify,
            verify_args,
            cleanup,
        } => {
            if verify.is_empty() && !verify_args.is_empty() {
                bail!("`--verify-arg` requiere especificar primero `--verify <COMANDO>`.");
            }
            verify.extend(verify_args);
            let parsed_candidates = candidates
                .iter()
                .map(|raw| parse_fanout_candidate(raw))
                .collect::<Result<Vec<_>>>()?;
            let spec = FanOutSpec {
                repo_path: repo,
                prompt,
                candidates: parsed_candidates,
                network_policy: network_policy_from_hosts(allow_hosts),
                verify_command: (!verify.is_empty()).then_some(verify),
                cleanup_worktrees: cleanup,
            };
            let report = client.fanout_run(spec).await?;
            println!(
                "Fan-Out {} completado en {} ms | Ganador: {}",
                report.run_id,
                report.total_duration_ms,
                report.winner_label.as_deref().unwrap_or("ninguno")
            );
            for cand in &report.candidates {
                let status = if cand.success { "OK" } else { "FALLO" };
                let verify_str = cand
                    .verify_exit_code
                    .map(|code| format!(", verify={code}"))
                    .unwrap_or_default();
                println!(
                    "  [{status}] {} | backend={} | score={} | sesión={} | rama={} | {} ms | {} tok | diff +{} -{}{verify_str}",
                    cand.label,
                    cand.backend,
                    cand.score,
                    cand.session_id,
                    cand.branch_name,
                    cand.duration_ms,
                    cand.total_tokens,
                    cand.diff.total_additions,
                    cand.diff.total_deletions
                );
                if let Some(err) = &cand.error {
                    println!("    Error: {err}");
                } else if !cand.final_response.trim().is_empty() {
                    println!("    Respuesta: {}", cand.final_response.trim());
                }
            }
            Ok(())
        }
    }
}

fn parse_fanout_candidate(raw: &str) -> Result<FanOutCandidateSpec> {
    let trimmed = raw.trim();
    let (label_raw, rest_raw) = if let Some((label, rest)) = trimmed.split_once('=') {
        (label, rest)
    } else if let Some((label, rest)) = trimmed.split_once(':') {
        (label, rest)
    } else {
        bail!("Candidato inválido '{raw}'. Usa `LABEL=MODEL[@PROFILE]` o `LABEL:MODEL[@PROFILE]`.");
    };

    let label = label_raw.trim();
    if label.is_empty() {
        bail!("La etiqueta del candidato '{raw}' no puede estar vacía.");
    }

    let (model_raw, profile) = if let Some((model_part, profile_part)) = rest_raw.rsplit_once('@') {
        let profile_trimmed = profile_part.trim();
        if profile_trimmed.is_empty() {
            bail!("Perfil vacío tras `@` en candidato '{raw}'.");
        }
        (model_part, CapabilityProfile::from_str(profile_trimmed)?)
    } else {
        (rest_raw, CapabilityProfile::default())
    };

    let model = model_raw.trim();
    if model.is_empty() {
        bail!("El modelo del candidato '{raw}' no puede estar vacío.");
    }

    Ok(FanOutCandidateSpec {
        label: label.to_string(),
        model: model.to_string(),
        profile,
        byoa_preset: None,
    })
}

fn network_policy_from_hosts(allow_hosts: Vec<String>) -> NetworkPolicy {
    if allow_hosts.is_empty() {
        NetworkPolicy::DenyAll
    } else {
        NetworkPolicy::Allowlist(allow_hosts)
    }
}

async fn handle_dag_command(command: DagCommand, client: &IpcClient) -> Result<()> {
    match command {
        DagCommand::Run { session_id, file } => {
            let pipeline_toml = std::fs::read_to_string(&file).with_context(|| {
                format!("No se pudo leer el archivo DAG TOML {}", file.display())
            })?;
            let report = client.dag_run(session_id, pipeline_toml).await?;
            let state_label = if report.succeeded { "OK" } else { "FALLO" };
            println!(
                "Pipeline `{}` [{state_label}] (run {}, sesión {}, {} ms)",
                report.pipeline_name, report.run_id, report.session_id, report.total_duration_ms
            );
            if !report.execution_order.is_empty() {
                println!("  Orden: {}", report.execution_order.join(" -> "));
            }
            for step in &report.steps {
                let cp = step
                    .checkpoint_id
                    .as_ref()
                    .map(|c| format!(", cp={c}"))
                    .unwrap_or_default();
                let code = step
                    .exit_code
                    .map(|c| format!(", exit={c}"))
                    .unwrap_or_default();
                println!(
                    "  - [{}] {} ({}, {} ms{code}{cp})",
                    step.status, step.step_id, step.kind, step.duration_ms
                );
                if let Some(err) = &step.error {
                    println!("      Error: {err}");
                } else if !step.output.trim().is_empty() {
                    println!("      Salida: {}", step.output.trim());
                }
            }
            Ok(())
        }
    }
}

async fn handle_diff_command(command: DiffCommand, client: &IpcClient) -> Result<()> {
    match command {
        DiffCommand::Annotate {
            session_id,
            file,
            line,
            comment,
        } => {
            let ann = client
                .diff_annotate(session_id, file, line, comment)
                .await?;
            println!(
                "Anotación `{}` registrada en {}:{} — {}",
                ann.id, ann.file_path, ann.line, ann.comment
            );
            Ok(())
        }
        DiffCommand::Annotations { session_id, all } => {
            let annotations = client.diff_annotations(session_id, !all).await?;
            if annotations.is_empty() {
                println!("No hay anotaciones de diff para la sesión {session_id}.");
                return Ok(());
            }
            for ann in annotations {
                let state = if ann.resolved {
                    "RESUELTA"
                } else {
                    "PENDIENTE"
                };
                println!(
                    "[{state}] {} | {}:{} | {}",
                    ann.id, ann.file_path, ann.line, ann.comment
                );
            }
            Ok(())
        }
        DiffCommand::Review { session_id } => {
            let outcome = client.diff_review_send(session_id).await?;
            if !outcome.response.is_empty() {
                println!("{}", outcome.response);
                println!();
            }
            println!(
                "--- Revisión de diff completada (sesión {}, {} anotaciones resueltas, diff +{} -{}) ---",
                outcome.session_id,
                outcome.annotations_resolved,
                outcome.diff.total_additions,
                outcome.diff.total_deletions
            );
            Ok(())
        }
    }
}

async fn handle_mcp_command(command: McpCommand, client: &IpcClient) -> Result<()> {
    match command {
        McpCommand::Stdio => {
            run_mcp_stdio_bridge(client, tokio::io::stdin(), tokio::io::stdout()).await
        }
    }
}

async fn run_mcp_stdio_bridge<R, W>(client: &IpcClient, reader: R, mut writer: W) -> Result<()>
where
    R: tokio::io::AsyncRead + Unpin,
    W: tokio::io::AsyncWrite + Unpin,
{
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let mut lines = BufReader::new(reader).lines();
    while let Some(line) = lines
        .next_line()
        .await
        .context("Error leyendo línea JSON-RPC MCP desde stdin")?
    {
        if line.trim().is_empty() {
            continue;
        }
        if let Some(resp_line) = client.mcp_request(line).await? {
            writer
                .write_all(resp_line.as_bytes())
                .await
                .context("Error escribiendo respuesta MCP en stdout")?;
            if !resp_line.ends_with('\n') {
                writer
                    .write_all(b"\n")
                    .await
                    .context("Error escribiendo salto de línea MCP en stdout")?;
            }
            writer
                .flush()
                .await
                .context("Error haciendo flush de stdout MCP")?;
        }
    }
    Ok(())
}

async fn handle_design_command(command: DesignCommand, client: &IpcClient) -> Result<()> {
    match command {
        DesignCommand::Targets { cdp_url } => {
            let targets = client.design_targets(cdp_url).await?;
            if targets.is_empty() {
                println!("No se encontraron objetivos CDP disponibles.");
                return Ok(());
            }
            for target in targets {
                println!(
                    "[{}] {} | {} | id={}",
                    target.target_type, target.title, target.url, target.id
                );
                if let Some(ws) = target.websocket_debugger_url {
                    println!("  ws_url: {ws}");
                }
            }
            Ok(())
        }
        DesignCommand::Inspect {
            ws_url,
            selector,
            session,
            instruction,
        } => {
            let (snapshot, prompt_response) = client
                .design_inspect(ws_url, selector, session, instruction)
                .await?;
            println!(
                "Snapshot DOM <{}> ({}) en {} [{}]",
                snapshot.tag_name, snapshot.selector, snapshot.page_url, snapshot.page_title
            );
            println!(
                "  Capturado: {}",
                snapshot.captured_at.format("%Y-%m-%d %H:%M:%S UTC")
            );
            if let Some(bbox) = snapshot.bounding_box {
                println!(
                    "  BBox:      x={}, y={}, {}x{}",
                    bbox.x, bbox.y, bbox.width, bbox.height
                );
            }
            if !snapshot.computed_styles.is_empty() {
                println!("  Estilos computados:");
                for (prop, val) in &snapshot.computed_styles {
                    println!("    - {prop}: {val}");
                }
            }
            println!("  HTML:\n{}", snapshot.outer_html);
            if let Some(response) = prompt_response {
                println!();
                println!("--- Respuesta de sesión ---");
                println!("{response}");
            }
            Ok(())
        }
    }
}

async fn handle_connector_command(command: ConnectorCommand, client: &IpcClient) -> Result<()> {
    match command {
        ConnectorCommand::List {
            provider,
            target,
            secret,
            api_base,
            limit,
        } => {
            let issues = client
                .connector_list_issues(provider, target, secret, api_base, limit)
                .await?;
            if issues.is_empty() {
                println!("No se encontraron incidencias.");
                return Ok(());
            }
            for issue in &issues {
                let labels = if issue.labels.is_empty() {
                    String::new()
                } else {
                    format!(" | labels=[{}]", issue.labels.join(", "))
                };
                println!(
                    "[{}] {} ({}) | {} | {}{labels}",
                    issue.provider, issue.number_or_key, issue.state, issue.title, issue.url
                );
            }
            Ok(())
        }
        ConnectorCommand::Fetch {
            provider,
            target,
            issue,
            secret,
            api_base,
            session,
        } => {
            let fetched = client
                .connector_fetch_issue(provider, target, issue, secret, api_base)
                .await?;
            print_external_issue(&fetched);
            if let Some(sid) = session {
                let prompt = format_issue_prompt(&fetched);
                let outcome = client.send_prompt(sid, prompt).await?;
                println!();
                print_prompt_outcome(&outcome);
            }
            Ok(())
        }
        ConnectorCommand::Comment {
            provider,
            target,
            issue,
            body,
            secret,
            api_base,
        } => {
            let result = client
                .connector_comment(provider, target, issue, body, secret, api_base)
                .await?;
            println!(
                "Comentario {} publicado en {} {}.",
                result.comment_id, result.provider, result.issue_ref
            );
            if let Some(url) = result.url {
                println!("  URL: {url}");
            }
            Ok(())
        }
    }
}

async fn handle_remote_command(command: RemoteCommand, client: &IpcClient) -> Result<()> {
    match command {
        RemoteCommand::Status => {
            let status = client.remote_status().await?;
            println!("Estado remoto E2EE:");
            println!(
                "  Gateway TCP:      {}",
                status.gateway_bind.as_deref().unwrap_or("deshabilitado")
            );
            println!("  Fingerprint SHA:  {}", status.fingerprint_sha256);
            println!("  Clave pública:    {}", status.server_pubkey_b64);
            println!("  Emparejados:      {}", status.paired_devices);
            println!("  Activos:          {}", status.active_devices);
            println!("  Alertas pend.:    {}", status.pending_alerts);
            Ok(())
        }
        RemoteCommand::PairStart { ttl_secs } => {
            let ticket = client.remote_start_pairing(ttl_secs).await?;
            println!("Ticket de emparejamiento E2EE generado:");
            println!("  Código:           {}", ticket.pairing_code);
            println!("  Fingerprint SHA:  {}", ticket.fingerprint_sha256);
            println!("  Clave servidor:   {}", ticket.server_pubkey_b64);
            println!("  URI:              {}", ticket.pairing_uri);
            println!(
                "  Expira:           {}",
                ticket.expires_at.format("%Y-%m-%d %H:%M:%S UTC")
            );
            Ok(())
        }
        RemoteCommand::PairComplete { code, name, pubkey } => {
            let device = client.remote_complete_pairing(code, name, pubkey).await?;
            println!("Dispositivo remoto emparejado:");
            print_paired_device(&device);
            Ok(())
        }
        RemoteCommand::Devices => {
            let devices = client.remote_list_devices().await?;
            if devices.is_empty() {
                println!("No hay dispositivos remotos emparejados.");
                return Ok(());
            }
            for device in &devices {
                print_paired_device(device);
            }
            Ok(())
        }
        RemoteCommand::Revoke { device_id } => {
            let revoked_id = client.remote_revoke_device(device_id).await?;
            println!("Dispositivo remoto `{revoked_id}` revocado.");
            Ok(())
        }
        RemoteCommand::Alerts => {
            let alerts = client.remote_list_alerts().await?;
            if alerts.is_empty() {
                println!("No hay alertas remotas registradas.");
                return Ok(());
            }
            for alert in alerts {
                let prop = alert
                    .proposal_id
                    .as_deref()
                    .map(|p| format!(" | propuesta={p}"))
                    .unwrap_or_default();
                println!(
                    "[{}] {} | {} | {}{prop}",
                    alert.severity.to_string().to_uppercase(),
                    alert.id,
                    alert.title,
                    alert.created_at.format("%Y-%m-%d %H:%M:%S UTC")
                );
                println!("  {}", alert.summary);
            }
            Ok(())
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_desktop_command(
    socket_path: &Path,
    path: Option<PathBuf>,
    model: String,
    bind: String,
    token: Option<String>,
    no_open: bool,
    install_desktop: bool,
    web: bool,
    native: bool,
) -> Result<()> {
    let bin = resolve_corvus_desktop_binary();
    let mut cmd = Command::new(&bin);
    cmd.arg("--socket")
        .arg(socket_path)
        .arg("--model")
        .arg(&model)
        .arg("--bind")
        .arg(&bind);
    if let Some(tok) = token {
        cmd.arg("--token").arg(tok);
    }
    if no_open {
        cmd.arg("--no-open");
    }
    if install_desktop {
        cmd.arg("--install-desktop");
    }
    if web {
        cmd.arg("--web");
    }
    if native {
        cmd.arg("--native");
    }
    if let Some(target_path) = path {
        cmd.arg(target_path);
    }
    if !web
        && !native
        && !install_desktop
        && !no_open
        && std::env::var_os("WEBKIT_DISABLE_DMABUF_RENDERER").is_none()
        && std::env::var("CORVUS_WEBKIT_GPU").as_deref() != Ok("1")
    {
        cmd.env("WEBKIT_DISABLE_DMABUF_RENDERER", "1");
    }
    let status = cmd.status().with_context(|| {
        format!(
            "No se pudo iniciar `corvus-desktop` ({}). Asegúrate de que esté compilado junto a `corvus` o en PATH.",
            bin.display()
        )
    })?;

    if !status.success() {
        bail!("`corvus-desktop` terminó con estado de error {status}");
    }
    Ok(())
}

fn print_prompt_outcome(outcome: &PromptOutcome) {
    println!("{}", outcome.response);
    println!();
    println!(
        "--- Resumen del turno (sesión {}, {} iteraciones, {} tokens, diff +{} -{}) ---",
        outcome.session_id,
        outcome.iterations,
        outcome.total_tokens,
        outcome.diff.total_additions,
        outcome.diff.total_deletions
    );
    if let Some(breaker) = &outcome.tripped_breaker {
        println!("AVISO Circuit Breaker activado: {breaker}");
    }
}

fn print_external_issue(issue: &ExternalIssue) {
    println!(
        "[{}] {} ({}) | estado={} | {}",
        issue.provider, issue.number_or_key, issue.id, issue.state, issue.title
    );
    println!("  URL:       {}", issue.url);
    if let Some(author) = &issue.author {
        println!("  Autor:     {author}");
    }
    if !issue.labels.is_empty() {
        println!("  Etiquetas: {}", issue.labels.join(", "));
    }
    if !issue.body.trim().is_empty() {
        println!("  Cuerpo:\n{}", issue.body);
    }
}

fn format_issue_prompt(issue: &ExternalIssue) -> String {
    let labels = if issue.labels.is_empty() {
        "ninguna".to_string()
    } else {
        issue.labels.join(", ")
    };
    format!(
        "Analiza la siguiente incidencia externa ({} {}):\nTítulo: {}\nEstado: {}\nEtiquetas: {}\nURL: {}\n\nDescripción:\n{}",
        issue.provider,
        issue.number_or_key,
        issue.title,
        issue.state,
        labels,
        issue.url,
        issue.body
    )
}

fn print_paired_device(device: &PairedDeviceInfo) {
    let state = if device.revoked { "REVOCADO" } else { "ACTIVO" };
    println!(
        "[{state}] {} ({}) | last_seq={} | emparejado={}",
        device.name,
        device.device_id,
        device.last_seq,
        device.paired_at.format("%Y-%m-%d %H:%M:%S UTC")
    );
    println!("  pubkey: {}", device.public_key_b64);
}

fn print_memory_node(node: &corvus_core::MemoryNodeSummary) {
    let scope = match node.scope {
        MemoryScope::Global => "global".to_string(),
        MemoryScope::Project(pid) => format!("project({pid})"),
    };
    println!(
        "- {} | {} | vista={} | score={:.3}",
        node.id, scope, node.view, node.score
    );
    println!("  Título:  {}", node.title);
    println!("  Resumen: {}", node.short_summary);
    if let Some(body) = &node.body
        && !body.trim().is_empty()
        && body != &node.short_summary
    {
        println!("  Cuerpo:  {body}");
    }
}

fn print_system1_metrics(metrics: &SystemOneMetrics) {
    println!(
        "System-One v{} | decisiones={} | ejemplos_etiquetados={} | accuracy={:.1}% | brier={:.3}",
        metrics.model_version,
        metrics.total_decisions,
        metrics.labeled_examples,
        metrics.accuracy * 100.0,
        metrics.brier_score
    );
}

fn read_secret_from_stdin(name: &str, value_stdin: bool) -> Result<String> {
    let raw = if value_stdin {
        let mut buf = String::new();
        io::stdin()
            .read_to_string(&mut buf)
            .context("Error leyendo el secreto desde stdin")?;
        buf
    } else {
        eprint!("Introduce el valor del secreto `{name}` (y pulsa Enter): ");
        io::stderr()
            .flush()
            .context("Error vaciando stderr al solicitar secreto")?;
        let mut line = String::new();
        io::stdin()
            .read_line(&mut line)
            .context("Error leyendo la línea del secreto desde stdin")?;
        line
    };

    let trimmed = raw.trim_end_matches(['\r', '\n']).to_string();
    if trimmed.is_empty() {
        bail!("El valor del secreto `{name}` no puede estar vacío.");
    }
    Ok(trimmed)
}

fn resolve_sibling_binary(binary_name: &str) -> PathBuf {
    if let Ok(exe) = std::env::current_exe()
        && let Some(parent) = exe.parent()
    {
        let sibling = parent.join(binary_name);
        if sibling.is_file() {
            return sibling;
        }
    }
    PathBuf::from(binary_name)
}

fn resolve_corvusd_binary() -> PathBuf {
    resolve_sibling_binary("corvusd")
}

fn resolve_corvus_desktop_binary() -> PathBuf {
    resolve_sibling_binary("corvus-desktop")
}

fn bool_si_no(value: bool) -> &'static str {
    if value { "sí" } else { "no" }
}

fn print_session_summary(s: &corvus_core::SessionSummary) {
    let net = match &s.network_policy {
        NetworkPolicy::DenyAll => "DENY_ALL".to_string(),
        NetworkPolicy::Allowlist(hosts) => format!("ALLOWLIST({})", hosts.join(", ")),
    };
    println!("Sesión:   {}", s.session_id);
    println!("  Estado:   {:?}", s.status);
    println!("  Rama:     {}", s.branch_name);
    println!("  Modelo:   {} ({})", s.model, s.profile);
    println!("  Red:      {net}");
    println!("  Repo:     {}", s.repo_path.display());
    println!("  Worktree: {}", s.worktree_path.display());
    println!(
        "  Creada:   {}",
        s.created_at.format("%Y-%m-%d %H:%M:%S UTC")
    );
}

fn describe_event(event: &AgentEvent) -> String {
    match event {
        AgentEvent::SessionCreated {
            repo_path,
            model,
            profile,
        } => format!(
            "SessionCreated repo={} model={model} profile={profile}",
            repo_path.display()
        ),
        AgentEvent::WorktreePrepared {
            worktree_path,
            branch_name,
        } => format!(
            "WorktreePrepared branch={branch_name} path={}",
            worktree_path.display()
        ),
        AgentEvent::CheckpointCreated {
            checkpoint_id,
            label,
            tree_hash,
        } => format!("CheckpointCreated id={checkpoint_id} label={label} tree={tree_hash}"),
        AgentEvent::PromptSubmitted { prompt } => format!("PromptSubmitted: {prompt}"),
        AgentEvent::LlmTurnStarted {
            iteration,
            model,
            estimated_tokens,
        } => format!("LlmTurnStarted iter={iteration} model={model} est_tokens={estimated_tokens}"),
        AgentEvent::AgentThinking { iteration, content } => {
            format!("AgentThinking iter={iteration}: {content}")
        }
        AgentEvent::ToolCallRequested {
            tool_name,
            arguments_preview,
        } => format!("ToolCallRequested {tool_name}({arguments_preview})"),
        AgentEvent::ToolCallCompleted {
            tool_name,
            success,
            output_preview,
        } => format!("ToolCallCompleted {tool_name} success={success}: {output_preview}"),
        AgentEvent::ToolCallBlocked { tool_name, reason } => {
            format!("ToolCallBlocked {tool_name}: {reason}")
        }
        AgentEvent::AssistantMessage {
            content,
            tokens_used,
        } => format!("AssistantMessage ({tokens_used} tok): {content}"),
        AgentEvent::DiffUpdated {
            files_changed,
            total_additions,
            total_deletions,
        } => format!("DiffUpdated files={files_changed} +{total_additions} -{total_deletions}"),
        AgentEvent::CheckpointRolledBack { checkpoint_id } => {
            format!("CheckpointRolledBack id={checkpoint_id}")
        }
        AgentEvent::CircuitBreakerTriggered { reason } => {
            format!("CircuitBreakerTriggered: {reason}")
        }
        AgentEvent::SessionFinished { status } => format!("SessionFinished status={status:?}"),
        AgentEvent::ErrorOccurred { message } => format!("ErrorOccurred: {message}"),
        AgentEvent::MemoryRetrieved {
            nodes_count,
            views,
            used_summaries_only,
        } => {
            let views_str: Vec<String> = views.iter().map(ToString::to_string).collect();
            format!(
                "MemoryRetrieved nodes={nodes_count} views=[{}] summaries_only={used_summaries_only}",
                views_str.join(",")
            )
        }
        AgentEvent::MemoryRecorded {
            node_id,
            layer,
            is_global,
        } => {
            let scope = if *is_global { "global" } else { "project" };
            format!("MemoryRecorded id={node_id} layer={layer} scope={scope}")
        }
        AgentEvent::InboxProposalCreated {
            proposal_id,
            kind,
            title,
        } => format!("InboxProposalCreated id={proposal_id} kind={kind} title={title}"),
        AgentEvent::InboxProposalDecided {
            proposal_id,
            approved,
        } => {
            let decision = if *approved { "approved" } else { "rejected" };
            format!("InboxProposalDecided id={proposal_id} decision={decision}")
        }
        AgentEvent::SystemOneTrained {
            labeled_examples,
            accuracy_pct,
        } => format!("SystemOneTrained examples={labeled_examples} accuracy={accuracy_pct}%"),
        AgentEvent::SkillQuarantined {
            name,
            version,
            risk_score,
        } => format!("SkillQuarantined name={name} version={version} risk_score={risk_score}"),
        AgentEvent::SkillStatusChanged { name, status } => {
            format!("SkillStatusChanged name={name} status={status}")
        }
        AgentEvent::SkillExecuted {
            name,
            mode,
            success,
        } => format!("SkillExecuted name={name} mode={mode} success={success}"),
        AgentEvent::ByoaExecuted {
            preset,
            exit_code,
            duration_ms,
        } => {
            format!("ByoaExecuted preset={preset} exit_code={exit_code} duration_ms={duration_ms}")
        }
        AgentEvent::FanOutCompleted {
            run_id,
            candidates,
            winner,
        } => format!(
            "FanOutCompleted run_id={run_id} candidates={candidates} winner={}",
            winner.as_deref().unwrap_or("none")
        ),
        AgentEvent::DagStepFinished {
            pipeline,
            step_id,
            status,
        } => format!("DagStepFinished pipeline={pipeline} step={step_id} status={status}"),
        AgentEvent::DiffAnnotated { file_path, line } => {
            format!("DiffAnnotated {file_path}:{line}")
        }
        AgentEvent::DesignContextCaptured { selector, page_url } => {
            format!("DesignContextCaptured selector={selector} url={page_url}")
        }
        AgentEvent::ExternalIssueImported {
            provider,
            issue_ref,
        } => {
            format!("ExternalIssueImported provider={provider} issue={issue_ref}")
        }
        AgentEvent::RemoteInboxDecided {
            device_id,
            proposal_id,
            approved,
        } => {
            let decision = if *approved { "approved" } else { "rejected" };
            format!(
                "RemoteInboxDecided device={device_id} proposal={proposal_id} decision={decision}"
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::doctor::{CheckItem, DoctorReport, format_doctor_report};
    use corvus_core::{
        DagStepStatus, InboxProposalKind, IpcPayload, IpcRequest, IpcResponse, SkillExecutionMode,
    };

    #[test]
    fn cli_parses_global_flags_and_daemon_subcommands() {
        let cli = Cli::try_parse_from([
            "corvus",
            "--socket",
            "/tmp/custom.sock",
            "--ollama-url",
            "http://127.0.0.1:11435",
            "daemon",
            "start",
            "--db",
            "/tmp/corvusd.db",
            "--vault",
            "/tmp/corvus-vault",
            "--skills-dir",
            "/tmp/corvus-skills",
            "--remote-bind",
            "127.0.0.1:8787",
        ])
        .unwrap();

        assert_eq!(cli.socket, Some(PathBuf::from("/tmp/custom.sock")));
        assert_eq!(cli.ollama_url.as_deref(), Some("http://127.0.0.1:11435"));
        match cli.command {
            Commands::Daemon {
                command:
                    DaemonCommand::Start {
                        db,
                        vault,
                        skills_dir,
                        remote_bind,
                    },
            } => {
                assert_eq!(db, Some(PathBuf::from("/tmp/corvusd.db")));
                assert_eq!(vault, Some(PathBuf::from("/tmp/corvus-vault")));
                assert_eq!(skills_dir, Some(PathBuf::from("/tmp/corvus-skills")));
                assert_eq!(remote_bind.as_deref(), Some("127.0.0.1:8787"));
            }
            other => panic!("comando inesperado: {other:?}"),
        }

        let default_start = Cli::try_parse_from(["corvus", "daemon", "start"]).unwrap();
        assert!(matches!(
            default_start.command,
            Commands::Daemon {
                command: DaemonCommand::Start {
                    db: None,
                    vault: None,
                    skills_dir: None,
                    remote_bind: None,
                }
            }
        ));
    }

    #[test]
    fn cli_parses_session_create_defaults_and_allow_hosts() {
        let default_cli =
            Cli::try_parse_from(["corvus", "session", "create", "--repo", "/tmp/mi-repo"]).unwrap();
        match default_cli.command {
            Commands::Session {
                command:
                    SessionCommand::Create {
                        repo,
                        branch,
                        model,
                        profile,
                        allow_hosts,
                    },
            } => {
                assert_eq!(repo, PathBuf::from("/tmp/mi-repo"));
                assert_eq!(branch, None);
                assert_eq!(model, "gemma4:e4b-it-qat");
                assert_eq!(profile, CapabilityProfile::LocalCompact);
                assert!(allow_hosts.is_empty());
            }
            other => panic!("comando inesperado: {other:?}"),
        }

        let custom_cli = Cli::try_parse_from([
            "corvus",
            "session",
            "create",
            "--repo",
            "/tmp/mi-repo",
            "--branch",
            "feat/segura",
            "--model",
            "qwen2.5-coder:14b",
            "--profile",
            "local-medium",
            "--allow-host",
            "crates.io",
            "--allow-host",
            "github.com",
        ])
        .unwrap();
        match custom_cli.command {
            Commands::Session {
                command:
                    SessionCommand::Create {
                        branch,
                        model,
                        profile,
                        allow_hosts,
                        ..
                    },
            } => {
                assert_eq!(branch.as_deref(), Some("feat/segura"));
                assert_eq!(model, "qwen2.5-coder:14b");
                assert_eq!(profile, CapabilityProfile::LocalMedium);
                assert_eq!(allow_hosts, vec!["crates.io", "github.com"]);
            }
            other => panic!("comando inesperado: {other:?}"),
        }
    }

    #[test]
    fn cli_parses_session_operations_vault_and_tui() {
        let sid = SessionId::new();
        let sid_str = sid.to_string();

        let prompt_cli = Cli::try_parse_from([
            "corvus",
            "session",
            "prompt",
            &sid_str,
            "añade tests unitarios",
        ])
        .unwrap();
        assert!(matches!(
            prompt_cli.command,
            Commands::Session {
                command: SessionCommand::Prompt { session_id, .. }
            } if session_id == sid
        ));

        let events_cli = Cli::try_parse_from(["corvus", "session", "events", &sid_str]).unwrap();
        assert!(matches!(
            events_cli.command,
            Commands::Session {
                command: SessionCommand::Events { limit: 50, .. }
            }
        ));

        let close_cli =
            Cli::try_parse_from(["corvus", "session", "close", &sid_str, "--keep-worktree"])
                .unwrap();
        assert!(matches!(
            close_cli.command,
            Commands::Session {
                command: SessionCommand::Close {
                    keep_worktree: true,
                    ..
                }
            }
        ));

        let vault_cli = Cli::try_parse_from([
            "corvus",
            "vault",
            "set",
            "GITHUB_TOKEN",
            "--hosts",
            "api.github.com,github.com",
            "--value-stdin",
        ])
        .unwrap();
        match vault_cli.command {
            Commands::Vault {
                command:
                    VaultCommand::Set {
                        name,
                        hosts,
                        value_stdin,
                    },
            } => {
                assert_eq!(name, "GITHUB_TOKEN");
                assert_eq!(hosts, vec!["api.github.com", "github.com"]);
                assert!(value_stdin);
            }
            other => panic!("comando inesperado: {other:?}"),
        }

        let tui_cli =
            Cli::try_parse_from(["corvus", "tui", "--model", "gemma4:e4b-it-qat"]).unwrap();
        assert!(matches!(
            tui_cli.command,
            Commands::Tui { model } if model == "gemma4:e4b-it-qat"
        ));
    }

    #[test]
    fn cli_rejects_vault_set_without_hosts() {
        let parsed = Cli::try_parse_from(["corvus", "vault", "set", "API_KEY"]);
        assert!(parsed.is_err());
    }

    #[test]
    fn doctor_report_formatting_displays_checks_and_models() {
        let report = DoctorReport {
            checks: vec![
                CheckItem {
                    name: "Git".to_string(),
                    ok: true,
                    detail: "git version 2.53.0".to_string(),
                },
                CheckItem {
                    name: "Sandbox bwrap".to_string(),
                    ok: true,
                    detail: "bubblewrap 0.11.1 (prueba aislada OK: corvus-ok)".to_string(),
                },
            ],
            models: vec!["gemma4:e4b-it-qat".to_string()],
        };

        let text = format_doctor_report(&report);
        assert!(text.contains("[OK]"));
        assert!(text.contains("Git"));
        assert!(text.contains("Sandbox bwrap"));
        assert!(text.contains("gemma4:e4b-it-qat  [recomendado por defecto]"));
        assert!(text.contains("Resumen: 2/2 comprobaciones correctas."));
    }

    #[test]
    fn cli_parses_memory_subcommands() {
        let add_cli = Cli::try_parse_from([
            "corvus",
            "memory",
            "add",
            "--repo",
            "/tmp/repo-a",
            "--global",
            "--view",
            "causal",
            "--layer",
            "procedural",
            "--title",
            "Regla bwrap",
            "--summary",
            "Usar --unshare-net",
            "--body",
            "Aislamiento de red estricto",
            "--tag",
            "sandbox",
            "--tag",
            "linux",
        ])
        .unwrap();
        match add_cli.command {
            Commands::Memory {
                command:
                    MemoryCommand::Add {
                        repo,
                        global,
                        view,
                        layer,
                        title,
                        summary,
                        body,
                        tags,
                    },
            } => {
                assert_eq!(repo, Some(PathBuf::from("/tmp/repo-a")));
                assert!(global);
                assert_eq!(view, GraphView::Causal);
                assert_eq!(layer, MemoryLayer::Procedural);
                assert_eq!(title, "Regla bwrap");
                assert_eq!(summary, "Usar --unshare-net");
                assert_eq!(body.as_deref(), Some("Aislamiento de red estricto"));
                assert_eq!(tags, vec!["sandbox", "linux"]);
            }
            other => panic!("comando inesperado: {other:?}"),
        }

        let add_defaults = Cli::try_parse_from([
            "corvus",
            "memory",
            "add",
            "--title",
            "Nota",
            "--summary",
            "Resumen",
        ])
        .unwrap();
        match add_defaults.command {
            Commands::Memory {
                command:
                    MemoryCommand::Add {
                        repo,
                        global,
                        view,
                        layer,
                        body,
                        tags,
                        ..
                    },
            } => {
                assert_eq!(repo, None);
                assert!(!global);
                assert_eq!(view, GraphView::Semantic);
                assert_eq!(layer, MemoryLayer::Semantic);
                assert_eq!(body, None);
                assert!(tags.is_empty());
            }
            other => panic!("comando inesperado: {other:?}"),
        }

        let query_cli = Cli::try_parse_from([
            "corvus",
            "memory",
            "query",
            "--repo",
            "/tmp/repo-a",
            "errores tokio",
            "--view",
            "temporal",
            "--view",
            "causal",
            "--max-nodes",
            "6",
            "--include-global",
            "false",
        ])
        .unwrap();
        match query_cli.command {
            Commands::Memory {
                command:
                    MemoryCommand::Query {
                        repo,
                        query,
                        views,
                        max_nodes,
                        include_global,
                    },
            } => {
                assert_eq!(repo, PathBuf::from("/tmp/repo-a"));
                assert_eq!(query, "errores tokio");
                assert_eq!(views, vec![GraphView::Temporal, GraphView::Causal]);
                assert_eq!(max_nodes, Some(6));
                assert!(!include_global);
            }
            other => panic!("comando inesperado: {other:?}"),
        }

        let query_default_global = Cli::try_parse_from([
            "corvus",
            "memory",
            "query",
            "--repo",
            "/tmp/repo-a",
            "arquitectura",
        ])
        .unwrap();
        assert!(matches!(
            query_default_global.command,
            Commands::Memory {
                command: MemoryCommand::Query {
                    include_global: true,
                    max_nodes: None,
                    ..
                }
            }
        ));

        let correct_cli = Cli::try_parse_from([
            "corvus",
            "memory",
            "correct",
            "--repo",
            "/tmp/repo-a",
            "node-42",
            "--title",
            "Nuevo enfoque",
            "--summary",
            "Usar Tokio Mutex",
            "--reason",
            "Evita bloqueo entre awaits",
        ])
        .unwrap();
        match correct_cli.command {
            Commands::Memory {
                command:
                    MemoryCommand::Correct {
                        repo,
                        target_node_id,
                        title,
                        summary,
                        body,
                        reason,
                    },
            } => {
                assert_eq!(repo, PathBuf::from("/tmp/repo-a"));
                assert_eq!(target_node_id, "node-42");
                assert_eq!(title, "Nuevo enfoque");
                assert_eq!(summary, "Usar Tokio Mutex");
                assert_eq!(body, None);
                assert_eq!(reason, "Evita bloqueo entre awaits");
            }
            other => panic!("comando inesperado: {other:?}"),
        }

        let stats_cli =
            Cli::try_parse_from(["corvus", "memory", "stats", "--repo", "/tmp/repo-a"]).unwrap();
        assert!(matches!(
            stats_cli.command,
            Commands::Memory {
                command: MemoryCommand::Stats { repo: Some(_) }
            }
        ));

        let sync_cli = Cli::try_parse_from(["corvus", "memory", "sync"]).unwrap();
        assert!(matches!(
            sync_cli.command,
            Commands::Memory {
                command: MemoryCommand::Sync
            }
        ));
    }

    #[test]
    fn cli_parses_inbox_and_system1_subcommands() {
        let list_default = Cli::try_parse_from(["corvus", "inbox", "list"]).unwrap();
        assert!(matches!(
            list_default.command,
            Commands::Inbox {
                command: InboxCommand::List { all: false }
            }
        ));

        let list_all = Cli::try_parse_from(["corvus", "inbox", "list", "--all"]).unwrap();
        assert!(matches!(
            list_all.command,
            Commands::Inbox {
                command: InboxCommand::List { all: true }
            }
        ));

        let approve = Cli::try_parse_from([
            "corvus",
            "inbox",
            "approve",
            "prop-9",
            "--note",
            "verificado",
        ])
        .unwrap();
        match approve.command {
            Commands::Inbox {
                command: InboxCommand::Approve { proposal_id, note },
            } => {
                assert_eq!(proposal_id, "prop-9");
                assert_eq!(note.as_deref(), Some("verificado"));
            }
            other => panic!("comando inesperado: {other:?}"),
        }

        let reject =
            Cli::try_parse_from(["corvus", "inbox", "reject", "prop-10", "--note", "ruido"])
                .unwrap();
        match reject.command {
            Commands::Inbox {
                command: InboxCommand::Reject { proposal_id, note },
            } => {
                assert_eq!(proposal_id, "prop-10");
                assert_eq!(note.as_deref(), Some("ruido"));
            }
            other => panic!("comando inesperado: {other:?}"),
        }

        let s1_status = Cli::try_parse_from(["corvus", "system1", "status"]).unwrap();
        assert!(matches!(
            s1_status.command,
            Commands::System1 {
                command: System1Command::Status
            }
        ));

        let s1_train = Cli::try_parse_from(["corvus", "system1", "train"]).unwrap();
        assert!(matches!(
            s1_train.command,
            Commands::System1 {
                command: System1Command::Train
            }
        ));
    }

    #[test]
    fn describe_event_formats_hito2_variants() {
        let retrieved = describe_event(&AgentEvent::MemoryRetrieved {
            nodes_count: 3,
            views: vec![GraphView::Semantic, GraphView::Causal],
            used_summaries_only: true,
        });
        assert!(retrieved.contains("MemoryRetrieved"));
        assert!(retrieved.contains("nodes=3"));
        assert!(retrieved.contains("semantic,causal"));

        let recorded = describe_event(&AgentEvent::MemoryRecorded {
            node_id: "n-1".to_string(),
            layer: MemoryLayer::Episodic,
            is_global: false,
        });
        assert!(recorded.contains("MemoryRecorded"));
        assert!(recorded.contains("layer=episodic"));
        assert!(recorded.contains("scope=project"));

        let created = describe_event(&AgentEvent::InboxProposalCreated {
            proposal_id: "p-7".to_string(),
            kind: InboxProposalKind::CandidateRule,
            title: "Regla CLI".to_string(),
        });
        assert!(created.contains("InboxProposalCreated"));
        assert!(created.contains("kind=candidate_rule"));

        let decided = describe_event(&AgentEvent::InboxProposalDecided {
            proposal_id: "p-7".to_string(),
            approved: true,
        });
        assert!(decided.contains("InboxProposalDecided"));
        assert!(decided.contains("decision=approved"));

        let trained = describe_event(&AgentEvent::SystemOneTrained {
            labeled_examples: 12,
            accuracy_pct: 91,
        });
        assert!(trained.contains("SystemOneTrained"));
        assert!(trained.contains("examples=12"));
        assert!(trained.contains("accuracy=91%"));
    }

    #[test]
    fn cli_parses_skill_subcommands() {
        let sid = SessionId::new();
        let sid_str = sid.to_string();

        let list =
            Cli::try_parse_from(["corvus", "skill", "list", "--status", "quarantined"]).unwrap();
        assert!(matches!(
            list.command,
            Commands::Skill {
                command: SkillCommand::List {
                    status: Some(SkillStatus::Quarantined)
                }
            }
        ));

        let install =
            Cli::try_parse_from(["corvus", "skill", "install", "/tmp/skills/audit"]).unwrap();
        assert!(matches!(
            install.command,
            Commands::Skill {
                command: SkillCommand::Install { source_dir }
            } if source_dir == Path::new("/tmp/skills/audit")
        ));

        let download = Cli::try_parse_from([
            "corvus",
            "skill",
            "download",
            "--url",
            "https://example.com/skill.tgz",
            "--sha256",
            "abc123",
            "--allow-host",
            "example.com",
            "--allow-host",
            "cdn.example.com",
        ])
        .unwrap();
        match download.command {
            Commands::Skill {
                command:
                    SkillCommand::Download {
                        url,
                        sha256,
                        allow_hosts,
                    },
            } => {
                assert_eq!(url, "https://example.com/skill.tgz");
                assert_eq!(sha256, "abc123");
                assert_eq!(allow_hosts, vec!["example.com", "cdn.example.com"]);
            }
            other => panic!("comando inesperado: {other:?}"),
        }

        let audit = Cli::try_parse_from(["corvus", "skill", "audit", "rust-audit"]).unwrap();
        assert!(matches!(
            audit.command,
            Commands::Skill {
                command: SkillCommand::Audit { name }
            } if name == "rust-audit"
        ));

        let approve = Cli::try_parse_from([
            "corvus",
            "skill",
            "approve",
            "rust-audit",
            "--note",
            "segura",
        ])
        .unwrap();
        assert!(matches!(
            approve.command,
            Commands::Skill {
                command: SkillCommand::Approve { name, note: Some(n) }
            } if name == "rust-audit" && n == "segura"
        ));

        let reject =
            Cli::try_parse_from(["corvus", "skill", "reject", "bad-skill", "--note", "riesgo"])
                .unwrap();
        assert!(matches!(
            reject.command,
            Commands::Skill {
                command: SkillCommand::Reject { name, note: Some(n) }
            } if name == "bad-skill" && n == "riesgo"
        ));

        let run = Cli::try_parse_from([
            "corvus",
            "skill",
            "run",
            "rust-audit",
            "--input",
            "{\"target\":\"src\"}",
            "--session",
            &sid_str,
        ])
        .unwrap();
        match run.command {
            Commands::Skill {
                command:
                    SkillCommand::Run {
                        name,
                        input,
                        session,
                    },
            } => {
                assert_eq!(name, "rust-audit");
                assert_eq!(input, "{\"target\":\"src\"}");
                assert_eq!(session, Some(sid));
            }
            other => panic!("comando inesperado: {other:?}"),
        }

        let draft = Cli::try_parse_from([
            "corvus",
            "skill",
            "draft",
            "--repo",
            "/tmp/repo",
            "--name",
            "clippy-fix",
            "--query",
            "errores clippy",
        ])
        .unwrap();
        match draft.command {
            Commands::Skill {
                command: SkillCommand::Draft { repo, name, query },
            } => {
                assert_eq!(repo, PathBuf::from("/tmp/repo"));
                assert_eq!(name, "clippy-fix");
                assert_eq!(query, "errores clippy");
            }
            other => panic!("comando inesperado: {other:?}"),
        }
    }

    #[test]
    fn cli_parses_byoa_subcommands_and_custom_preset_resolution() {
        let sid = SessionId::new();
        let sid_str = sid.to_string();

        let presets = Cli::try_parse_from(["corvus", "byoa", "presets"]).unwrap();
        assert!(matches!(
            presets.command,
            Commands::Byoa {
                command: ByoaCommand::Presets
            }
        ));

        let run_claude = Cli::try_parse_from([
            "corvus",
            "byoa",
            "run",
            &sid_str,
            "--preset",
            "codex",
            "--timeout",
            "90",
            "añade tests",
        ])
        .unwrap();
        match run_claude.command {
            Commands::Byoa {
                command:
                    ByoaCommand::Run {
                        session_id,
                        preset,
                        binary,
                        args,
                        timeout,
                        prompt,
                    },
            } => {
                assert_eq!(session_id, sid);
                assert_eq!(preset, "codex");
                assert_eq!(timeout, Some(90));
                assert_eq!(prompt, "añade tests");
                assert_eq!(
                    resolve_byoa_preset(&preset, binary, args).unwrap(),
                    ByoaPreset::Codex
                );
            }
            other => panic!("comando inesperado: {other:?}"),
        }

        let run_custom = Cli::try_parse_from([
            "corvus",
            "byoa",
            "run",
            &sid_str,
            "--preset",
            "custom",
            "--binary",
            "/usr/local/bin/mi-agente",
            "--arg",
            "--headless",
            "--arg",
            "--json",
            "revisa",
        ])
        .unwrap();
        match run_custom.command {
            Commands::Byoa {
                command:
                    ByoaCommand::Run {
                        preset,
                        binary,
                        args,
                        prompt,
                        ..
                    },
            } => {
                assert_eq!(prompt, "revisa");
                assert_eq!(
                    resolve_byoa_preset(&preset, binary, args).unwrap(),
                    ByoaPreset::Custom {
                        binary: "/usr/local/bin/mi-agente".to_string(),
                        extra_args: vec!["--headless".to_string(), "--json".to_string()],
                    }
                );
            }
            other => panic!("comando inesperado: {other:?}"),
        }

        assert!(resolve_byoa_preset("custom", None, vec![]).is_err());
        assert!(resolve_byoa_preset("claude", Some("bin".to_string()), vec![]).is_err());
    }

    #[test]
    fn cli_parses_fanout_candidates_with_colons_dag_diff_and_mcp() {
        let sid = SessionId::new();
        let sid_str = sid.to_string();

        let fanout = Cli::try_parse_from([
            "corvus",
            "fanout",
            "run",
            "--repo",
            "/tmp/repo",
            "--prompt",
            "implementa parser",
            "--candidate",
            "fast=gemma4:e4b-it-qat@local-compact",
            "--candidate",
            "med:qwen2.5-coder:14b@local-medium",
            "--candidate",
            "raw:llama3.2:3b",
            "--allow-host",
            "crates.io",
            "--cleanup",
            "--verify",
            "cargo",
            "test",
        ])
        .unwrap();
        match fanout.command {
            Commands::Fanout {
                command:
                    FanoutCommand::Run {
                        repo,
                        prompt,
                        candidates,
                        allow_hosts,
                        verify,
                        verify_args,
                        cleanup,
                    },
            } => {
                assert_eq!(repo, PathBuf::from("/tmp/repo"));
                assert_eq!(prompt, "implementa parser");
                assert_eq!(allow_hosts, vec!["crates.io"]);
                assert_eq!(verify, vec!["cargo", "test"]);
                assert!(verify_args.is_empty());
                assert!(cleanup);

                let parsed: Vec<FanOutCandidateSpec> = candidates
                    .iter()
                    .map(|c| parse_fanout_candidate(c).unwrap())
                    .collect();
                assert_eq!(
                    parsed[0],
                    FanOutCandidateSpec {
                        label: "fast".to_string(),
                        model: "gemma4:e4b-it-qat".to_string(),
                        profile: CapabilityProfile::LocalCompact,
                        byoa_preset: None,
                    }
                );
                assert_eq!(
                    parsed[1],
                    FanOutCandidateSpec {
                        label: "med".to_string(),
                        model: "qwen2.5-coder:14b".to_string(),
                        profile: CapabilityProfile::LocalMedium,
                        byoa_preset: None,
                    }
                );
                assert_eq!(
                    parsed[2],
                    FanOutCandidateSpec {
                        label: "raw".to_string(),
                        model: "llama3.2:3b".to_string(),
                        profile: CapabilityProfile::LocalCompact,
                        byoa_preset: None,
                    }
                );
            }
            other => panic!("comando inesperado: {other:?}"),
        }

        assert!(parse_fanout_candidate("sin_separador").is_err());
        assert!(parse_fanout_candidate("=gemma4:e4b").is_err());
        assert!(parse_fanout_candidate("fast=@local-compact").is_err());
        assert!(parse_fanout_candidate("fast=gemma4@").is_err());
        assert!(parse_fanout_candidate("fast=gemma4@perfil-malo").is_err());

        let fanout_hyphen_verify = Cli::try_parse_from([
            "corvus",
            "fanout",
            "run",
            "--repo",
            "/tmp/repo",
            "--prompt",
            "ok",
            "--candidate",
            "c1=gemma4:e4b-it-qat@local-compact",
            "--verify",
            "/bin/sh",
            "--verify-arg",
            "-c",
            "--verify-arg",
            "test -f README.md",
            "--cleanup",
        ])
        .unwrap();
        match fanout_hyphen_verify.command {
            Commands::Fanout {
                command:
                    FanoutCommand::Run {
                        verify,
                        verify_args,
                        cleanup,
                        ..
                    },
            } => {
                assert_eq!(verify, vec!["/bin/sh"]);
                assert_eq!(verify_args, vec!["-c", "test -f README.md"]);
                assert!(cleanup);
            }
            other => panic!("comando inesperado: {other:?}"),
        }

        let dag = Cli::try_parse_from([
            "corvus",
            "dag",
            "run",
            &sid_str,
            "--file",
            "/tmp/pipeline.toml",
        ])
        .unwrap();
        assert!(matches!(
            dag.command,
            Commands::Dag {
                command: DagCommand::Run { session_id, file }
            } if session_id == sid && file == Path::new("/tmp/pipeline.toml")
        ));

        let annotate = Cli::try_parse_from([
            "corvus",
            "diff",
            "annotate",
            &sid_str,
            "--file",
            "src/lib.rs",
            "--line",
            "42",
            "--comment",
            "añadir doc",
        ])
        .unwrap();
        assert!(matches!(
            annotate.command,
            Commands::Diff {
                command: DiffCommand::Annotate {
                    session_id,
                    file,
                    line: 42,
                    comment,
                }
            } if session_id == sid && file == "src/lib.rs" && comment == "añadir doc"
        ));

        let annotations =
            Cli::try_parse_from(["corvus", "diff", "annotations", &sid_str, "--all"]).unwrap();
        assert!(matches!(
            annotations.command,
            Commands::Diff {
                command: DiffCommand::Annotations { session_id, all: true }
            } if session_id == sid
        ));

        let review = Cli::try_parse_from(["corvus", "diff", "review", &sid_str]).unwrap();
        assert!(matches!(
            review.command,
            Commands::Diff {
                command: DiffCommand::Review { session_id }
            } if session_id == sid
        ));

        let mcp = Cli::try_parse_from(["corvus", "mcp", "stdio"]).unwrap();
        assert!(matches!(
            mcp.command,
            Commands::Mcp {
                command: McpCommand::Stdio
            }
        ));
    }

    #[test]
    fn describe_event_formats_hito3_variants() {
        let quarantined = describe_event(&AgentEvent::SkillQuarantined {
            name: "rust-audit".to_string(),
            version: "0.2.0".to_string(),
            risk_score: 35,
        });
        assert!(quarantined.contains("SkillQuarantined"));
        assert!(quarantined.contains("name=rust-audit"));
        assert!(quarantined.contains("risk_score=35"));

        let status = describe_event(&AgentEvent::SkillStatusChanged {
            name: "rust-audit".to_string(),
            status: SkillStatus::Active,
        });
        assert!(status.contains("SkillStatusChanged"));
        assert!(status.contains("status=active"));

        let executed = describe_event(&AgentEvent::SkillExecuted {
            name: "rust-audit".to_string(),
            mode: SkillExecutionMode::Wasm,
            success: true,
        });
        assert!(executed.contains("SkillExecuted"));
        assert!(executed.contains("mode=wasm"));
        assert!(executed.contains("success=true"));

        let byoa = describe_event(&AgentEvent::ByoaExecuted {
            preset: "claude".to_string(),
            exit_code: 0,
            duration_ms: 250,
        });
        assert!(byoa.contains("ByoaExecuted"));
        assert!(byoa.contains("preset=claude"));
        assert!(byoa.contains("duration_ms=250"));

        let fanout = describe_event(&AgentEvent::FanOutCompleted {
            run_id: "fan-9".to_string(),
            candidates: 3,
            winner: Some("fast".to_string()),
        });
        assert!(fanout.contains("FanOutCompleted"));
        assert!(fanout.contains("candidates=3"));
        assert!(fanout.contains("winner=fast"));

        let dag = describe_event(&AgentEvent::DagStepFinished {
            pipeline: "ci".to_string(),
            step_id: "test".to_string(),
            status: DagStepStatus::Succeeded,
        });
        assert!(dag.contains("DagStepFinished"));
        assert!(dag.contains("step=test"));
        assert!(dag.contains("status=succeeded"));

        let diff_ann = describe_event(&AgentEvent::DiffAnnotated {
            file_path: "src/main.rs".to_string(),
            line: 88,
        });
        assert!(diff_ann.contains("DiffAnnotated"));
        assert!(diff_ann.contains("src/main.rs:88"));
    }

    #[tokio::test]
    async fn mcp_stdio_bridge_relays_requests_and_skips_blank_lines_and_notifications() {
        use tempfile::TempDir;
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
        use tokio::net::UnixListener;

        let tmp = TempDir::new().unwrap();
        let sock = tmp.path().join("mcp.sock");
        let listener = UnixListener::bind(&sock).unwrap();

        let _server = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let (reader, mut writer) = stream.into_split();
                let mut lines = BufReader::new(reader);
                let mut raw = String::new();
                if lines.read_line(&mut raw).await.unwrap_or(0) == 0 {
                    continue;
                }
                let req: IpcRequest = serde_json::from_str(raw.trim()).unwrap();
                let resp = match req {
                    IpcRequest::McpRequest { raw_json } => {
                        if raw_json.contains("notifications/initialized") {
                            IpcResponse::ok(IpcPayload::McpResponse { raw_json: None })
                        } else {
                            IpcResponse::ok(IpcPayload::McpResponse {
                                raw_json: Some(
                                    r#"{"jsonrpc":"2.0","id":1,"result":{"ok":true}}"#.to_string(),
                                ),
                            })
                        }
                    }
                    other => IpcResponse::err("UNHANDLED", format!("{other:?}")),
                };
                let mut out = serde_json::to_string(&resp).unwrap();
                out.push('\n');
                let _ = writer.write_all(out.as_bytes()).await;
                let _ = writer.flush().await;
            }
        });

        let client = IpcClient::new(sock);
        let input = "\n   \n{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\"}\n";
        let (mut out_read, out_write) = tokio::io::duplex(4096);

        run_mcp_stdio_bridge(&client, input.as_bytes(), out_write)
            .await
            .expect("bridge mcp");

        let mut output = String::new();
        out_read.read_to_string(&mut output).await.unwrap();
        assert_eq!(
            output,
            "{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"ok\":true}}\n"
        );
    }

    #[test]
    fn cli_parses_hito4_design_connector_remote_and_desktop_subcommands() {
        let sid = SessionId::new();
        let sid_str = sid.to_string();

        let targets_default = Cli::try_parse_from(["corvus", "design", "targets"]).unwrap();
        assert!(matches!(
            targets_default.command,
            Commands::Design {
                command: DesignCommand::Targets { cdp_url }
            } if cdp_url == "http://127.0.0.1:9222"
        ));

        let targets_custom = Cli::try_parse_from([
            "corvus",
            "design",
            "targets",
            "--cdp-url",
            "http://127.0.0.1:9333",
        ])
        .unwrap();
        assert!(matches!(
            targets_custom.command,
            Commands::Design {
                command: DesignCommand::Targets { cdp_url }
            } if cdp_url == "http://127.0.0.1:9333"
        ));

        let inspect = Cli::try_parse_from([
            "corvus",
            "design",
            "inspect",
            "--ws-url",
            "ws://127.0.0.1:9222/devtools/page/1",
            "--selector",
            "button.primary",
            "--session",
            &sid_str,
            "--instruction",
            "mejora contraste",
        ])
        .unwrap();
        match inspect.command {
            Commands::Design {
                command:
                    DesignCommand::Inspect {
                        ws_url,
                        selector,
                        session,
                        instruction,
                    },
            } => {
                assert_eq!(ws_url, "ws://127.0.0.1:9222/devtools/page/1");
                assert_eq!(selector, "button.primary");
                assert_eq!(session, Some(sid));
                assert_eq!(instruction.as_deref(), Some("mejora contraste"));
            }
            other => panic!("comando inesperado: {other:?}"),
        }

        let conn_list = Cli::try_parse_from([
            "corvus",
            "connector",
            "list",
            "--provider",
            "github",
            "--target",
            "org/repo",
            "--secret",
            "GITHUB_TOKEN",
            "--api-base",
            "https://api.github.example.com",
            "--limit",
            "10",
        ])
        .unwrap();
        match conn_list.command {
            Commands::Connector {
                command:
                    ConnectorCommand::List {
                        provider,
                        target,
                        secret,
                        api_base,
                        limit,
                    },
            } => {
                assert_eq!(provider, ExternalProvider::GitHub);
                assert_eq!(target, "org/repo");
                assert_eq!(secret, "GITHUB_TOKEN");
                assert_eq!(api_base.as_deref(), Some("https://api.github.example.com"));
                assert_eq!(limit, Some(10));
            }
            other => panic!("comando inesperado: {other:?}"),
        }

        let conn_fetch = Cli::try_parse_from([
            "corvus",
            "connector",
            "fetch",
            "--provider",
            "linear",
            "--target",
            "ENG",
            "--issue",
            "ENG-42",
            "--secret",
            "LINEAR_KEY",
            "--session",
            &sid_str,
        ])
        .unwrap();
        match conn_fetch.command {
            Commands::Connector {
                command:
                    ConnectorCommand::Fetch {
                        provider,
                        target,
                        issue,
                        secret,
                        api_base,
                        session,
                    },
            } => {
                assert_eq!(provider, ExternalProvider::Linear);
                assert_eq!(target, "ENG");
                assert_eq!(issue, "ENG-42");
                assert_eq!(secret, "LINEAR_KEY");
                assert_eq!(api_base, None);
                assert_eq!(session, Some(sid));
            }
            other => panic!("comando inesperado: {other:?}"),
        }

        let conn_comment = Cli::try_parse_from([
            "corvus",
            "connector",
            "comment",
            "--provider",
            "github",
            "--target",
            "org/repo",
            "--issue",
            "42",
            "--body",
            "Parche listo",
            "--secret",
            "GITHUB_TOKEN",
        ])
        .unwrap();
        match conn_comment.command {
            Commands::Connector {
                command:
                    ConnectorCommand::Comment {
                        provider,
                        target,
                        issue,
                        body,
                        secret,
                        api_base,
                    },
            } => {
                assert_eq!(provider, ExternalProvider::GitHub);
                assert_eq!(target, "org/repo");
                assert_eq!(issue, "42");
                assert_eq!(body, "Parche listo");
                assert_eq!(secret, "GITHUB_TOKEN");
                assert_eq!(api_base, None);
            }
            other => panic!("comando inesperado: {other:?}"),
        }

        let remote_status = Cli::try_parse_from(["corvus", "remote", "status"]).unwrap();
        assert!(matches!(
            remote_status.command,
            Commands::Remote {
                command: RemoteCommand::Status
            }
        ));

        let pair_start =
            Cli::try_parse_from(["corvus", "remote", "pair-start", "--ttl-secs", "180"]).unwrap();
        assert!(matches!(
            pair_start.command,
            Commands::Remote {
                command: RemoteCommand::PairStart {
                    ttl_secs: Some(180)
                }
            }
        ));

        let pair_complete = Cli::try_parse_from([
            "corvus",
            "remote",
            "pair-complete",
            "--code",
            "PAIR-1234",
            "--name",
            "Pixel-9",
            "--pubkey",
            "cHVia2V5LWI2NA==",
        ])
        .unwrap();
        match pair_complete.command {
            Commands::Remote {
                command: RemoteCommand::PairComplete { code, name, pubkey },
            } => {
                assert_eq!(code, "PAIR-1234");
                assert_eq!(name, "Pixel-9");
                assert_eq!(pubkey, "cHVia2V5LWI2NA==");
            }
            other => panic!("comando inesperado: {other:?}"),
        }

        let devices = Cli::try_parse_from(["corvus", "remote", "devices"]).unwrap();
        assert!(matches!(
            devices.command,
            Commands::Remote {
                command: RemoteCommand::Devices
            }
        ));

        let revoke = Cli::try_parse_from(["corvus", "remote", "revoke", "dev-007"]).unwrap();
        assert!(matches!(
            revoke.command,
            Commands::Remote {
                command: RemoteCommand::Revoke { device_id }
            } if device_id == "dev-007"
        ));

        let alerts = Cli::try_parse_from(["corvus", "remote", "alerts"]).unwrap();
        assert!(matches!(
            alerts.command,
            Commands::Remote {
                command: RemoteCommand::Alerts
            }
        ));

        let desktop_default = Cli::try_parse_from(["corvus", "desktop"]).unwrap();
        assert!(matches!(
            desktop_default.command,
            Commands::Desktop {
                path: None,
                model,
                bind,
                token: None,
                no_open: false,
                install_desktop: false,
                web: false,
                native: false
            } if model == DEFAULT_MODEL && bind == "127.0.0.1:7878"
        ));

        let desktop_custom = Cli::try_parse_from([
            "corvus",
            "desktop",
            "/tmp/repo",
            "--model",
            "qwen2.5-coder:14b",
            "--bind",
            "0.0.0.0:7878",
            "--token",
            "win-key",
            "--no-open",
            "--install-desktop",
            "--web",
        ])
        .unwrap();
        assert!(matches!(
            desktop_custom.command,
            Commands::Desktop {
                path: Some(p),
                model,
                bind,
                token: Some(tok),
                no_open: true,
                install_desktop: true,
                web: true,
                native: false
            } if p == Path::new("/tmp/repo") && model == "qwen2.5-coder:14b" && bind == "0.0.0.0:7878" && tok == "win-key"
        ));
    }

    #[test]
    fn describe_event_formats_hito4_variants() {
        let design = describe_event(&AgentEvent::DesignContextCaptured {
            selector: ".hero-btn".to_string(),
            page_url: "http://127.0.0.1:3000".to_string(),
        });
        assert!(design.contains("DesignContextCaptured"));
        assert!(design.contains("selector=.hero-btn"));
        assert!(design.contains("url=http://127.0.0.1:3000"));

        let issue = describe_event(&AgentEvent::ExternalIssueImported {
            provider: ExternalProvider::Linear,
            issue_ref: "ENG-42".to_string(),
        });
        assert!(issue.contains("ExternalIssueImported"));
        assert!(issue.contains("provider=linear"));
        assert!(issue.contains("issue=ENG-42"));

        let remote = describe_event(&AgentEvent::RemoteInboxDecided {
            device_id: "dev-1".to_string(),
            proposal_id: "prop-9".to_string(),
            approved: true,
        });
        assert!(remote.contains("RemoteInboxDecided"));
        assert!(remote.contains("device=dev-1"));
        assert!(remote.contains("proposal=prop-9"));
        assert!(remote.contains("decision=approved"));

        let remote_rej = describe_event(&AgentEvent::RemoteInboxDecided {
            device_id: "dev-2".to_string(),
            proposal_id: "prop-10".to_string(),
            approved: false,
        });
        assert!(remote_rej.contains("decision=rejected"));
    }
}
