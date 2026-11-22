//! Cliente *Design Mode* sobre Chrome DevTools Protocol (CDP) con política *loopback-first*.
//!
//! Permite descubrir pestañas CDP locales (`/json/list`), inspeccionar elementos DOM
//! mediante WebSocket JSON-RPC sin exponer puertos remotos por defecto y formatear
//! instantáneas visuales en Markdown listo para el agente.

use std::fmt::Write as _;
use std::time::Duration;

use chrono::Utc;
use corvus_core::{CdpTargetInfo, CorvusError, DesignNodeSnapshot, DomBoxModel, Result};
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async};
use tracing::debug;

const CDP_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_OUTER_HTML_CHARS: usize = 8_000;
const MAX_FALLBACK_STYLES: usize = 20;

const KEY_DESIGN_STYLES: &[&str] = &[
    "display",
    "position",
    "width",
    "height",
    "margin",
    "padding",
    "color",
    "background-color",
    "font-family",
    "font-size",
    "font-weight",
    "border",
    "border-radius",
    "flex-direction",
    "gap",
    "grid-template-columns",
];

/// Valida una URL CDP comprobando su esquema y aplicando la política *loopback-first*.
pub fn validate_cdp_url(
    raw: &str,
    expected_schemes: &[&str],
    allow_remote: bool,
) -> Result<reqwest::Url> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(CorvusError::Config(
            "La URL CDP no puede estar vacía".to_string(),
        ));
    }

    let parsed = reqwest::Url::parse(trimmed)
        .map_err(|e| CorvusError::Config(format!("URL CDP inválida '{raw}': {e}")))?;

    let scheme = parsed.scheme();
    if !expected_schemes
        .iter()
        .any(|s| s.eq_ignore_ascii_case(scheme))
    {
        return Err(CorvusError::PolicyDenied(format!(
            "Esquema '{scheme}' no permitido para URL CDP '{raw}' (esperado: {})",
            expected_schemes.join(", ")
        )));
    }

    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(CorvusError::PolicyDenied(format!(
            "La URL CDP '{raw}' no puede incluir credenciales incrustadas"
        )));
    }

    let host = parsed
        .host_str()
        .filter(|h| !h.is_empty())
        .ok_or_else(|| CorvusError::PolicyDenied(format!("La URL CDP '{raw}' carece de host")))?;

    if !allow_remote && !is_loopback_host(host) {
        return Err(CorvusError::PolicyDenied(format!(
            "Acceso CDP remoto bloqueado hacia '{host}': solo se permiten hosts loopback (127.0.0.1, localhost, ::1)"
        )));
    }

    Ok(parsed)
}

fn is_loopback_host(host: &str) -> bool {
    matches!(
        host.trim().to_ascii_lowercase().as_str(),
        "127.0.0.1" | "localhost" | "::1" | "[::1]"
    )
}

#[derive(Debug, Deserialize)]
struct RawCdpTarget {
    #[serde(default)]
    id: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    url: String,
    #[serde(rename = "type", default)]
    target_type: String,
    #[serde(rename = "webSocketDebuggerUrl", default)]
    websocket_debugger_url: Option<String>,
}

/// Cliente asíncrono de Chrome DevTools Protocol para inspección visual en *Design Mode*.
pub struct CdpClient;

