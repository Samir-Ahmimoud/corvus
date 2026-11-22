//! Diagnóstico del entorno local (`corvus doctor`) para verificar kernel, Git, `bwrap`, Ollama y `corvusd`.

use std::fmt::Write as _;
use std::path::Path;
use std::time::Duration;

use serde::Deserialize;
use tokio::process::Command;
use tracing::debug;

use crate::client::IpcClient;

const RECOMMENDED_MODEL: &str = "gemma4:e4b-it-qat";
const CHECK_TIMEOUT: Duration = Duration::from_secs(3);

/// Resultado individual de una comprobación de entorno.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckItem {
    pub name: String,
    pub ok: bool,
    pub detail: String,
}

/// Informe completo generado por `corvus doctor`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DoctorReport {
    pub checks: Vec<CheckItem>,
    pub models: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct OllamaTagsResponse {
    #[serde(default)]
    models: Vec<OllamaTagEntry>,
}

#[derive(Debug, Deserialize)]
struct OllamaTagEntry {
    name: String,
}

/// Ejecuta todas las comprobaciones de diagnóstico sobre el sistema local.
pub async fn run_doctor(socket_path: &Path, ollama_url: &str) -> DoctorReport {
    let kernel_check = check_linux_kernel().await;
    let git_check = check_git().await;
    let bwrap_check = check_bwrap().await;
    let (ollama_check, models) = check_ollama(ollama_url).await;
    let daemon_check = check_daemon(socket_path).await;

    DoctorReport {
        checks: vec![
            kernel_check,
            git_check,
            bwrap_check,
            ollama_check,
            daemon_check,
        ],
        models,
    }
}

async fn check_linux_kernel() -> CheckItem {
    let name = "Kernel Linux".to_string();
    let os = std::env::consts::OS;
    let arch = std::env::consts::ARCH;

    if os != "linux" {
        return CheckItem {
            name,
            ok: false,
            detail: format!("Sistema operativo '{os}' ({arch}); se requiere Linux para bwrap"),
        };
    }

    match tokio::fs::read_to_string("/proc/sys/kernel/osrelease").await {
        Ok(release) => {
            let release = release.trim();
            if release.is_empty() {
                CheckItem {
                    name,
                    ok: false,
                    detail: format!("/proc/sys/kernel/osrelease vacío ({arch})"),
                }
            } else {
                CheckItem {
                    name,
                    ok: true,
                    detail: format!("Linux {release} ({arch})"),
                }
            }
        }
        Err(err) => CheckItem {
            name,
            ok: false,
            detail: format!("No se pudo leer /proc/sys/kernel/osrelease ({arch}): {err}"),
        },
    }
}

async fn check_git() -> CheckItem {
    let name = "Git".to_string();
    match Command::new("git").arg("--version").output().await {
        Ok(output) if output.status.success() => {
            let version = String::from_utf8_lossy(&output.stdout).trim().to_string();
            CheckItem {
                name,
                ok: true,
                detail: version,
            }
        }
        Ok(output) => {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            CheckItem {
                name,
                ok: false,
                detail: format!("`git --version` falló ({}): {stderr}", output.status),
            }
        }
        Err(err) => CheckItem {
            name,
            ok: false,
            detail: format!("No se encontró `git` en PATH: {err}"),
        },
    }
}

async fn check_bwrap() -> CheckItem {
    let name = "Sandbox bwrap".to_string();
    let version = match Command::new("bwrap").arg("--version").output().await {
        Ok(output) if output.status.success() => {
            String::from_utf8_lossy(&output.stdout).trim().to_string()
        }
        Ok(output) => {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            return CheckItem {
                name,
                ok: false,
                detail: format!("`bwrap --version` falló ({}): {stderr}", output.status),
            };
        }
        Err(err) => {
            return CheckItem {
                name,
                ok: false,
                detail: format!("No se encontró `bwrap` (bubblewrap) en PATH: {err}"),
            };
        }
    };

    let mut args = vec![
        "--ro-bind",
        "/usr",
        "/usr",
        "--ro-bind",
        "/lib",
        "/lib",
        "--ro-bind",
        "/bin",
        "/bin",
    ];
    if Path::new("/lib64").exists() {
        args.extend(["--ro-bind", "/lib64", "/lib64"]);
    }
    args.extend([
        "--tmpfs",
        "/tmp",
        "--unshare-net",
        "--die-with-parent",
        "--",
        "/bin/echo",
        "corvus-ok",
    ]);

    debug!(?args, "Ejecutando prueba rápida de sandbox bwrap");
    match Command::new("bwrap").args(args).output().await {
        Ok(output) if output.status.success() => {
            let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
            if stdout == "corvus-ok" {
                CheckItem {
                    name,
                    ok: true,
                    detail: format!("{version} (prueba aislada OK: {stdout})"),
                }
            } else {
                CheckItem {
                    name,
                    ok: false,
                    detail: format!("{version}; salida inesperada en prueba real: '{stdout}'"),
                }
            }
        }
        Ok(output) => {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            let reason = if stderr.is_empty() {
                format!("código {}", output.status)
            } else {
                stderr
            };
            CheckItem {
                name,
                ok: false,
                detail: format!("{version}; falló la prueba real de aislamiento: {reason}"),
            }
        }
        Err(err) => CheckItem {
            name,
            ok: false,
            detail: format!("{version}; error ejecutando prueba real: {err}"),
        },
    }
}

