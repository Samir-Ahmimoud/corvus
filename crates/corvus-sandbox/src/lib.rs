//! Sandbox nativo Linux, Proxy HTTP allowlist y Bóveda Secretless para `corvus`.

pub mod linux;
pub mod proxy;
pub mod vault;

pub use linux::{LinuxBwrapSandbox, build_bwrap_argv, resolve_bwrap_binary_path};
pub use proxy::{EgressProxy, ProxyAuditEntry, ProxyHandle};
pub use vault::SecretVault;

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    use corvus_core::{NetworkPolicy, ResourceLimits, SandboxExecRequest, SandboxProvider};
    use tempfile::tempdir;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio::sync::{Mutex, RwLock};

    use crate::{EgressProxy, LinuxBwrapSandbox, SecretVault};

    async fn read_http_message(stream: &mut tokio::net::TcpStream) -> String {
        let mut buf = Vec::new();
        let mut tmp = [0u8; 2048];
        while let Ok(Ok(n)) =
            tokio::time::timeout(Duration::from_secs(3), stream.read(&mut tmp)).await
        {
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&tmp[..n]);
            // Para peticiones GET simples sin cuerpo, nos detenemos al ver el fin de cabeceras.
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                let head = String::from_utf8_lossy(&buf[..pos]);
                if !head.to_ascii_lowercase().contains("content-length:") {
                    break;
                }
            }
        }
        String::from_utf8_lossy(&buf).into_owned()
    }

    #[tokio::test]
    async fn integration_sandbox_worktree_fs_isolation() {
        let sandbox = LinuxBwrapSandbox::new();
        assert!(
            sandbox.is_available(),
            "bubblewrap (bwrap) debe estar disponible para tests de integración"
        );

        let worktree = tempdir().expect("crea worktree temporal");
        let outside_dir = tempdir().expect("crea directorio externo en host");
        let outside_secret = outside_dir.path().join("host-only.txt");
        std::fs::write(&outside_secret, "do-not-read").expect("escribe archivo fuera del sandbox");

        // 1. Escritura y lectura dentro de `/workspace` debe funcionar.
        let write_req = SandboxExecRequest {
            worktree_path: worktree.path().to_path_buf(),
            command: "/bin/sh".to_string(),
            args: vec![
                "-c".to_string(),
                "echo 'corvus-ok' > /workspace/created.txt && cat /workspace/created.txt"
                    .to_string(),
            ],
            env: HashMap::new(),
            network: NetworkPolicy::DenyAll,
            limits: ResourceLimits::default(),
        };
        let write_out = sandbox
            .execute(write_req)
            .await
            .expect("ejecución en /workspace debe tener éxito");
        assert_eq!(write_out.exit_code, 0);
        assert!(!write_out.timed_out);
        assert_eq!(write_out.stdout.trim(), "corvus-ok");
        assert_eq!(
            std::fs::read_to_string(worktree.path().join("created.txt")).unwrap(),
            "corvus-ok\n"
        );

        // 2. Intentar listar `/home` o `~/.ssh` o leer ruta externa debe fallar.
        let escape_req = SandboxExecRequest {
            worktree_path: worktree.path().to_path_buf(),
            command: "/bin/sh".to_string(),
            args: vec![
                "-c".to_string(),
                format!("ls /home || ls ~/.ssh || cat {}", outside_secret.display()),
            ],
            env: HashMap::new(),
            network: NetworkPolicy::DenyAll,
            limits: ResourceLimits::default(),
        };
        let escape_out = sandbox
            .execute(escape_req)
            .await
            .expect("bwrap debe retornar código de fallo al denegar rutas del host");
        assert_ne!(escape_out.exit_code, 0);
        assert!(!escape_out.stdout.contains("do-not-read"));
    }

    #[tokio::test]
    async fn integration_sandbox_deny_all_network_isolation() {
        let sandbox = LinuxBwrapSandbox::new();
        assert!(sandbox.is_available());

        let host_listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("abre listener local en host");
        let host_port = host_listener.local_addr().unwrap().port();
        let accepted_count = Arc::new(AtomicUsize::new(0));
        let accepted_clone = Arc::clone(&accepted_count);

        let server_task = tokio::spawn(async move {
            while let Ok((_stream, _)) = host_listener.accept().await {
                accepted_clone.fetch_add(1, Ordering::SeqCst);
            }
        });

        let worktree = tempdir().expect("crea worktree temporal");
        let py_script = format!(
            "import socket; s = socket.create_connection(('127.0.0.1', {host_port}), timeout=1)"
        );
        let req = SandboxExecRequest {
            worktree_path: worktree.path().to_path_buf(),
            command: "/usr/bin/python3".to_string(),
            args: vec!["-c".to_string(), py_script],
            env: HashMap::new(),
            network: NetworkPolicy::DenyAll,
            limits: ResourceLimits {
                timeout_secs: 10,
                ..Default::default()
            },
        };

        let out = sandbox
            .execute(req)
            .await
            .expect("bwrap debe completar con error de red dentro del sandbox");
        server_task.abort();

        assert_ne!(
            out.exit_code, 0,
            "con --unshare-net no debe poder conectar al loopback del host"
        );
        assert_eq!(
            accepted_count.load(Ordering::SeqCst),
            0,
            "el listener del host no debe recibir ninguna conexión"
        );
    }

    #[tokio::test]
    async fn integration_proxy_secretless_allowlist_and_exfiltration_block() {
        // Servidor TCP mock en 127.0.0.1:0 que captura las peticiones reales recibidas.
        let mock_listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("inicia servidor mock local");
        let mock_port = mock_listener.local_addr().unwrap().port();
        let captured_requests = Arc::new(Mutex::new(Vec::<String>::new()));
        let captured_clone = Arc::clone(&captured_requests);

        let (mock_stop_tx, mut mock_stop_rx) = tokio::sync::oneshot::channel::<()>();
        let mock_task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = &mut mock_stop_rx => break,
                    accepted = mock_listener.accept() => {
                        let Ok((mut stream, _)) = accepted else { break };
                        let req_text = read_http_message(&mut stream).await;
                        captured_clone.lock().await.push(req_text);
                        let _ = stream
                            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nOK")
                            .await;
                        let _ = stream.shutdown().await;
                    }
                }
            }
        });

        let vault = Arc::new(RwLock::new(SecretVault::new()));
        let placeholder = vault.write().await.insert(
            "API_KEY",
            "super-secret-value-123",
            vec!["127.0.0.1".to_string()],
        );

        let proxy = EgressProxy::start(
            vec!["127.0.0.1".to_string(), "localhost".to_string()],
            Arc::clone(&vault),
        )
        .await
        .expect("inicia EgressProxy");

        // 1. Petición permitida hacia 127.0.0.1 con placeholder -> proxy inyecta el secreto real.
        let mut client_ok = tokio::net::TcpStream::connect(proxy.addr())
            .await
            .expect("conecta al proxy");
        let ok_req = format!(
            "GET http://127.0.0.1:{mock_port}/ok HTTP/1.1\r\nHost: 127.0.0.1:{mock_port}\r\nProxy-Connection: Keep-Alive\r\nAuthorization: Bearer {placeholder}\r\n\r\n"
        );
        client_ok.write_all(ok_req.as_bytes()).await.unwrap();
        let mut ok_resp = String::new();
        client_ok.read_to_string(&mut ok_resp).await.unwrap();
        assert!(ok_resp.starts_with("HTTP/1.1 200 OK"), "resp: {ok_resp}");
        assert!(ok_resp.ends_with("OK"));

        {
            let received = captured_requests.lock().await;
            assert_eq!(received.len(), 1);
            assert!(received[0].starts_with("GET /ok HTTP/1.1\r\n"));
            assert!(!received[0].contains("Proxy-Connection"));
            assert!(received[0].contains("Authorization: Bearer super-secret-value-123"));
            assert!(!received[0].contains(&placeholder));
        }

        // 2. Petición hacia host fuera de allowlist (`example.org`) -> 403 Forbidden.
        let mut client_blocked = tokio::net::TcpStream::connect(proxy.addr())
            .await
            .expect("conecta al proxy");
        let blocked_req = "GET http://example.org/steal HTTP/1.1\r\nHost: example.org\r\n\r\n";
        client_blocked
            .write_all(blocked_req.as_bytes())
            .await
            .unwrap();
        let mut blocked_resp = String::new();
        client_blocked
            .read_to_string(&mut blocked_resp)
            .await
            .unwrap();
        assert!(blocked_resp.starts_with("HTTP/1.1 403 Forbidden"));
        assert!(blocked_resp.contains("Blocked by corvus egress allowlist"));

        // 3. Petición hacia host en allowlist de red (`localhost`) pero NO en `secret.allowed_hosts` -> 403 Forbidden.
        let mut client_exfil = tokio::net::TcpStream::connect(proxy.addr())
            .await
            .expect("conecta al proxy");
        let exfil_req = format!(
            "GET http://localhost:{mock_port}/steal HTTP/1.1\r\nHost: localhost:{mock_port}\r\nAuthorization: Bearer {placeholder}\r\n\r\n"
        );
        client_exfil.write_all(exfil_req.as_bytes()).await.unwrap();
        let mut exfil_resp = String::new();
        client_exfil.read_to_string(&mut exfil_resp).await.unwrap();
        assert!(exfil_resp.starts_with("HTTP/1.1 403 Forbidden"));
        assert!(exfil_resp.contains("Secret exfiltration blocked"));

        // Verifica AuditLog completo y que el servidor mock no recibió la exfiltración.
        let audit = proxy.audit_log().await;
        assert_eq!(audit.len(), 3);
        assert!(audit[0].allowed && audit[0].host == "127.0.0.1");
        assert!(!audit[1].allowed && audit[1].host == "example.org");
        assert!(!audit[2].allowed && audit[2].host == "localhost");
        assert_eq!(captured_requests.lock().await.len(), 1);

        proxy.shutdown().await;

        // 4. Prueba integrada dentro de `LinuxBwrapSandbox` con `NetworkPolicy::Allowlist`:
        // el proceso aislado solo ve el placeholder en su env, nunca el valor real.
        let sandbox = LinuxBwrapSandbox::with_vault(Arc::clone(&vault));
        let worktree = tempdir().expect("crea worktree temporal");
        let py_sandbox = [
            "import os, urllib.request",
            "api_key = os.environ['API_KEY']",
            &format!(
                "assert api_key == '{placeholder}', f'esperado placeholder, obtenido {{api_key}}'"
            ),
            "assert 'super-secret-value-123' not in api_key",
            &format!(
                "req = urllib.request.Request('http://127.0.0.1:{mock_port}/from-sandbox', headers={{'Authorization': 'Bearer ' + api_key}})"
            ),
            "with urllib.request.urlopen(req, timeout=5) as resp:",
            "    print(resp.status, resp.read().decode())",
        ]
        .join("\n");
        let exec_req = SandboxExecRequest {
            worktree_path: worktree.path().to_path_buf(),
            command: "/usr/bin/python3".to_string(),
            args: vec!["-c".to_string(), py_sandbox],
            env: HashMap::new(),
            network: NetworkPolicy::Allowlist(vec!["127.0.0.1".to_string()]),
            limits: ResourceLimits {
                timeout_secs: 10,
                ..Default::default()
            },
        };
        let sandbox_out = sandbox
            .execute(exec_req)
            .await
            .expect("sandbox con allowlist debe completar");
        assert_eq!(sandbox_out.exit_code, 0, "stderr: {}", sandbox_out.stderr);
        assert_eq!(sandbox_out.stdout.trim(), "200 OK");

        {
            let received = captured_requests.lock().await;
            assert_eq!(received.len(), 2);
            assert!(received[1].starts_with("GET /from-sandbox HTTP/1.1\r\n"));
            assert!(received[1].contains("Authorization: Bearer super-secret-value-123"));
            assert!(!received[1].contains(&placeholder));
        }

        let _ = mock_stop_tx.send(());
        let _ = mock_task.await;
    }

    #[tokio::test]
    async fn integration_sandbox_timeout_kills_slow_process() {
        let sandbox = LinuxBwrapSandbox::new();
        assert!(sandbox.is_available());

        let worktree = tempdir().expect("crea worktree temporal");
        let req = SandboxExecRequest {
            worktree_path: worktree.path().to_path_buf(),
            command: "/bin/sh".to_string(),
            args: vec!["-c".to_string(), "sleep 5".to_string()],
            env: HashMap::new(),
            network: NetworkPolicy::DenyAll,
            limits: ResourceLimits {
                timeout_secs: 1,
                ..Default::default()
            },
        };

        let started = Instant::now();
        let out = sandbox
            .execute(req)
            .await
            .expect("el timeout debe devolver SandboxExecOutput con timed_out = true");
        let elapsed = started.elapsed();

        assert!(out.timed_out);
        assert_eq!(out.exit_code, -1);
        assert!(
            elapsed < Duration::from_secs(4),
            "el proceso debió finalizar rápido tras el timeout, tardó {elapsed:?}"
        );
    }
}