impl CdpClient {
    /// Descubre objetivos depurables consultando `GET {base}/json/list`.
    pub async fn discover_targets(
        cdp_http_url: &str,
        allow_remote: bool,
    ) -> Result<Vec<CdpTargetInfo>> {
        let mut endpoint = validate_cdp_url(cdp_http_url, &["http", "https"], allow_remote)?;
        let trimmed_path = endpoint.path().trim_end_matches('/');
        let list_path = if trimmed_path.ends_with("/json/list") {
            trimmed_path.to_string()
        } else {
            format!("{trimmed_path}/json/list")
        };
        endpoint.set_path(&list_path);

        let client = reqwest::Client::builder()
            .timeout(CDP_TIMEOUT)
            .no_proxy()
            .build()
            .map_err(|e| CorvusError::Ipc(format!("Error construyendo cliente HTTP CDP: {e}")))?;

        debug!(url = %endpoint, "descubriendo objetivos CDP");
        let resp =
            client.get(endpoint.clone()).send().await.map_err(|e| {
                CorvusError::Ipc(format!("Error conectando con CDP '{endpoint}': {e}"))
            })?;

        let status = resp.status();
        let body = resp.text().await.map_err(|e| {
            CorvusError::Ipc(format!("Error leyendo respuesta CDP '/json/list': {e}"))
        })?;

        if !status.is_success() {
            return Err(CorvusError::Ipc(format!(
                "CDP '/json/list' devolvió HTTP {status}: {}",
                truncate_chars(&body, 300)
            )));
        }

        let raw_targets: Vec<RawCdpTarget> = serde_json::from_str(&body).map_err(|e| {
            CorvusError::Ipc(format!("Respuesta JSON inválida en CDP '/json/list': {e}"))
        })?;

        Ok(raw_targets
            .into_iter()
            .map(|t| CdpTargetInfo {
                id: t.id,
                title: t.title,
                url: t.url,
                target_type: t.target_type,
                websocket_debugger_url: t.websocket_debugger_url,
            })
            .collect())
    }

    /// Conecta por WebSocket al objetivo CDP e inspecciona el primer nodo que cumpla `selector`.
    pub async fn inspect_selector(
        cdp_ws_url: &str,
        selector: &str,
        allow_remote: bool,
    ) -> Result<DesignNodeSnapshot> {
        let selector = selector.trim();
        if selector.is_empty() {
            return Err(CorvusError::Config(
                "El selector CSS no puede estar vacío".to_string(),
            ));
        }

        let parsed_ws = validate_cdp_url(cdp_ws_url, &["ws", "wss"], allow_remote)?;
        debug!(url = %parsed_ws, selector = %selector, "iniciando inspección CDP");

        let (ws, _) = tokio::time::timeout(CDP_TIMEOUT, connect_async(parsed_ws.as_str()))
            .await
            .map_err(|_| {
                CorvusError::Ipc(format!("Timeout conectando al WebSocket CDP '{parsed_ws}'"))
            })?
            .map_err(|e| {
                CorvusError::Ipc(format!(
                    "Error conectando al WebSocket CDP '{parsed_ws}': {e}"
                ))
            })?;

        let mut session = CdpWsSession::new(ws);

        session.call_strict("DOM.enable", json!({})).await?;
        session.call_strict("CSS.enable", json!({})).await?;

        let eval_res = session
            .call_strict(
                "Runtime.evaluate",
                json!({
                    "expression": "JSON.stringify({ url: window.location.href, title: document.title })",
                    "returnByValue": true
                }),
            )
            .await?;
        let (page_url, page_title) = extract_page_meta(&eval_res);

        let doc_res = session
            .call_strict("DOM.getDocument", json!({ "depth": 1 }))
            .await?;
        let root_id = doc_res
            .pointer("/root/nodeId")
            .and_then(Value::as_i64)
            .filter(|&id| id > 0)
            .ok_or_else(|| {
                CorvusError::NotFound(
                    "CDP DOM.getDocument no devolvió root.nodeId válido".to_string(),
                )
            })?;

        let query_res = session
            .call_strict(
                "DOM.querySelector",
                json!({ "nodeId": root_id, "selector": selector }),
            )
            .await?;
        let node_id = query_res.get("nodeId").and_then(Value::as_i64).unwrap_or(0);
        if node_id <= 0 {
            session.close().await;
            return Err(CorvusError::NotFound(format!(
                "No se encontró ningún elemento DOM para el selector '{selector}'"
            )));
        }

        // Algunos objetivos o mocks mínimos pueden omitir `DOM.describeNode`; en ese caso
        // inferimos la etiqueta desde el `outerHTML`.
        let described_tag = match session
            .call("DOM.describeNode", json!({ "nodeId": node_id }))
            .await
        {
            Ok(desc) => extract_tag_from_describe(&desc),
            Err(CdpCallError::Rpc(err)) => {
                debug!(error = %err, "DOM.describeNode devolvió error RPC; usando outerHTML como respaldo");
                None
            }
            Err(CdpCallError::Transport(err)) => {
                session.close().await;
                return Err(err);
            }
        };

        let html_res = session
            .call_strict("DOM.getOuterHTML", json!({ "nodeId": node_id }))
            .await?;
        let raw_outer_html = html_res
            .get("outerHTML")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let outer_html = truncate_chars(raw_outer_html, MAX_OUTER_HTML_CHARS);

        let tag_name = described_tag
            .or_else(|| extract_tag_from_html(raw_outer_html))
            .unwrap_or_else(|| "unknown".to_string());

        let styles_res = session
            .call_strict("CSS.getComputedStyleForNode", json!({ "nodeId": node_id }))
            .await?;
        let computed_styles = filter_computed_styles(&styles_res);

        // Si el nodo está oculto (`display: none` o sin layout), `DOM.getBoxModel` falla con RPC error:
        // conservamos `bounding_box: None` sin abortar la captura.
        let bounding_box = match session
            .call("DOM.getBoxModel", json!({ "nodeId": node_id }))
            .await
        {
            Ok(box_res) => parse_box_model(&box_res),
            Err(CdpCallError::Rpc(err)) => {
                debug!(error = %err, "DOM.getBoxModel no disponible (nodo oculto); bounding_box = None");
                None
            }
            Err(CdpCallError::Transport(err)) => {
                session.close().await;
                return Err(err);
            }
        };

        session.close().await;

        Ok(DesignNodeSnapshot {
            page_url,
            page_title,
            selector: selector.to_string(),
            tag_name,
            outer_html,
            computed_styles,
            bounding_box,
            captured_at: Utc::now(),
        })
    }
}

