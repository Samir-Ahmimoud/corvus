//! Acceso remoto y alertas móviles cifradas extremo a extremo (`X25519` + `HKDF-SHA256` + `ChaCha20-Poly1305`).

pub mod crypto;
pub mod gateway;
pub mod store;

pub use crypto::{
    IdentityKeypair, decode_base64, decrypt_envelope, encode_base64, encrypt_envelope, hkdf_sha256,
    hmac_sha256, parse_pubkey_b64,
};
pub use gateway::{
    RemoteActionHandler, RemoteGateway, RemoteGatewayHandle, process_encrypted_envelope,
};
pub use store::RemoteManager;

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::fmt::Write as _;
    use std::net::SocketAddr;
    use std::sync::Arc;
    use std::sync::Mutex;

    use async_trait::async_trait;
    use corvus_core::{
        CorvusError, EncryptedEnvelope, InboxProposalKind, InboxProposalStatus,
        RemoteAlertSeverity, RemoteCommand, RemoteInboxItem, RemoteReply, Result,
    };
    use tempfile::tempdir;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;

    use super::*;

    fn bytes_to_hex(bytes: &[u8]) -> String {
        let mut s = String::with_capacity(bytes.len() * 2);
        for b in bytes {
            let _ = write!(s, "{b:02x}");
        }
        s
    }

    struct MockActionHandler {
        proposals: Mutex<HashMap<String, RemoteInboxItem>>,
        last_decider_device: Mutex<Option<String>>,
    }

    impl MockActionHandler {
        fn with_sample_proposal() -> Self {
            let mut map = HashMap::new();
            map.insert(
                "prop-42".to_string(),
                RemoteInboxItem {
                    id: "prop-42".to_string(),
                    kind: InboxProposalKind::PromoteToGlobal,
                    title: "Promover patrón async".to_string(),
                    sanitized_summary: "Resumen sanitizado sin secretos".to_string(),
                    recommended_action: "approve".to_string(),
                    confidence_pct: 92,
                    status: InboxProposalStatus::Pending,
                },
            );
            Self {
                proposals: Mutex::new(map),
                last_decider_device: Mutex::new(None),
            }
        }
    }

    #[async_trait]
    impl RemoteActionHandler for MockActionHandler {
        async fn list_pending_inbox(&self) -> Result<Vec<RemoteInboxItem>> {
            let guard = self.proposals.lock().expect("lock proposals");
            Ok(guard
                .values()
                .filter(|item| item.status == InboxProposalStatus::Pending)
                .cloned()
                .collect())
        }

        async fn decide_inbox(
            &self,
            device_id: &str,
            proposal_id: String,
            approve: bool,
            _note: Option<String>,
        ) -> Result<(String, bool, String)> {
            *self
                .last_decider_device
                .lock()
                .expect("lock last_decider_device") = Some(device_id.to_string());

            let mut guard = self.proposals.lock().expect("lock proposals");
            let item = guard.get_mut(&proposal_id).ok_or_else(|| {
                CorvusError::NotFound(format!("propuesta '{proposal_id}' no encontrada"))
            })?;

            item.status = if approve {
                InboxProposalStatus::Approved
            } else {
                InboxProposalStatus::Rejected
            };
            Ok((proposal_id, approve, item.status.to_string()))
        }
    }

    async fn send_http_request(
        addr: SocketAddr,
        method: &str,
        path: &str,
        content_length_override: Option<usize>,
        body: &[u8],
    ) -> (u16, String) {
        let mut stream = TcpStream::connect(addr)
            .await
            .expect("conecta con RemoteGateway");
        let content_len = content_length_override.unwrap_or(body.len());
        let head = format!(
            "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: {content_len}\r\nConnection: close\r\n\r\n"
        );
        stream
            .write_all(head.as_bytes())
            .await
            .expect("escribe cabecera HTTP");
        if content_length_override.is_none() && !body.is_empty() {
            stream.write_all(body).await.expect("escribe cuerpo HTTP");
        }
        stream.flush().await.expect("flush socket HTTP");

        let mut raw = Vec::new();
        stream
            .read_to_end(&mut raw)
            .await
            .expect("lee respuesta HTTP completa");
        let text = String::from_utf8_lossy(&raw).into_owned();
        let (headers, resp_body) = text
            .split_once("\r\n\r\n")
            .expect("respuesta HTTP debe contener separador de cabeceras");
        let status_line = headers
            .lines()
            .next()
            .expect("respuesta HTTP debe incluir línea de estado");
        let status_code: u16 = status_line
            .split_whitespace()
            .nth(1)
            .expect("debe incluir código HTTP")
            .parse()
            .expect("código HTTP numérico");
        (status_code, resp_body.to_string())
    }

    #[test]
    fn rfc5869_hkdf_sha256_vector_and_base64_roundtrip() {
        // RFC 5869 Appendix A.1 (Test Case 1): primeros 32 bytes de OKM == T(1).
        let ikm = [0x0bu8; 22];
        let salt: [u8; 13] = [
            0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x0c,
        ];
        let info: [u8; 10] = [0xf0, 0xf1, 0xf2, 0xf3, 0xf4, 0xf5, 0xf6, 0xf7, 0xf8, 0xf9];
        let okm = hkdf_sha256(&ikm, &salt, &info);
        assert_eq!(
            bytes_to_hex(&okm),
            "3cb25f25faacd57a90434f64d0362f2a2d2d0a90cf1a5a4c5db02d56ecc4c5bf"
        );

        // RFC 4231 Test Case 1 para HMAC-SHA256.
        let mac = hmac_sha256(&[0x0bu8; 20], b"Hi There");
        assert_eq!(
            bytes_to_hex(&mac),
            "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"
        );

        // Base64 estándar RFC 4648 (0, 1, 2, 3 y 32 bytes) + validación de errores.
        assert_eq!(encode_base64(b""), "");
        assert_eq!(encode_base64(b"f"), "Zg==");
        assert_eq!(encode_base64(b"fo"), "Zm8=");
        assert_eq!(encode_base64(b"foo"), "Zm9v");
        for sample in [
            &[][..],
            b"a",
            b"ab",
            b"abc",
            b"corvus-e2ee-key-material-32bytes",
        ] {
            let encoded = encode_base64(sample);
            let decoded = decode_base64(&encoded).expect("decodifica Base64 válido");
            assert_eq!(decoded, sample);
        }
        assert!(decode_base64("abc").is_err());
        assert!(decode_base64("ab$d").is_err());
        assert!(decode_base64("====").is_err());
    }

    #[test]
    fn cha_cha20_poly1305_tamper_detection_on_ciphertext_and_aad() {
        let server = IdentityKeypair::generate();
        let mobile = IdentityKeypair::generate();

        // Simetría de derivación de clave ECDH + HKDF.
        let k_srv = server.derive_session_key(&mobile.public_key_bytes(), b"ctx-test");
        let k_mob = mobile.derive_session_key(&server.public_key_bytes(), b"ctx-test");
        assert_eq!(*k_srv, *k_mob);

        let env = encrypt_envelope(
            &mobile,
            &server.public_key_b64(),
            "dev-mobile-1",
            1,
            br#"{"cmd":"ping"}"#,
        )
        .expect("cifra sobre válido");

        let decrypted =
            decrypt_envelope(&server, &mobile.public_key_b64(), &env).expect("descifra sobre");
        assert_eq!(decrypted, br#"{"cmd":"ping"}"#);

        // 1. Alteración de un bit en ciphertext debe fallar la etiqueta Poly1305.
        let mut tampered_ct = env.clone();
        let mut raw_ct = decode_base64(&tampered_ct.ciphertext_b64).unwrap();
        raw_ct[0] ^= 0x01;
        tampered_ct.ciphertext_b64 = encode_base64(&raw_ct);
        assert!(matches!(
            decrypt_envelope(&server, &mobile.public_key_b64(), &tampered_ct),
            Err(CorvusError::PolicyDenied(_))
        ));

        // 2. Alteración de seq (AAD) debe fallar autenticación.
        let mut tampered_seq = env.clone();
        tampered_seq.seq = 2;
        assert!(matches!(
            decrypt_envelope(&server, &mobile.public_key_b64(), &tampered_seq),
            Err(CorvusError::PolicyDenied(_))
        ));

        // 3. Alteración de device_id (AAD) debe fallar autenticación.
        let mut tampered_dev = env.clone();
        tampered_dev.device_id = "dev-attacker".to_string();
        assert!(matches!(
            decrypt_envelope(&server, &mobile.public_key_b64(), &tampered_dev),
            Err(CorvusError::PolicyDenied(_))
        ));

        // 4. Emisor distinto al esperado debe rechazarse antes de descifrar.
        let rogue = IdentityKeypair::generate();
        assert!(matches!(
            decrypt_envelope(&server, &rogue.public_key_b64(), &env),
            Err(CorvusError::PolicyDenied(_))
        ));
    }

    #[test]
    fn pairing_single_use_expiry_and_persistence_with_unix_0600() {
        let dir = tempdir().expect("crea tempdir");
        let db_path = dir.path().join("remote.db");
        let manager = RemoteManager::open(&db_path).expect("abre RemoteManager en disco");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&db_path)
                .expect("metadata db")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }

        let initial_pub = manager.identity().public_key_b64();
        let initial_fp = manager.identity().fingerprint_sha256();
        let ticket = manager.start_pairing(300).expect("genera ticket pairing");
        assert_eq!(ticket.pairing_code.len(), 16);
        assert!(ticket.pairing_uri.starts_with("corvus-pair://v1?code="));
        assert!(ticket.pairing_uri.contains(&ticket.pairing_code));
        assert!(ticket.pairing_uri.contains(&ticket.server_pubkey_b64));
        assert!(ticket.pairing_uri.contains(&ticket.fingerprint_sha256));

        // Clave pública inválida (longitud != 32 bytes) debe rechazarse.
        let bad_pub = encode_base64(&[1u8; 16]);
        assert!(
            manager
                .complete_pairing(&ticket.pairing_code, "Pixel 9", &bad_pub)
                .is_err()
        );

        // Emparejamiento válido.
        let mobile = IdentityKeypair::generate();
        let device = manager
            .complete_pairing(&ticket.pairing_code, "Pixel 9", &mobile.public_key_b64())
            .expect("completa pairing");
        assert_eq!(device.name, "Pixel 9");
        assert_eq!(device.last_seq, 0);
        assert!(!device.revoked);

        // Reutilización del mismo código (single-use) debe fallar.
        let mobile2 = IdentityKeypair::generate();
        assert!(matches!(
            manager.complete_pairing(&ticket.pairing_code, "Clone", &mobile2.public_key_b64()),
            Err(CorvusError::PolicyDenied(_))
        ));

        // Ticket expirado (ttl_secs = 0) debe rechazarse.
        let expired_ticket = manager.start_pairing(0).expect("genera ticket expirado");
        assert!(matches!(
            manager.complete_pairing(
                &expired_ticket.pairing_code,
                "Late",
                &mobile2.public_key_b64()
            ),
            Err(CorvusError::PolicyDenied(_))
        ));

        // Reabrir la base de datos conserva identidad y dispositivos.
        drop(manager);
        let reopened = RemoteManager::open(&db_path).expect("reabre RemoteManager");
        assert_eq!(reopened.identity().public_key_b64(), initial_pub);
        assert_eq!(reopened.identity().fingerprint_sha256(), initial_fp);
        let stored = reopened
            .get_device(&device.device_id)
            .expect("consulta dispositivo")
            .expect("dispositivo debe persistir");
        assert_eq!(stored.public_key_b64, mobile.public_key_b64());
    }

    #[test]
    fn anti_replay_rejects_zero_duplicate_and_stale_sequences() {
        let manager = RemoteManager::open_in_memory().expect("abre en memoria");
        let ticket = manager.start_pairing(300).unwrap();
        let mobile = IdentityKeypair::generate();
        let device = manager
            .complete_pairing(&ticket.pairing_code, "iPhone", &mobile.public_key_b64())
            .unwrap();

        let srv_pub = manager.identity().public_key_b64();
        let payload = serde_json::to_vec(&RemoteCommand::Ping).unwrap();

        // seq = 0 debe rechazarse.
        let env_zero = encrypt_envelope(&mobile, &srv_pub, &device.device_id, 0, &payload).unwrap();
        assert!(matches!(
            manager.decrypt_and_verify_command(&env_zero),
            Err(CorvusError::PolicyDenied(_))
        ));

        // seq = 1 válido.
        let env_1 = encrypt_envelope(&mobile, &srv_pub, &device.device_id, 1, &payload).unwrap();
        let (dev_after_1, cmd_1) = manager
            .decrypt_and_verify_command(&env_1)
            .expect("acepta seq=1");
        assert_eq!(dev_after_1.last_seq, 1);
        assert_eq!(cmd_1, RemoteCommand::Ping);

        // Repetición de seq = 1 debe rechazarse.
        assert!(matches!(
            manager.decrypt_and_verify_command(&env_1),
            Err(CorvusError::PolicyDenied(_))
        ));

        // Salto monótono seq = 5 válido.
        let env_5 = encrypt_envelope(&mobile, &srv_pub, &device.device_id, 5, &payload).unwrap();
        let (dev_after_5, _) = manager
            .decrypt_and_verify_command(&env_5)
            .expect("acepta seq=5");
        assert_eq!(dev_after_5.last_seq, 5);

        // Secuencia atrasada seq = 3 (<= last_seq = 5) debe rechazarse.
        let env_3 = encrypt_envelope(&mobile, &srv_pub, &device.device_id, 3, &payload).unwrap();
        assert!(matches!(
            manager.decrypt_and_verify_command(&env_3),
            Err(CorvusError::PolicyDenied(_))
        ));
    }

    #[test]
    fn device_revocation_blocks_commands_and_reports_not_found() {
        let manager = RemoteManager::open_in_memory().expect("abre en memoria");
        assert!(matches!(
            manager.revoke_device("dev-inexistente"),
            Err(CorvusError::NotFound(_))
        ));

        let ticket = manager.start_pairing(300).unwrap();
        let mobile = IdentityKeypair::generate();
        let device = manager
            .complete_pairing(&ticket.pairing_code, "Tablet", &mobile.public_key_b64())
            .unwrap();

        let status_before = manager.status(None).unwrap();
        assert_eq!(status_before.paired_devices, 1);
        assert_eq!(status_before.active_devices, 1);

        manager
            .revoke_device(&device.device_id)
            .expect("revoca dispositivo existente");

        let status_after = manager.status(None).unwrap();
        assert_eq!(status_after.paired_devices, 1);
        assert_eq!(status_after.active_devices, 0);
        assert!(manager.list_devices().unwrap()[0].revoked);

        let payload = serde_json::to_vec(&RemoteCommand::Ping).unwrap();
        let env = encrypt_envelope(
            &mobile,
            &manager.identity().public_key_b64(),
            &device.device_id,
            1,
            &payload,
        )
        .unwrap();
        assert!(matches!(
            manager.decrypt_and_verify_command(&env),
            Err(CorvusError::PolicyDenied(_))
        ));
    }

    #[tokio::test]
    async fn alerts_persist_and_are_returned_encrypted() {
        let manager = RemoteManager::open_in_memory().expect("abre en memoria");
        let ticket = manager.start_pairing(300).unwrap();
        let mobile = IdentityKeypair::generate();
        let device = manager
            .complete_pairing(&ticket.pairing_code, "Watch", &mobile.public_key_b64())
            .unwrap();

        let a1 = manager
            .record_alert(
                RemoteAlertSeverity::Info,
                "Sesión iniciada".to_string(),
                "Worktree listo".to_string(),
                None,
            )
            .unwrap();
        let a2 = manager
            .record_alert(
                RemoteAlertSeverity::Critical,
                "Aprobación requerida".to_string(),
                "Promoción de regla global".to_string(),
                Some("prop-42".to_string()),
            )
            .unwrap();

        let listed = manager.list_alerts().unwrap();
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[0].id, a2.id);
        assert_eq!(listed[1].id, a1.id);
        assert_eq!(manager.status(None).unwrap().pending_alerts, 2);

        let handler = MockActionHandler::with_sample_proposal();
        let req_env = encrypt_envelope(
            &mobile,
            &manager.identity().public_key_b64(),
            &device.device_id,
            1,
            &serde_json::to_vec(&RemoteCommand::ListAlerts).unwrap(),
        )
        .unwrap();
        let reply_env = process_encrypted_envelope(&manager, &handler, &req_env)
            .await
            .expect("procesa ListAlerts");
        let reply_bytes =
            decrypt_envelope(&mobile, &manager.identity().public_key_b64(), &reply_env).unwrap();
        let reply: RemoteReply = serde_json::from_slice(&reply_bytes).unwrap();
        match reply {
            RemoteReply::Alerts(alerts) => {
                assert_eq!(alerts.len(), 2);
                assert_eq!(alerts[0].severity, RemoteAlertSeverity::Critical);
                assert_eq!(alerts[0].proposal_id.as_deref(), Some("prop-42"));
            }
            other => panic!("se esperaba RemoteReply::Alerts y llegó {other:?}"),
        }
    }

    #[tokio::test]
    async fn gateway_http_e2ee_end_to_end_with_mobile_client() {
        let manager = Arc::new(RemoteManager::open_in_memory().expect("abre en memoria"));
        let handler = Arc::new(MockActionHandler::with_sample_proposal());

        let ticket = manager.start_pairing(300).unwrap();
        let mobile = IdentityKeypair::generate();
        let device = manager
            .complete_pairing(&ticket.pairing_code, "Mobile E2E", &mobile.public_key_b64())
            .unwrap();
        manager
            .record_alert(
                RemoteAlertSeverity::Warning,
                "Circuit breaker cerca del límite".to_string(),
                "8 de 10 iteraciones".to_string(),
                Some("prop-42".to_string()),
            )
            .unwrap();

        let gw = RemoteGateway::start("127.0.0.1:0", Arc::clone(&manager), handler.clone())
            .await
            .expect("inicia RemoteGateway");
        let addr = gw.addr();
        let srv_pub = manager.identity().public_key_b64();

        // Helper local para enviar comando cifrado vía HTTP y descifrar RemoteReply.
        async fn call_gateway(
            addr: SocketAddr,
            mobile: &IdentityKeypair,
            srv_pub: &str,
            device_id: &str,
            seq: u64,
            cmd: RemoteCommand,
        ) -> RemoteReply {
            let env = encrypt_envelope(
                mobile,
                srv_pub,
                device_id,
                seq,
                &serde_json::to_vec(&cmd).unwrap(),
            )
            .unwrap();
            let body = serde_json::to_vec(&env).unwrap();
            let (status, resp_body) =
                send_http_request(addr, "POST", "/v1/e2ee/command", None, &body).await;
            assert_eq!(status, 200, "respuesta inesperada: {resp_body}");
            let reply_env: EncryptedEnvelope = serde_json::from_str(&resp_body).unwrap();
            let plain = decrypt_envelope(mobile, srv_pub, &reply_env).unwrap();
            serde_json::from_slice(&plain).unwrap()
        }

        // 1. Ping -> Pong
        let pong = call_gateway(
            addr,
            &mobile,
            &srv_pub,
            &device.device_id,
            1,
            RemoteCommand::Ping,
        )
        .await;
        assert_eq!(
            pong,
            RemoteReply::Pong {
                server_version: env!("CARGO_PKG_VERSION").to_string()
            }
        );

        // 2. ListPendingInbox
        let inbox = call_gateway(
            addr,
            &mobile,
            &srv_pub,
            &device.device_id,
            2,
            RemoteCommand::ListPendingInbox,
        )
        .await;
        match inbox {
            RemoteReply::PendingInbox(items) => {
                assert_eq!(items.len(), 1);
                assert_eq!(items[0].id, "prop-42");
            }
            other => panic!("se esperaba PendingInbox, llegó {other:?}"),
        }

        // 3. DecideInbox válido
        let decided = call_gateway(
            addr,
            &mobile,
            &srv_pub,
            &device.device_id,
            3,
            RemoteCommand::DecideInbox {
                proposal_id: "prop-42".to_string(),
                approve: true,
                note: Some("aprobado desde teléfono".to_string()),
            },
        )
        .await;
        assert_eq!(
            decided,
            RemoteReply::InboxDecided {
                proposal_id: "prop-42".to_string(),
                approved: true,
                status: "approved".to_string(),
            }
        );
        assert_eq!(
            handler.last_decider_device.lock().unwrap().as_deref(),
            Some(device.device_id.as_str())
        );

        // 4. DecideInbox sobre propuesta inexistente debe encapsular error cifrado en RemoteReply::Error
        let err_reply = call_gateway(
            addr,
            &mobile,
            &srv_pub,
            &device.device_id,
            4,
            RemoteCommand::DecideInbox {
                proposal_id: "prop-missing".to_string(),
                approve: false,
                note: None,
            },
        )
        .await;
        match err_reply {
            RemoteReply::Error { code, message } => {
                assert_eq!(code, "not_found");
                assert!(message.contains("prop-missing"));
            }
            other => panic!("se esperaba RemoteReply::Error, llegó {other:?}"),
        }

        // 5. ListAlerts
        let alerts = call_gateway(
            addr,
            &mobile,
            &srv_pub,
            &device.device_id,
            5,
            RemoteCommand::ListAlerts,
        )
        .await;
        match alerts {
            RemoteReply::Alerts(list) => assert_eq!(list.len(), 1),
            other => panic!("se esperaba Alerts, llegó {other:?}"),
        }

        gw.shutdown().await;
    }

    #[tokio::test]
    async fn gateway_http_rejects_invalid_routes_oversized_and_unauthenticated_bodies() {
        let manager = Arc::new(RemoteManager::open_in_memory().expect("abre en memoria"));
        let handler = Arc::new(MockActionHandler::with_sample_proposal());

        let ticket = manager.start_pairing(300).unwrap();
        let mobile = IdentityKeypair::generate();
        let device = manager
            .complete_pairing(&ticket.pairing_code, "Client", &mobile.public_key_b64())
            .unwrap();
        let srv_pub = manager.identity().public_key_b64();

        let gw = RemoteGateway::start("127.0.0.1:0", Arc::clone(&manager), handler)
            .await
            .expect("inicia RemoteGateway");
        let addr = gw.addr();

        // 1. Ruta desconocida -> 404
        let (st_404, _) = send_http_request(addr, "POST", "/v1/unknown", None, b"{}").await;
        assert_eq!(st_404, 404);

        // 2. Método distinto de POST -> 405
        let (st_405, _) = send_http_request(addr, "GET", "/v1/e2ee/command", None, b"").await;
        assert_eq!(st_405, 405);

        // 3. Cuerpo mayor de 256 KiB -> 413
        let (st_413, _) =
            send_http_request(addr, "POST", "/v1/e2ee/command", Some(256 * 1024 + 1), b"").await;
        assert_eq!(st_413, 413);

        // 4. JSON inválido -> 400
        let (st_400, _) =
            send_http_request(addr, "POST", "/v1/e2ee/command", None, b"{not-json").await;
        assert_eq!(st_400, 400);

        // 5. Dispositivo desconocido -> 403
        let rogue = IdentityKeypair::generate();
        let unknown_env = encrypt_envelope(
            &rogue,
            &srv_pub,
            "dev-unknown",
            1,
            &serde_json::to_vec(&RemoteCommand::Ping).unwrap(),
        )
        .unwrap();
        let (st_unknown, _) = send_http_request(
            addr,
            "POST",
            "/v1/e2ee/command",
            None,
            &serde_json::to_vec(&unknown_env).unwrap(),
        )
        .await;
        assert_eq!(st_unknown, 403);

        // 6. Sobre válido seq=1 -> 200; replay seq=1 -> 403
        let valid_env = encrypt_envelope(
            &mobile,
            &srv_pub,
            &device.device_id,
            1,
            &serde_json::to_vec(&RemoteCommand::Ping).unwrap(),
        )
        .unwrap();
        let valid_json = serde_json::to_vec(&valid_env).unwrap();
        let (st_ok, _) =
            send_http_request(addr, "POST", "/v1/e2ee/command", None, &valid_json).await;
        assert_eq!(st_ok, 200);
        let (st_replay, _) =
            send_http_request(addr, "POST", "/v1/e2ee/command", None, &valid_json).await;
        assert_eq!(st_replay, 403);

        // 7. Ciphertext manipulado con seq=2 -> 403
        let mut tampered = encrypt_envelope(
            &mobile,
            &srv_pub,
            &device.device_id,
            2,
            &serde_json::to_vec(&RemoteCommand::Ping).unwrap(),
        )
        .unwrap();
        let mut ct = decode_base64(&tampered.ciphertext_b64).unwrap();
        ct[0] ^= 0xff;
        tampered.ciphertext_b64 = encode_base64(&ct);
        let (st_tamper, _) = send_http_request(
            addr,
            "POST",
            "/v1/e2ee/command",
            None,
            &serde_json::to_vec(&tampered).unwrap(),
        )
        .await;
        assert_eq!(st_tamper, 403);

        // 8. Dispositivo revocado con seq=2 -> 403
        manager.revoke_device(&device.device_id).unwrap();
        let after_revoke = encrypt_envelope(
            &mobile,
            &srv_pub,
            &device.device_id,
            2,
            &serde_json::to_vec(&RemoteCommand::Ping).unwrap(),
        )
        .unwrap();
        let (st_revoked, _) = send_http_request(
            addr,
            "POST",
            "/v1/e2ee/command",
            None,
            &serde_json::to_vec(&after_revoke).unwrap(),
        )
        .await;
        assert_eq!(st_revoked, 403);

        gw.shutdown().await;
    }
}