async fn check_ollama(ollama_url: &str) -> (CheckItem, Vec<String>) {
    let name = "Ollama LLM".to_string();
    let trimmed = ollama_url.trim_end_matches('/');
    let endpoint = format!("{trimmed}/api/tags");

    let client = match reqwest::Client::builder().timeout(CHECK_TIMEOUT).build() {
        Ok(client) => client,
        Err(err) => {
            return (
                CheckItem {
                    name,
                    ok: false,
                    detail: format!("Error construyendo cliente HTTP: {err}"),
                },
                Vec::new(),
            );
        }
    };

    let response = match client.get(&endpoint).send().await {
        Ok(resp) => resp,
        Err(err) => {
            return (
                CheckItem {
                    name,
                    ok: false,
                    detail: format!("No responde en {endpoint}: {err}"),
                },
                Vec::new(),
            );
        }
    };

    if !response.status().is_success() {
        return (
            CheckItem {
                name,
                ok: false,
                detail: format!("HTTP {} desde {endpoint}", response.status()),
            },
            Vec::new(),
        );
    }

    let parsed: OllamaTagsResponse = match response.json().await {
        Ok(data) => data,
        Err(err) => {
            return (
                CheckItem {
                    name,
                    ok: false,
                    detail: format!("Respuesta JSON inválida en {endpoint}: {err}"),
                },
                Vec::new(),
            );
        }
    };

    let models: Vec<String> = parsed.models.into_iter().map(|m| m.name).collect();
    let has_recommended = models.iter().any(|m| m == RECOMMENDED_MODEL);
    let detail = if models.is_empty() {
        format!("Activo en {trimmed} (0 modelos descargados; falta `{RECOMMENDED_MODEL}`)")
    } else if has_recommended {
        format!(
            "Activo en {trimmed} ({} modelos; `{RECOMMENDED_MODEL}` disponible)",
            models.len()
        )
    } else {
        format!(
            "Activo en {trimmed} ({} modelos; falta `{RECOMMENDED_MODEL}`)",
            models.len()
        )
    };

    (
        CheckItem {
            name,
            ok: true,
            detail,
        },
        models,
    )
}

async fn check_daemon(socket_path: &Path) -> CheckItem {
    let name = "Daemon corvusd".to_string();
    let client = IpcClient::new(socket_path);
    match tokio::time::timeout(CHECK_TIMEOUT, client.health()).await {
        Ok(Ok(health)) => CheckItem {
            name,
            ok: true,
            detail: format!(
                "Activo v{} (PID {}, {} sesiones activas, socket {})",
                health.version,
                health.pid,
                health.active_sessions,
                health.socket_path.display()
            ),
        },
        Ok(Err(err)) => CheckItem {
            name,
            ok: false,
            detail: format!("No disponible: {err}"),
        },
        Err(_) => CheckItem {
            name,
            ok: false,
            detail: format!(
                "Tiempo de espera agotado (3s) consultando {}",
                socket_path.display()
            ),
        },
    }
}