/// Formatea un [`DesignNodeSnapshot`] y la instrucción del usuario en Markdown listo para el agente.
#[must_use]
pub fn format_design_prompt(snapshot: &DesignNodeSnapshot, instruction: &str) -> String {
    let mut out = String::new();
    out.push_str("## Contexto Visual (Design Mode CDP)\n\n");

    let page_title = if snapshot.page_title.trim().is_empty() {
        "(sin título)"
    } else {
        snapshot.page_title.trim()
    };
    let page_url = if snapshot.page_url.trim().is_empty() {
        "(desconocida)"
    } else {
        snapshot.page_url.trim()
    };

    let _ = writeln!(out, "- **Página**: {page_title} ({page_url})");
    let _ = writeln!(out, "- **Selector**: `{}`", snapshot.selector);
    let _ = writeln!(out, "- **Etiqueta**: `<{}>`", snapshot.tag_name);

    match snapshot.bounding_box {
        Some(b) => {
            let _ = writeln!(
                out,
                "- **Caja (x, y, width, height)**: `({}, {}, {}, {})`",
                b.x, b.y, b.width, b.height
            );
        }
        None => {
            out.push_str(
                "- **Caja (x, y, width, height)**: no disponible (nodo oculto o sin layout)\n",
            );
        }
    }

    out.push_str("\n### Estilos Computados\n");
    if snapshot.computed_styles.is_empty() {
        out.push_str("- (sin estilos computados)\n");
    } else {
        for (name, value) in &snapshot.computed_styles {
            let _ = writeln!(out, "- `{name}`: `{value}`");
        }
    }

    out.push_str("\n### HTML del Elemento\n```html\n");
    out.push_str(&snapshot.outer_html);
    if !snapshot.outer_html.ends_with('\n') {
        out.push('\n');
    }
    out.push_str("```\n\n### Instrucción\n");

    let trimmed_instruction = instruction.trim();
    if trimmed_instruction.is_empty() {
        out.push_str(
            "Analiza este elemento y propón los cambios solicitados en el código fuente.\n",
        );
    } else {
        out.push_str(trimmed_instruction);
        out.push('\n');
    }

    out
}

