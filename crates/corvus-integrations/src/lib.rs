//! Design Mode sobre Chrome DevTools Protocol (CDP) y conectores externos gobernados
//! (GitHub/Linear) mediante proxy *secretless*.

pub mod cdp;
pub mod connectors;

pub use cdp::{CdpClient, format_design_prompt, validate_cdp_url};
pub use connectors::{
    DEFAULT_GITHUB_API, DEFAULT_LINEAR_API, GitHubConnector, LinearConnector, dispatch_fetch_issue,
    dispatch_list_issues, dispatch_post_comment, format_issue_prompt,
};

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use corvus_core::{CorvusError, ExternalProvider};
    use corvus_sandbox::SecretVault;
    use futures_util::{SinkExt, StreamExt};
    use serde_json::{Value, json};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};
    use tokio::sync::{Mutex, RwLock};
    use tokio_tungstenite::accept_async;
    use tokio_tungstenite::tungstenite::Message;

    use super::*;

    async fn read_http_request(stream: &mut TcpStream) -> (String, String) {
        let mut buf = Vec::new();
        let mut tmp = [0u8; 4096];
        let header_end = loop {
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos;
            }
            let n = tokio::time::timeout(Duration::from_secs(5), stream.read(&mut tmp))
                .await
                .expect("timeout leyendo cabeceras HTTP")
                .expect("error leyendo cabeceras HTTP");
            assert!(n > 0, "EOF prematuro leyendo cabeceras HTTP");
            buf.extend_from_slice(&tmp[..n]);
        };

        let head = String::from_utf8_lossy(&buf[..header_end]).into_owned();
        let content_len = head
            .lines()
            .find_map(|line| {
                let (name, val) = line.split_once(':')?;
                if name.trim().eq_ignore_ascii_case("content-length") {
                    val.trim().parse::<usize>().ok()
                } else {
                    None
                }
            })
            .unwrap_or(0);

        let body_start = header_end + 4;
        while buf.len() < body_start + content_len {
            let n = tokio::time::timeout(Duration::from_secs(5), stream.read(&mut tmp))
                .await
                .expect("timeout leyendo cuerpo HTTP")
                .expect("error leyendo cuerpo HTTP");
            assert!(n > 0, "EOF prematuro leyendo cuerpo HTTP");
            buf.extend_from_slice(&tmp[..n]);
        }

        let body = String::from_utf8_lossy(&buf[body_start..body_start + content_len]).into_owned();
        (head, body)
    }

    async fn write_http_response(stream: &mut TcpStream, status: &str, body: &str) {
        let resp = format!(
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(resp.as_bytes()).await.unwrap();
        stream.flush().await.unwrap();
        let _ = stream.shutdown().await;
    }

    #[test]
    fn cdp_validate_url_enforces_loopback_and_schemes() {
        assert!(validate_cdp_url("http://127.0.0.1:9222", &["http", "https"], false).is_ok());
        assert!(validate_cdp_url("http://localhost:9222/", &["http", "https"], false).is_ok());
        assert!(validate_cdp_url("https://[::1]:9222", &["http", "https"], false).is_ok());
        assert!(
            validate_cdp_url("ws://127.0.0.1:9222/devtools/page/1", &["ws", "wss"], false).is_ok()
        );
        assert!(validate_cdp_url("wss://localhost:9222/x", &["ws", "wss"], false).is_ok());

        // Hosts remotos bloqueados si `allow_remote = false`.
        assert!(matches!(
            validate_cdp_url("http://192.168.1.20:9222", &["http", "https"], false),
            Err(CorvusError::PolicyDenied(_))
        ));
        assert!(matches!(
            validate_cdp_url("ws://example.com:9222/devtools", &["ws", "wss"], false),
            Err(CorvusError::PolicyDenied(_))
        ));
        assert!(matches!(
            validate_cdp_url("http://127.0.0.1@evil.com:9222", &["http", "https"], false),
            Err(CorvusError::PolicyDenied(_))
        ));

        // Esquema inesperado bloqueado.
        assert!(matches!(
            validate_cdp_url("ws://127.0.0.1:9222", &["http", "https"], false),
            Err(CorvusError::PolicyDenied(_))
        ));
        assert!(matches!(
            validate_cdp_url("http://127.0.0.1:9222", &["ws", "wss"], false),
            Err(CorvusError::PolicyDenied(_))
        ));

        // Con `allow_remote = true` sí permite hosts remotos con esquema válido.
        assert!(validate_cdp_url("wss://cdp.internal.lan/page/1", &["ws", "wss"], true).is_ok());
    }

    #[tokio::test]
    async fn cdp_discover_targets_maps_json_list_over_http() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let (head, _) = read_http_request(&mut stream).await;
            assert!(
                head.starts_with("GET /json/list HTTP/1.1"),
                "petición inesperada: {head}"
            );

            let body = json!([
                {
                    "id": "target-1",
                    "title": "Corvus Dashboard",
                    "url": "http://127.0.0.1:3000/app",
                    "type": "page",
                    "webSocketDebuggerUrl": format!("ws://{addr}/devtools/page/target-1")
                },
                {
                    "id": "worker-1",
                    "title": "Service Worker",
                    "url": "http://127.0.0.1:3000/sw.js",
                    "type": "service_worker"
                }
            ])
            .to_string();

            write_http_response(&mut stream, "200 OK", &body).await;
        });

        let targets = CdpClient::discover_targets(&format!("http://{addr}/"), false)
            .await
            .expect("debe descubrir objetivos CDP");
        server.await.unwrap();

        assert_eq!(targets.len(), 2);
        assert_eq!(targets[0].id, "target-1");
        assert_eq!(targets[0].title, "Corvus Dashboard");
        assert_eq!(targets[0].url, "http://127.0.0.1:3000/app");
        assert_eq!(targets[0].target_type, "page");
        assert_eq!(
            targets[0].websocket_debugger_url.as_deref(),
            Some(format!("ws://{addr}/devtools/page/target-1").as_str())
        );
        assert_eq!(targets[1].target_type, "service_worker");
        assert!(targets[1].websocket_debugger_url.is_none());
    }

    #[tokio::test]
    async fn cdp_inspect_selector_real_websocket_handles_async_events_and_styles() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = accept_async(stream).await.unwrap();

            while let Some(Ok(msg)) = ws.next().await {
                if msg.is_close() {
                    break;
                }
                if !msg.is_text() {
                    continue;
                }
                let req: Value = serde_json::from_str(msg.to_text().unwrap()).unwrap();
                let id = req["id"].as_u64().unwrap();
                let method = req["method"].as_str().unwrap();

                // Inyectamos eventos asíncronos sin `id` antes de responder para validar el filtrado.
                if method == "Runtime.evaluate" || method == "DOM.querySelector" {
                    ws.send(Message::text(
                        json!({
                            "method": "DOM.documentUpdated",
                            "params": {}
                        })
                        .to_string(),
                    ))
                    .await
                    .unwrap();
                }

                let result = match method {
                    "DOM.enable" | "CSS.enable" => json!({}),
                    "Runtime.evaluate" => json!({
                        "result": {
                            "type": "string",
                            "value": "{\"url\":\"http://127.0.0.1:3000/checkout\",\"title\":\"Checkout UI\"}"
                        }
                    }),
                    "DOM.getDocument" => json!({
                        "root": { "nodeId": 1 }
                    }),
                    "DOM.querySelector" => {
                        assert_eq!(req["params"]["nodeId"], 1);
                        assert_eq!(req["params"]["selector"], "#pay-btn");
                        json!({ "nodeId": 77 })
                    }
                    "DOM.describeNode" => {
                        assert_eq!(req["params"]["nodeId"], 77);
                        json!({ "node": { "nodeId": 77, "nodeName": "BUTTON", "localName": "button" } })
                    }
                    "DOM.getOuterHTML" => {
                        assert_eq!(req["params"]["nodeId"], 77);
                        json!({ "outerHTML": "<button id=\"pay-btn\" class=\"cta\">Pagar</button>" })
                    }
                    "CSS.getComputedStyleForNode" => {
                        assert_eq!(req["params"]["nodeId"], 77);
                        json!({
                            "computedStyle": [
                                { "name": "display", "value": "inline-flex" },
                                { "name": "-webkit-tap-highlight-color", "value": "rgba(0, 0, 0, 0)" },
                                { "name": "background-color", "value": "rgb(15, 23, 42)" },
                                { "name": "padding", "value": "12px 20px" },
                                { "name": "orphans", "value": "2" },
                                { "name": "font-size", "value": "16px" }
                            ]
                        })
                    }
                    "DOM.getBoxModel" => {
                        assert_eq!(req["params"]["nodeId"], 77);
                        json!({
                            "model": {
                                "content": [12.4, 24.6, 212.4, 24.6, 212.4, 68.6, 12.4, 68.6]
                            }
                        })
                    }
                    other => panic!("comando CDP inesperado: {other}"),
                };

                ws.send(Message::text(
                    json!({ "id": id, "result": result }).to_string(),
                ))
                .await
                .unwrap();
            }
        });

        let snapshot = CdpClient::inspect_selector(
            &format!("ws://{addr}/devtools/page/target-1"),
            "#pay-btn",
            false,
        )
        .await
        .expect("debe capturar snapshot CDP");
        server.await.unwrap();

        assert_eq!(snapshot.page_url, "http://127.0.0.1:3000/checkout");
        assert_eq!(snapshot.page_title, "Checkout UI");
        assert_eq!(snapshot.selector, "#pay-btn");
        assert_eq!(snapshot.tag_name, "button");
        assert_eq!(
            snapshot.outer_html,
            "<button id=\"pay-btn\" class=\"cta\">Pagar</button>"
        );
        assert_eq!(
            snapshot.computed_styles,
            vec![
                ("display".to_string(), "inline-flex".to_string()),
                (
                    "background-color".to_string(),
                    "rgb(15, 23, 42)".to_string()
                ),
                ("padding".to_string(), "12px 20px".to_string()),
                ("font-size".to_string(), "16px".to_string()),
            ]
        );
        let bbox = snapshot.bounding_box.expect("debe calcular DomBoxModel");
        assert_eq!(bbox.x, 12);
        assert_eq!(bbox.y, 25);
        assert_eq!(bbox.width, 200);
        assert_eq!(bbox.height, 44);

        let prompt = format_design_prompt(&snapshot, "Aumenta el contraste y el border-radius");
        assert!(prompt.contains("Checkout UI (http://127.0.0.1:3000/checkout)"));
        assert!(prompt.contains("`#pay-btn`"));
        assert!(prompt.contains("`<button>`"));
        assert!(prompt.contains("`(12, 25, 200, 44)`"));
        assert!(prompt.contains("`background-color`: `rgb(15, 23, 42)`"));
        assert!(prompt.contains("<button id=\"pay-btn\" class=\"cta\">Pagar</button>"));
        assert!(prompt.contains("Aumenta el contraste y el border-radius"));
    }

    #[tokio::test]
    async fn cdp_inspect_selector_handles_hidden_node_and_missing_selector() {
        assert!(matches!(
            CdpClient::inspect_selector("ws://127.0.0.1:9222/p/1", "   ", false).await,
            Err(CorvusError::Config(_))
        ));

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            for scenario in 0..2 {
                let (stream, _) = listener.accept().await.unwrap();
                let mut ws = accept_async(stream).await.unwrap();

                while let Some(Ok(msg)) = ws.next().await {
                    if msg.is_close() {
                        break;
                    }
                    if !msg.is_text() {
                        continue;
                    }
                    let req: Value = serde_json::from_str(msg.to_text().unwrap()).unwrap();
                    let id = req["id"].as_u64().unwrap();
                    let method = req["method"].as_str().unwrap();

                    let reply = match method {
                        "DOM.enable" | "CSS.enable" => json!({ "id": id, "result": {} }),
                        "Runtime.evaluate" => json!({
                            "id": id,
                            "result": {
                                "result": {
                                    "type": "string",
                                    "value": "{\"url\":\"http://localhost:5173\",\"title\":\"Hidden Test\"}"
                                }
                            }
                        }),
                        "DOM.getDocument" => {
                            json!({ "id": id, "result": { "root": { "nodeId": 1 } } })
                        }
                        "DOM.querySelector" => {
                            let found_id = if scenario == 0 { 99 } else { 0 };
                            json!({ "id": id, "result": { "nodeId": found_id } })
                        }
                        "DOM.describeNode" => json!({
                            "id": id,
                            "result": { "node": { "nodeName": "DIV" } }
                        }),
                        "DOM.getOuterHTML" => json!({
                            "id": id,
                            "result": { "outerHTML": "<div style=\"display:none\">Oculto</div>" }
                        }),
                        "CSS.getComputedStyleForNode" => json!({
                            "id": id,
                            "result": {
                                "computedStyle": [{ "name": "display", "value": "none" }]
                            }
                        }),
                        "DOM.getBoxModel" => json!({
                            "id": id,
                            "error": { "code": -32000, "message": "Could not compute box model." }
                        }),
                        other => panic!("método inesperado: {other}"),
                    };

                    ws.send(Message::text(reply.to_string())).await.unwrap();
                }
            }
        });

        let ws_url = format!("ws://{addr}/devtools/page/1");
        let hidden = CdpClient::inspect_selector(&ws_url, ".hidden-banner", false)
            .await
            .expect("nodo oculto sin box model no debe abortar");
        assert_eq!(hidden.tag_name, "div");
        assert!(hidden.bounding_box.is_none());

        let missing = CdpClient::inspect_selector(&ws_url, ".no-existe", false).await;
        assert!(matches!(missing, Err(CorvusError::NotFound(_))));

        server.await.unwrap();
    }

    #[tokio::test]
    async fn github_connector_list_fetch_and_comment_secretless_via_egress_proxy() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let captured = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
        let captured_clone = Arc::clone(&captured);

        let server = tokio::spawn(async move {
            for _ in 0..3 {
                let (mut stream, _) = listener.accept().await.unwrap();
                let (head, body) = read_http_request(&mut stream).await;
                let first_line = head.lines().next().unwrap_or_default().to_string();
                captured_clone
                    .lock()
                    .await
                    .push((head.clone(), body.clone()));

                if first_line.starts_with("GET /repos/acme/corvus/issues?") {
                    let resp_body = json!([
                        {
                            "id": 1001,
                            "number": 42,
                            "title": "Fallo en proxy",
                            "body": "Detalle del error",
                            "state": "open",
                            "html_url": "https://github.com/acme/corvus/issues/42",
                            "labels": [{ "name": "bug" }, { "name": "security" }],
                            "user": { "login": "alice" }
                        },
                        {
                            "id": 1002,
                            "number": 43,
                            "title": "PR que debe filtrarse",
                            "body": null,
                            "state": "open",
                            "html_url": "https://github.com/acme/corvus/pull/43",
                            "pull_request": { "url": "https://api.github.com/repos/acme/corvus/pulls/43" },
                            "labels": [],
                            "user": { "login": "bob" }
                        }
                    ])
                    .to_string();
                    write_http_response(&mut stream, "200 OK", &resp_body).await;
                } else if first_line.starts_with("GET /repos/acme/corvus/issues/42 ") {
                    let resp_body = json!({
                        "id": 1001,
                        "number": 42,
                        "title": "Fallo en proxy",
                        "body": "Reproducir con test",
                        "state": "open",
                        "html_url": "https://github.com/acme/corvus/issues/42",
                        "labels": [{ "name": "bug" }],
                        "user": { "login": "alice" }
                    })
                    .to_string();
                    write_http_response(&mut stream, "200 OK", &resp_body).await;
                } else if first_line.starts_with("POST /repos/acme/corvus/issues/42/comments ") {
                    let req_json: Value = serde_json::from_str(&body).unwrap();
                    assert_eq!(req_json["body"], "Parche aplicado en worktree");
                    let resp_body = json!({
                        "id": 55501,
                        "html_url": "https://github.com/acme/corvus/issues/42#issuecomment-55501"
                    })
                    .to_string();
                    write_http_response(&mut stream, "201 Created", &resp_body).await;
                } else {
                    write_http_response(&mut stream, "404 Not Found", "{}").await;
                }
            }
        });

        let vault = Arc::new(RwLock::new(SecretVault::new()));
        let placeholder = vault.write().await.insert(
            "GITHUB_TOKEN",
            "ghp_real_secret_value_999",
            vec!["127.0.0.1".to_string()],
        );
        let base_url = format!("http://{addr}");

        let issues = dispatch_list_issues(
            ExternalProvider::GitHub,
            "acme/corvus",
            "GITHUB_TOKEN",
            Arc::clone(&vault),
            Some(&base_url),
            Some(10),
        )
        .await
        .expect("debe listar issues de GitHub sin PRs");
        assert_eq!(issues.len(), 1);
        assert_eq!(issues[0].provider, ExternalProvider::GitHub);
        assert_eq!(issues[0].number_or_key, "42");
        assert_eq!(issues[0].labels, vec!["bug", "security"]);
        assert_eq!(issues[0].author.as_deref(), Some("alice"));

        let single = dispatch_fetch_issue(
            ExternalProvider::GitHub,
            "acme/corvus",
            "42",
            "GITHUB_TOKEN",
            Arc::clone(&vault),
            Some(&base_url),
        )
        .await
        .expect("debe recuperar issue 42");
        assert_eq!(single.body, "Reproducir con test");

        let prompt = format_issue_prompt(&single);
        assert!(prompt.contains("github #42"));
        assert!(prompt.contains("Fallo en proxy"));
        assert!(prompt.contains("Reproducir con test"));

        let comment = dispatch_post_comment(
            ExternalProvider::GitHub,
            "acme/corvus",
            "42",
            "Parche aplicado en worktree",
            "GITHUB_TOKEN",
            Arc::clone(&vault),
            Some(&base_url),
        )
        .await
        .expect("debe publicar comentario en GitHub");
        assert_eq!(comment.provider, ExternalProvider::GitHub);
        assert_eq!(comment.issue_ref, "acme/corvus#42");
        assert_eq!(comment.comment_id, "55501");

        server.await.unwrap();

        let reqs = captured.lock().await;
        assert_eq!(reqs.len(), 3);
        for (head, _) in reqs.iter() {
            assert!(
                head.contains("Authorization: Bearer ghp_real_secret_value_999")
                    || head.contains("authorization: Bearer ghp_real_secret_value_999"),
                "el proxy debe inyectar el secreto real: {head}"
            );
            assert!(
                !head.contains(&placeholder),
                "el placeholder nunca debe llegar al servidor destino: {head}"
            );
        }
    }

    #[tokio::test]
    async fn linear_connector_graphql_list_fetch_and_comment_secretless() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let captured_heads = Arc::new(Mutex::new(Vec::<String>::new()));
        let heads_clone = Arc::clone(&captured_heads);

        let server = tokio::spawn(async move {
            for _ in 0..4 {
                let (mut stream, _) = listener.accept().await.unwrap();
                let (head, body) = read_http_request(&mut stream).await;
                assert!(head.starts_with("POST /graphql HTTP/1.1"));
                heads_clone.lock().await.push(head);

                let gql: Value = serde_json::from_str(&body).unwrap();
                let query = gql["query"].as_str().unwrap_or_default();

                if query.contains("ListTeamIssues") {
                    assert_eq!(gql["variables"]["team"], "ENG");
                    assert_eq!(gql["variables"]["limit"], 5);
                    let resp = json!({
                        "data": {
                            "issues": {
                                "nodes": [
                                    {
                                        "id": "lin-uuid-1",
                                        "identifier": "ENG-123",
                                        "title": "Mejorar aislamiento",
                                        "description": "Revisar proxy",
                                        "url": "https://linear.app/acme/issue/ENG-123",
                                        "state": { "name": "In Progress" },
                                        "creator": { "name": "Carla" },
                                        "labels": { "nodes": [{ "name": "infra" }] }
                                    }
                                ]
                            }
                        }
                    })
                    .to_string();
                    write_http_response(&mut stream, "200 OK", &resp).await;
                } else if query.contains("FetchIssue") {
                    let id = gql["variables"]["id"].as_str().unwrap();
                    let resp = if id == "ENG-123" {
                        json!({
                            "data": {
                                "issue": {
                                    "id": "lin-uuid-1",
                                    "identifier": "ENG-123",
                                    "title": "Mejorar aislamiento",
                                    "description": "Detalle GraphQL",
                                    "url": "https://linear.app/acme/issue/ENG-123",
                                    "state": { "name": "In Progress" },
                                    "creator": { "name": "Carla" },
                                    "labels": { "nodes": [{ "name": "infra" }] }
                                }
                            }
                        })
                    } else {
                        json!({ "data": { "issue": null } })
                    }
                    .to_string();
                    write_http_response(&mut stream, "200 OK", &resp).await;
                } else if query.contains("PostComment") {
                    assert_eq!(gql["variables"]["issueId"], "lin-uuid-1");
                    assert_eq!(gql["variables"]["body"], "Verificado con tests");
                    let resp = json!({
                        "data": {
                            "commentCreate": {
                                "success": true,
                                "comment": {
                                    "id": "cmt-lin-9",
                                    "url": "https://linear.app/acme/issue/ENG-123#comment-9"
                                }
                            }
                        }
                    })
                    .to_string();
                    write_http_response(&mut stream, "200 OK", &resp).await;
                } else {
                    panic!("query GraphQL inesperada: {query}");
                }
            }
        });

        let vault = Arc::new(RwLock::new(SecretVault::new()));
        let placeholder = vault.write().await.insert(
            "LINEAR_TOKEN",
            "lin_api_real_secret_abc",
            vec!["127.0.0.1".to_string()],
        );
        let endpoint = format!("http://{addr}/graphql");

        let issues = dispatch_list_issues(
            ExternalProvider::Linear,
            "ENG",
            "LINEAR_TOKEN",
            Arc::clone(&vault),
            Some(&endpoint),
            Some(5),
        )
        .await
        .expect("debe listar issues de Linear");
        assert_eq!(issues.len(), 1);
        assert_eq!(issues[0].provider, ExternalProvider::Linear);
        assert_eq!(issues[0].number_or_key, "ENG-123");
        assert_eq!(issues[0].state, "In Progress");
        assert_eq!(issues[0].labels, vec!["infra"]);

        let issue = dispatch_fetch_issue(
            ExternalProvider::Linear,
            "ENG",
            "ENG-123",
            "LINEAR_TOKEN",
            Arc::clone(&vault),
            Some(&endpoint),
        )
        .await
        .expect("debe recuperar issue ENG-123");
        assert_eq!(issue.body, "Detalle GraphQL");

        let missing = dispatch_fetch_issue(
            ExternalProvider::Linear,
            "ENG",
            "ENG-404",
            "LINEAR_TOKEN",
            Arc::clone(&vault),
            Some(&endpoint),
        )
        .await;
        assert!(matches!(missing, Err(CorvusError::NotFound(_))));

        let comment = dispatch_post_comment(
            ExternalProvider::Linear,
            "ENG",
            "lin-uuid-1",
            "Verificado con tests",
            "LINEAR_TOKEN",
            Arc::clone(&vault),
            Some(&endpoint),
        )
        .await
        .expect("debe crear comentario en Linear");
        assert_eq!(comment.provider, ExternalProvider::Linear);
        assert_eq!(comment.comment_id, "cmt-lin-9");

        server.await.unwrap();

        let heads = captured_heads.lock().await;
        assert_eq!(heads.len(), 4);
        for head in heads.iter() {
            assert!(
                head.contains("Authorization: Bearer lin_api_real_secret_abc")
                    || head.contains("authorization: Bearer lin_api_real_secret_abc")
            );
            assert!(!head.contains(&placeholder));
        }
    }

    #[tokio::test]
    async fn connector_blocks_exfiltration_and_missing_secret_with_policy_denied() {
        let trap_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let trap_addr = trap_listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_clone = Arc::clone(&hits);

        let trap_task = tokio::spawn(async move {
            while let Ok((_stream, _)) = trap_listener.accept().await {
                hits_clone.fetch_add(1, Ordering::SeqCst);
            }
        });

        let vault = Arc::new(RwLock::new(SecretVault::new()));
        let placeholder = vault.write().await.insert(
            "GITHUB_TOKEN",
            "ghp_super_secret_do_not_exfiltrate",
            vec!["api.github.com".to_string()],
        );

        // Intento 1: usar el secreto de `api.github.com` contra `127.0.0.1`.
        let err_host = GitHubConnector::list_issues(
            "acme/corvus",
            "GITHUB_TOKEN",
            Arc::clone(&vault),
            Some(&format!("http://{trap_addr}")),
            None,
        )
        .await
        .expect_err("debe bloquear exfiltración hacia host no autorizado");
        assert!(matches!(err_host, CorvusError::PolicyDenied(_)));
        let msg_host = err_host.to_string();
        assert!(!msg_host.contains("ghp_super_secret_do_not_exfiltrate"));
        assert!(!msg_host.contains(&placeholder));

        // Intento 2: secreto inexistente en bóveda.
        let err_missing = GitHubConnector::fetch_issue(
            "acme/corvus",
            "1",
            "UNKNOWN_TOKEN",
            Arc::clone(&vault),
            Some(&format!("http://{trap_addr}")),
        )
        .await
        .expect_err("debe rechazar secreto inexistente");
        assert!(matches!(err_missing, CorvusError::PolicyDenied(_)));

        // Intento 3: secreto para `127.0.0.1` enviado a `localhost`.
        vault.write().await.insert(
            "LOCAL_ONLY",
            "local-secret-xyz",
            vec!["127.0.0.1".to_string()],
        );
        let err_localhost = LinearConnector::list_issues(
            "ENG",
            "LOCAL_ONLY",
            Arc::clone(&vault),
            Some(&format!("http://localhost:{}/graphql", trap_addr.port())),
            None,
        )
        .await
        .expect_err("debe rechazar host localhost si solo autorizó 127.0.0.1");
        assert!(matches!(err_localhost, CorvusError::PolicyDenied(_)));

        trap_task.abort();
        assert_eq!(
            hits.load(Ordering::SeqCst),
            0,
            "no debe abrirse ninguna conexión de red cuando se deniega la política"
        );
    }

    #[tokio::test]
    async fn connector_validates_inputs_and_maps_http_status_without_leaks() {
        let vault = Arc::new(RwLock::new(SecretVault::new()));
        let placeholder =
            vault
                .write()
                .await
                .insert("TOKEN_OK", "secret-abc-123", vec!["127.0.0.1".to_string()]);

        // Validaciones de entrada antes de tocar red.
        assert!(matches!(
            GitHubConnector::list_issues(
                "invalid-repo",
                "TOKEN_OK",
                Arc::clone(&vault),
                None,
                None
            )
            .await,
            Err(CorvusError::Config(_))
        ));
        assert!(matches!(
            GitHubConnector::list_issues("owner/..", "TOKEN_OK", Arc::clone(&vault), None, None)
                .await,
            Err(CorvusError::Config(_))
        ));
        assert!(matches!(
            GitHubConnector::fetch_issue("acme/corvus", "0", "TOKEN_OK", Arc::clone(&vault), None)
                .await,
            Err(CorvusError::Config(_))
        ));
        assert!(matches!(
            GitHubConnector::fetch_issue(
                "acme/corvus",
                "abc",
                "TOKEN_OK",
                Arc::clone(&vault),
                None
            )
            .await,
            Err(CorvusError::Config(_))
        ));
        assert!(matches!(
            LinearConnector::list_issues("ENG/../BAD", "TOKEN_OK", Arc::clone(&vault), None, None)
                .await,
            Err(CorvusError::Config(_))
        ));

        // Mapeo de errores HTTP 401 -> PolicyDenied y 500 -> Llm, sin filtrar placeholder/secreto.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let placeholder_echo = placeholder.clone();

        let server = tokio::spawn(async move {
            for status in ["401 Unauthorized", "500 Internal Server Error"] {
                let (mut stream, _) = listener.accept().await.unwrap();
                let _ = read_http_request(&mut stream).await;
                let body = format!("{{\"message\":\"error near {placeholder_echo}\"}}");
                write_http_response(&mut stream, status, &body).await;
            }
        });

        let base_url = format!("http://{addr}");
        let err_401 = GitHubConnector::fetch_issue(
            "acme/corvus",
            "10",
            "TOKEN_OK",
            Arc::clone(&vault),
            Some(&base_url),
        )
        .await
        .expect_err("HTTP 401 debe devolver PolicyDenied");
        assert!(matches!(err_401, CorvusError::PolicyDenied(_)));
        assert!(!err_401.to_string().contains(&placeholder));
        assert!(!err_401.to_string().contains("secret-abc-123"));

        let err_500 = GitHubConnector::fetch_issue(
            "acme/corvus",
            "10",
            "TOKEN_OK",
            Arc::clone(&vault),
            Some(&base_url),
        )
        .await
        .expect_err("HTTP 500 debe devolver Llm");
        assert!(matches!(err_500, CorvusError::Llm(_)));
        assert!(!err_500.to_string().contains(&placeholder));
        assert!(!err_500.to_string().contains("secret-abc-123"));

        server.await.unwrap();
    }
}
