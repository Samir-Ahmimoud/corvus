//! Primitivas criptográficas E2EE (`X25519` + `HKDF-SHA256` + `ChaCha20-Poly1305`) y Base64 estándar.

use std::fmt::{self, Write as _};

use chacha20poly1305::{
    ChaCha20Poly1305, Nonce,
    aead::{Aead, Generate, KeyInit, Payload},
};
use corvus_core::{CorvusError, EncryptedEnvelope, Result};
use sha2::{Digest, Sha256};
use x25519_dalek::{PublicKey, StaticSecret};
use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

const BASE64_ALPHABET: &[u8; 64] =
    b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
const HKDF_SALT: &[u8] = b"corvus-remote-salt-v1";
const ENVELOPE_CONTEXT_INFO: &[u8] = b"corvus-e2ee-v1";
const NONCE_LEN: usize = 12;

/// Codifica bytes arbitrarios en Base64 estándar RFC 4648 con relleno `=`.
#[must_use]
pub fn encode_base64(bytes: &[u8]) -> String {
    if bytes.is_empty() {
        return String::new();
    }

    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0];
        let b1 = chunk.get(1).copied().unwrap_or(0);
        let b2 = chunk.get(2).copied().unwrap_or(0);

        out.push(BASE64_ALPHABET[(b0 >> 2) as usize] as char);
        out.push(BASE64_ALPHABET[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);

        if chunk.len() > 1 {
            out.push(BASE64_ALPHABET[(((b1 & 0x0f) << 2) | (b2 >> 6)) as usize] as char);
        } else {
            out.push('=');
        }

        if chunk.len() > 2 {
            out.push(BASE64_ALPHABET[(b2 & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

fn decode_base64_char(byte: u8) -> Result<u8> {
    match byte {
        b'A'..=b'Z' => Ok(byte - b'A'),
        b'a'..=b'z' => Ok(byte - b'a' + 26),
        b'0'..=b'9' => Ok(byte - b'0' + 52),
        b'+' => Ok(62),
        b'/' => Ok(63),
        _ => Err(CorvusError::Config(format!(
            "Carácter Base64 inválido: 0x{byte:02x}"
        ))),
    }
}

/// Decodifica una cadena Base64 estándar RFC 4648 validando longitud, alfabeto y relleno.
pub fn decode_base64(raw: &str) -> Result<Vec<u8>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }

    let bytes = trimmed.as_bytes();
    if !bytes.len().is_multiple_of(4) {
        return Err(CorvusError::Config(
            "Base64 inválido: la longitud debe ser múltiplo de 4".to_string(),
        ));
    }

    let mut out = Vec::with_capacity((bytes.len() / 4) * 3);
    let (chunks, _) = bytes.as_chunks::<4>();
    for (idx, chunk) in chunks.iter().enumerate() {
        let is_last = (idx + 1) * 4 == bytes.len();
        let (c0, c1, c2, c3) = (chunk[0], chunk[1], chunk[2], chunk[3]);

        if c0 == b'=' || c1 == b'=' {
            return Err(CorvusError::Config(
                "Base64 inválido: relleno '=' en posición inicial".to_string(),
            ));
        }

        let v0 = decode_base64_char(c0)?;
        let v1 = decode_base64_char(c1)?;
        out.push((v0 << 2) | (v1 >> 4));

        if c2 == b'=' {
            if c3 != b'=' || !is_last || (v1 & 0x0f) != 0 {
                return Err(CorvusError::Config(
                    "Base64 inválido: bloque de relleno '==' malformado".to_string(),
                ));
            }
            break;
        }

        let v2 = decode_base64_char(c2)?;
        out.push((v1 << 4) | (v2 >> 2));

        if c3 == b'=' {
            if !is_last || (v2 & 0x03) != 0 {
                return Err(CorvusError::Config(
                    "Base64 inválido: bloque de relleno '=' malformado".to_string(),
                ));
            }
            break;
        }

        let v3 = decode_base64_char(c3)?;
        out.push((v2 << 6) | v3);
    }

    Ok(out)
}

/// Calcula `HMAC-SHA256(key, data)` conforme a RFC 2104 limpiando buffers intermedios en memoria.
#[must_use]
pub fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    const BLOCK_SIZE: usize = 64;

    let mut key_block = [0u8; BLOCK_SIZE];
    if key.len() > BLOCK_SIZE {
        let hashed: [u8; 32] = Sha256::digest(key).into();
        key_block[..32].copy_from_slice(&hashed);
    } else {
        key_block[..key.len()].copy_from_slice(key);
    }

    let mut ipad = [0x36u8; BLOCK_SIZE];
    let mut opad = [0x5cu8; BLOCK_SIZE];
    for ((in_byte, out_byte), key_byte) in
        ipad.iter_mut().zip(opad.iter_mut()).zip(key_block.iter())
    {
        *in_byte ^= *key_byte;
        *out_byte ^= *key_byte;
    }

    let mut inner = Sha256::new();
    inner.update(ipad);
    inner.update(data);
    let mut inner_hash: [u8; 32] = inner.finalize().into();

    let mut outer = Sha256::new();
    outer.update(opad);
    outer.update(inner_hash);
    let mac: [u8; 32] = outer.finalize().into();

    key_block.zeroize();
    ipad.zeroize();
    opad.zeroize();
    inner_hash.zeroize();

    mac
}

/// Deriva 32 bytes de material criptográfico usando HKDF-SHA256 (RFC 5869 Extract + 1 bloque Expand).
#[must_use]
pub fn hkdf_sha256(ikm: &[u8], salt: &[u8], info: &[u8]) -> [u8; 32] {
    let zero_salt = [0u8; 32];
    let actual_salt = if salt.is_empty() {
        &zero_salt[..]
    } else {
        salt
    };

    let mut prk = hmac_sha256(actual_salt, ikm);
    let mut expand_input = Vec::with_capacity(info.len() + 1);
    expand_input.extend_from_slice(info);
    expand_input.push(0x01);

    let okm = hmac_sha256(&prk, &expand_input);
    prk.zeroize();
    okm
}

/// Par de claves de identidad `X25519` persistente cuya clave privada se limpia al liberarse.
#[derive(Clone)]
pub struct IdentityKeypair {
    secret: StaticSecret,
    public: PublicKey,
}

impl ZeroizeOnDrop for IdentityKeypair {}

impl fmt::Debug for IdentityKeypair {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("IdentityKeypair")
            .field("public_key_b64", &self.public_key_b64())
            .field("fingerprint_sha256", &self.fingerprint_sha256())
            .field("secret", &"[REDACTED]")
            .finish()
    }
}

impl IdentityKeypair {
    /// Genera un par de claves `X25519` nuevo usando el CSPRNG del sistema operativo.
    #[must_use]
    pub fn generate() -> Self {
        let secret = StaticSecret::random();
        let public = PublicKey::from(&secret);
        Self { secret, public }
    }

    /// Reconstruye el par de claves a partir de los 32 bytes de la clave privada.
    #[must_use]
    pub fn from_secret_bytes(bytes: [u8; 32]) -> Self {
        let secret = StaticSecret::from(bytes);
        let public = PublicKey::from(&secret);
        Self { secret, public }
    }

    /// Devuelve una copia de los 32 bytes de la clave privada (para persistencia segura).
    #[must_use]
    pub fn secret_bytes(&self) -> [u8; 32] {
        self.secret.to_bytes()
    }

    /// Devuelve los 32 bytes de la clave pública `X25519`.
    #[must_use]
    pub fn public_key_bytes(&self) -> [u8; 32] {
        self.public.to_bytes()
    }

    /// Devuelve la clave pública codificada en Base64 estándar.
    #[must_use]
    pub fn public_key_b64(&self) -> String {
        encode_base64(&self.public_key_bytes())
    }

    /// Devuelve la huella digital SHA-256 en hexadecimal minúscula de la clave pública.
    #[must_use]
    pub fn fingerprint_sha256(&self) -> String {
        let digest: [u8; 32] = Sha256::digest(self.public_key_bytes()).into();
        let mut hex = String::with_capacity(64);
        for byte in digest {
            let _ = write!(hex, "{byte:02x}");
        }
        hex
    }

    /// Deriva una clave simétrica de 32 bytes mediante ECDH `X25519` y `HKDF-SHA256`.
    #[must_use]
    pub fn derive_session_key(
        &self,
        peer_pubkey: &[u8; 32],
        context_info: &[u8],
    ) -> Zeroizing<[u8; 32]> {
        let peer = PublicKey::from(*peer_pubkey);
        let shared = self.secret.diffie_hellman(&peer);
        let mut derived = hkdf_sha256(shared.as_bytes(), HKDF_SALT, context_info);
        let mut key = Zeroizing::new([0u8; 32]);
        key.copy_from_slice(&derived);
        derived.zeroize();
        drop(shared);
        key
    }
}

/// Decodifica y valida una clave pública `X25519` de exactamente 32 bytes en Base64.
pub fn parse_pubkey_b64(raw: &str) -> Result<[u8; 32]> {
    let decoded = decode_base64(raw)?;
    let len = decoded.len();
    decoded.try_into().map_err(|_| {
        CorvusError::Config(format!(
            "Clave pública X25519 inválida: se esperaban 32 bytes y se recibieron {len}"
        ))
    })
}

fn envelope_aad(device_id: &str, seq: u64) -> String {
    format!("corvus-e2ee-v1:{device_id}:{seq}")
}

fn cipher_for_peer(local: &IdentityKeypair, peer_pub: &[u8; 32]) -> Result<ChaCha20Poly1305> {
    let session_key = local.derive_session_key(peer_pub, ENVELOPE_CONTEXT_INFO);
    ChaCha20Poly1305::new_from_slice(session_key.as_slice())
        .map_err(|e| CorvusError::PolicyDenied(format!("clave AEAD inválida: {e}")))
}

/// Cifra `plaintext` con `ChaCha20-Poly1305` usando la clave compartida `X25519` + `HKDF-SHA256`.
pub fn encrypt_envelope(
    local: &IdentityKeypair,
    peer_pub_b64: &str,
    device_id: &str,
    seq: u64,
    plaintext: &[u8],
) -> Result<EncryptedEnvelope> {
    let peer_pub = parse_pubkey_b64(peer_pub_b64)?;
    let cipher = cipher_for_peer(local, &peer_pub)?;

    let nonce = Nonce::generate();
    let aad = envelope_aad(device_id, seq);
    let ciphertext = cipher
        .encrypt(
            &nonce,
            Payload {
                msg: plaintext,
                aad: aad.as_bytes(),
            },
        )
        .map_err(|e| CorvusError::PolicyDenied(format!("error cifrando sobre E2EE: {e}")))?;

    Ok(EncryptedEnvelope {
        device_id: device_id.to_string(),
        seq,
        nonce_b64: encode_base64(nonce.as_slice()),
        ciphertext_b64: encode_base64(&ciphertext),
        sender_pubkey_b64: local.public_key_b64(),
    })
}

/// Autentica la identidad esperada del emisor y descifra un [`EncryptedEnvelope`].
pub fn decrypt_envelope(
    local: &IdentityKeypair,
    expected_peer_pub_b64: &str,
    env: &EncryptedEnvelope,
) -> Result<Vec<u8>> {
    if env.sender_pubkey_b64 != expected_peer_pub_b64 {
        return Err(CorvusError::PolicyDenied(
            "clave pública del emisor no coincide con el dispositivo emparejado".to_string(),
        ));
    }

    let peer_pub = parse_pubkey_b64(expected_peer_pub_b64)?;
    let nonce_bytes = decode_base64(&env.nonce_b64)
        .map_err(|e| CorvusError::PolicyDenied(format!("nonce Base64 inválido: {e}")))?;
    let nonce_arr: [u8; NONCE_LEN] = nonce_bytes.try_into().map_err(|v: Vec<u8>| {
        CorvusError::PolicyDenied(format!(
            "longitud de nonce inválida: se esperaban {NONCE_LEN} bytes y se recibieron {}",
            v.len()
        ))
    })?;
    let nonce = Nonce::from(nonce_arr);

    let ciphertext = decode_base64(&env.ciphertext_b64)
        .map_err(|e| CorvusError::PolicyDenied(format!("ciphertext Base64 inválido: {e}")))?;

    let cipher = cipher_for_peer(local, &peer_pub)?;
    let aad = envelope_aad(&env.device_id, env.seq);
    cipher
        .decrypt(
            &nonce,
            Payload {
                msg: ciphertext.as_slice(),
                aad: aad.as_bytes(),
            },
        )
        .map_err(|_| {
            CorvusError::PolicyDenied(
                "fallo de autenticación AEAD al descifrar sobre E2EE".to_string(),
            )
        })
}