enum CdpCallError {
    Rpc(String),
    Transport(CorvusError),
}

struct CdpWsSession {
    ws: WebSocketStream<MaybeTlsStream<TcpStream>>,
    next_id: u64,
}

impl CdpWsSession {
    fn new(ws: WebSocketStream<MaybeTlsStream<TcpStream>>) -> Self {
        Self { ws, next_id: 1 }
    }

    async fn call_strict(&mut self, method: &str, params: Value) -> Result<Value> {
        self.call(method, params).await.map_err(|err| match err {
            CdpCallError::Rpc(msg) => CorvusError::Ipc(format!("Error CDP en '{method}': {msg}")),
            CdpCallError::Transport(e) => e,
        })
    }

    async fn call(
        &mut self,
        method: &str,
        params: Value,
    ) -> std::result::Result<Value, CdpCallError> {
        let cmd_id = self.next_id;
        self.next_id += 1;

        let payload = json!({
            "id": cmd_id,
            "method": method,
            "params": params,
        });

        tokio::time::timeout(
            CDP_TIMEOUT,
            self.ws.send(Message::text(payload.to_string())),
        )
        .await
        .map_err(|_| {
            CdpCallError::Transport(CorvusError::Ipc(format!(
                "Timeout enviando comando CDP '{method}'"
            )))
        })?
        .map_err(|e| {
            CdpCallError::Transport(CorvusError::Ipc(format!(
                "Error enviando comando CDP '{method}': {e}"
            )))
        })?;

        loop {
            let next_msg = tokio::time::timeout(CDP_TIMEOUT, self.ws.next())
                .await
                .map_err(|_| {
                    CdpCallError::Transport(CorvusError::Ipc(format!(
                        "Timeout esperando respuesta CDP para '{method}' (id={cmd_id})"
                    )))
                })?;

            let Some(frame_res) = next_msg else {
                return Err(CdpCallError::Transport(CorvusError::Ipc(format!(
                    "WebSocket CDP cerrado esperando respuesta de '{method}'"
                ))));
            };

            let msg = frame_res.map_err(|e| {
                CdpCallError::Transport(CorvusError::Ipc(format!(
                    "Error leyendo frame WebSocket CDP: {e}"
                )))
            })?;

            if msg.is_close() {
                return Err(CdpCallError::Transport(CorvusError::Ipc(format!(
                    "WebSocket CDP recibió Close esperando '{method}'"
                ))));
            }
            if !msg.is_text() {
                continue;
            }

            let text = msg.to_text().map_err(|e| {
                CdpCallError::Transport(CorvusError::Ipc(format!(
                    "Mensaje WebSocket CDP con UTF-8 inválido: {e}"
                )))
            })?;

            let parsed: Value = serde_json::from_str(text).map_err(|e| {
                CdpCallError::Transport(CorvusError::Ipc(format!(
                    "JSON CDP inválido recibido desde navegador: {e}"
                )))
            })?;

            let Some(resp_id) = parsed.get("id").and_then(Value::as_u64) else {
                // Evento asíncrono sin `id` (p. ej. `DOM.documentUpdated`): lo ignoramos.
                let event_name = parsed
                    .get("method")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown");
                debug!(event = %event_name, "evento CDP asíncrono ignorado");
                continue;
            };

            if resp_id != cmd_id {
                debug!(
                    expected_id = cmd_id,
                    received_id = resp_id,
                    "respuesta CDP con id distinto ignorada"
                );
                continue;
            }

            if let Some(err_obj) = parsed.get("error").filter(|v| !v.is_null()) {
                let code = err_obj.get("code").and_then(Value::as_i64).unwrap_or(-1);
                let message = err_obj
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("error CDP desconocido");
                return Err(CdpCallError::Rpc(format!("({code}) {message}")));
            }

            return Ok(parsed.get("result").cloned().unwrap_or_else(|| json!({})));
        }
    }