/// Formatea un `DoctorReport` como una tabla clara y legible en español.
#[must_use]
pub fn format_doctor_report(report: &DoctorReport) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "=== Diagnóstico de entorno CORVUS ===");

    let name_width = report
        .checks
        .iter()
        .map(|c| c.name.chars().count())
        .max()
        .unwrap_or(12)
        .max("Comprobación".chars().count());

    let _ = writeln!(
        out,
        "{:<8} | {:<width$} | Detalle",
        "Estado",
        "Comprobación",
        width = name_width
    );
    let _ = writeln!(
        out,
        "{:-<8}-+-{:-<width$}-+-{:-<40}",
        "",
        "",
        "",
        width = name_width
    );

    let mut passed = 0usize;
    for check in &report.checks {
        let status = if check.ok {
            passed += 1;
            "[OK]"
        } else {
            "[FALLO]"
        };
        let _ = writeln!(
            out,
            "{status:<8} | {:<width$} | {}",
            check.name,
            check.detail,
            width = name_width
        );
    }

    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "Modelos detectados en Ollama ({}):",
        report.models.len()
    );
    if report.models.is_empty() {
        let _ = writeln!(
            out,
            "  (ninguno — ejecuta `ollama pull {RECOMMENDED_MODEL}` si Ollama está instalado)"
        );
    } else {
        let mut found_recommended = false;
        for model in &report.models {
            if model == RECOMMENDED_MODEL {
                found_recommended = true;
                let _ = writeln!(out, "  * {model}  [recomendado por defecto]");
            } else {
                let _ = writeln!(out, "  - {model}");
            }
        }
        if !found_recommended {
            let _ = writeln!(
                out,
                "  Aviso: no se detectó `{RECOMMENDED_MODEL}`. Puedes descargarlo con `ollama pull {RECOMMENDED_MODEL}`."
            );
        }
    }

    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "Resumen: {passed}/{} comprobaciones correctas.",
        report.checks.len()
    );

    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[test]
    fn format_doctor_report_highlights_status_and_recommended_model() {
        let report = DoctorReport {
            checks: vec![
                CheckItem {
                    name: "Kernel Linux".to_string(),
                    ok: true,
                    detail: "Linux 7.0.0 (x86_64)".to_string(),
                },
                CheckItem {
                    name: "Daemon corvusd".to_string(),
                    ok: false,
                    detail: "No disponible".to_string(),
                },
            ],
            models: vec!["llama3.2:3b".to_string(), "gemma4:e4b-it-qat".to_string()],
        };

        let rendered = format_doctor_report(&report);
        assert!(rendered.contains("Diagnóstico de entorno CORVUS"));
        assert!(rendered.contains("[OK]"));
        assert!(rendered.contains("[FALLO]"));
        assert!(rendered.contains("Kernel Linux"));
        assert!(rendered.contains("Daemon corvusd"));
        assert!(rendered.contains("gemma4:e4b-it-qat  [recomendado por defecto]"));
        assert!(rendered.contains("Resumen: 1/2 comprobaciones correctas."));
    }

    #[test]
    fn format_doctor_report_warns_when_recommended_model_absent() {
        let report = DoctorReport {
            checks: vec![],
            models: vec!["qwen2.5-coder:7b".to_string()],
        };

        let rendered = format_doctor_report(&report);
        assert!(rendered.contains("qwen2.5-coder:7b"));
        assert!(rendered.contains("no se detectó `gemma4:e4b-it-qat`"));
    }

    #[tokio::test]
    async fn run_doctor_queries_ollama_tags_and_handles_missing_daemon() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        tokio::spawn(async move {
            if let Ok((mut stream, _)) = listener.accept().await {
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf).await;
                let body = r#"{"models":[{"name":"gemma4:e4b-it-qat"},{"name":"qwen2.5:7b"}]}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            }
        });

        let tmp = TempDir::new().unwrap();
        let missing_socket = tmp.path().join("missing.sock");
        let ollama_url = format!("http://{addr}");

        let report = run_doctor(&missing_socket, &ollama_url).await;
        assert_eq!(report.checks.len(), 5);
        assert_eq!(
            report.models,
            vec!["gemma4:e4b-it-qat".to_string(), "qwen2.5:7b".to_string()]
        );

        let ollama_check = report
            .checks
            .iter()
            .find(|c| c.name == "Ollama LLM")
            .unwrap();
        assert!(ollama_check.ok);
        assert!(ollama_check.detail.contains("gemma4:e4b-it-qat"));

        let daemon_check = report
            .checks
            .iter()
            .find(|c| c.name == "Daemon corvusd")
            .unwrap();
        assert!(!daemon_check.ok);
    }
}