    async fn close(mut self) {
        let _ = self.ws.send(Message::Close(None)).await;
    }
}

fn extract_page_meta(eval_result: &Value) -> (String, String) {
    let Some(raw_val) = eval_result.pointer("/result/value") else {
        return (String::new(), String::new());
    };
    let parsed_obj = match raw_val {
        Value::String(s) => serde_json::from_str::<Value>(s).ok(),
        Value::Object(_) => Some(raw_val.clone()),
        _ => None,
    };
    let Some(obj) = parsed_obj else {
        return (String::new(), String::new());
    };
    let url = obj
        .get("url")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let title = obj
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    (url, title)
}

fn extract_tag_from_describe(desc: &Value) -> Option<String> {
    desc.pointer("/node/localName")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            desc.pointer("/node/nodeName")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .map(str::to_ascii_lowercase)
}

fn extract_tag_from_html(html: &str) -> Option<String> {
    let after_lt = html.trim_start().strip_prefix('<')?;
    if after_lt.starts_with('!') || after_lt.starts_with('/') {
        return None;
    }
    let tag: String = after_lt
        .chars()
        .take_while(|c| !c.is_whitespace() && *c != '>' && *c != '/')
        .collect();
    if tag.is_empty() {
        None
    } else {
        Some(tag.to_ascii_lowercase())
    }
}

fn filter_computed_styles(styles_res: &Value) -> Vec<(String, String)> {
    let Some(items) = styles_res.get("computedStyle").and_then(Value::as_array) else {
        return Vec::new();
    };

    let pairs: Vec<(String, String)> = items
        .iter()
        .filter_map(|item| {
            let name = item.get("name").and_then(Value::as_str)?.trim();
            let value = item.get("value").and_then(Value::as_str)?.trim();
            if name.is_empty() || value.is_empty() {
                return None;
            }
            Some((name.to_string(), value.to_string()))
        })
        .collect();

    let key_styles: Vec<(String, String)> = pairs
        .iter()
        .filter(|(name, _)| {
            KEY_DESIGN_STYLES
                .iter()
                .any(|key| key.eq_ignore_ascii_case(name))
        })
        .cloned()
        .collect();

    if !key_styles.is_empty() {
        return key_styles;
    }

    pairs
        .into_iter()
        .filter(|(_, value)| {
            !matches!(
                value.to_ascii_lowercase().as_str(),
                "none" | "auto" | "normal" | "0px" | "initial" | "inherit"
            )
        })
        .take(MAX_FALLBACK_STYLES)
        .collect()
}

fn parse_box_model(box_res: &Value) -> Option<DomBoxModel> {
    let coords = box_res.pointer("/model/content")?.as_array()?;
    if coords.len() < 8 {
        return None;
    }
    let nums: Vec<f64> = coords.iter().take(8).filter_map(Value::as_f64).collect();
    if nums.len() < 8 {
        return None;
    }
    let x1 = nums[0];
    let y1 = nums[1];
    let x2 = nums[2];
    let y4 = nums[7];
    Some(DomBoxModel {
        x: x1.round() as i32,
        y: y1.round() as i32,
        width: (x2 - x1).round() as i32,
        height: (y4 - y1).round() as i32,
    })
}

fn truncate_chars(input: &str, max_chars: usize) -> String {
    let mut chars = input.chars();
    let truncated: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{truncated}\n... [truncado]")
    } else {
        truncated
    }
}
