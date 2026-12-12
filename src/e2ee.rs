//! End-to-End Encrypted (E2EE) Agent-to-Agent Channel Cryptography
//! Scheme: `e2ee-x25519-chacha20poly1305`
//!  - Static recipient X25519 keypair stored strictly locally in `.oic/current_run.json`.
//!  - Per-message ephemeral sender X25519 keypair + RFC 7748 ECDH shared secret.
//!  - HKDF-SHA256 key derivation bound to `openic-e2ee-v1` + topic context.
//!  - ChaCha20-Poly1305 AEAD authenticated ciphertext + 96-bit random nonce.

use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use ring::aead::{Aad, LessSafeKey, Nonce, UnboundKey, CHACHA20_POLY1305};
use ring::hkdf::{Salt, HKDF_SHA256};
use ring::rand::{SecureRandom, SystemRandom};

use crate::models::OicError;

pub const CIPHER_MODE_E2EE: &str = "e2ee-x25519-chacha20poly1305";
const X25519_BASEPOINT: [u8; 32] = [
    9, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
];

#[derive(Debug, Clone)]
pub struct EncryptedEnvelope {
    pub cipher_mode: String,
    pub payload_b64: String,
    pub nonce_b64: String,
    pub sender_pubkey_b64: String,
}

type Gf = [i64; 16];

fn car25519(o: &mut Gf) {
    for _ in 0..2 {
        for i in 0..16 {
            o[i] += 1i64 << 16;
            let c = o[i] >> 16;
            if i < 15 {
                o[i + 1] += c - 1;
            } else {
                o[0] += 38 * (c - 1);
            }
            o[i] -= c << 16;
        }
    }
}

fn sel25519(p: &mut Gf, q: &mut Gf, b: i64) {
    let c = !(b - 1);
    for i in 0..16 {
        let t = c & (p[i] ^ q[i]);
        p[i] ^= t;
        q[i] ^= t;
    }
}

fn pack25519(o: &mut [u8; 32], n: &Gf) {
    let mut t = *n;
    car25519(&mut t);
    car25519(&mut t);
    car25519(&mut t);
    let mut m = [0i64; 16];
    for _ in 0..2 {
        m[0] = t[0] - 0xffed;
        for i in 1..15 {
            m[i] = t[i] - 0xffff - ((m[i - 1] >> 16) & 1);
            m[i - 1] &= 0xffff;
        }
        m[15] = t[15] - 0x7fff - ((m[14] >> 16) & 1);
        let b = (m[15] >> 16) & 1;
        m[14] &= 0xffff;
        sel25519(&mut t, &mut m, 1 - b);
    }
    for i in 0..16 {
        o[2 * i] = (t[i] & 0xff) as u8;
        o[2 * i + 1] = ((t[i] >> 8) & 0xff) as u8;
    }
}

fn unpack25519(o: &mut Gf, n: &[u8; 32]) {
    for i in 0..16 {
        o[i] = (n[2 * i] as i64) + ((n[2 * i + 1] as i64) << 8);
    }
    o[15] &= 0x7fff;
}

fn fadd(o: &mut Gf, a: &Gf, b: &Gf) {
    for i in 0..16 {
        o[i] = a[i] + b[i];
    }
}

fn fsub(o: &mut Gf, a: &Gf, b: &Gf) {
    for i in 0..16 {
        o[i] = a[i] - b[i];
    }
}

fn fmul(o: &mut Gf, a: &Gf, b: &Gf) {
    let mut t = [0i64; 31];
    for i in 0..16 {
        for j in 0..16 {
            t[i + j] += a[i] * b[j];
        }
    }
    for i in 0..15 {
        t[i] += 38 * t[i + 16];
    }
    for i in 0..16 {
        o[i] = t[i];
    }
    car25519(o);
    car25519(o);
}

fn fsqr(o: &mut Gf, a: &Gf) {
    fmul(o, a, a);
}

fn finv25519(o: &mut Gf, i_in: &Gf) {
    let mut c = *i_in;
    for a in (0..=253).rev() {
        let mut next = [0i64; 16];
        fsqr(&mut next, &c);
        c = next;
        if a != 2 && a != 4 {
            let mut prod = [0i64; 16];
            fmul(&mut prod, &c, i_in);
            c = prod;
        }
    }
    *o = c;
}

/// Exact RFC 7748 X25519 scalar multiplication: `X25519(scalar, point)`.
pub fn x25519(scalar: &[u8; 32], point: &[u8; 32]) -> [u8; 32] {
    let mut z = *scalar;
    z[0] &= 248;
    z[31] = (z[31] & 127) | 64;

    let mut x = [0i64; 16];
    unpack25519(&mut x, point);

    let mut a = [0i64; 16];
    let mut b = x;
    let mut c = [0i64; 16];
    let mut d = [0i64; 16];
    a[0] = 1;
    d[0] = 1;

    let mut f121665 = [0i64; 16];
    f121665[0] = 0xdb41;
    f121665[1] = 1;

    for i in (0..=254).rev() {
        let r = ((z[i >> 3] >> (i & 7)) & 1) as i64;
        sel25519(&mut a, &mut b, r);
        sel25519(&mut c, &mut d, r);

        let mut e = [0i64; 16];
        fadd(&mut e, &a, &c);
        let mut a_sub_c = [0i64; 16];
        fsub(&mut a_sub_c, &a, &c);
        a = a_sub_c;

        let mut c_add_d = [0i64; 16];
        fadd(&mut c_add_d, &b, &d);
        c = c_add_d;

        let mut b_sub_d = [0i64; 16];
        fsub(&mut b_sub_d, &b, &d);
        b = b_sub_d;

        fsqr(&mut d, &e);
        let mut f = [0i64; 16];
        fsqr(&mut f, &a);

        let mut a_mul_c = [0i64; 16];
        fmul(&mut a_mul_c, &c, &a);
        a = a_mul_c;

        let mut c_mul_e = [0i64; 16];
        fmul(&mut c_mul_e, &b, &e);
        c = c_mul_e;

        fadd(&mut e, &a, &c);
        let mut a_minus_c = [0i64; 16];
        fsub(&mut a_minus_c, &a, &c);
        a = a_minus_c;
        fsqr(&mut b, &a);
        fsub(&mut c, &d, &f);

        fmul(&mut a, &c, &f121665);
        let mut a_plus_d = [0i64; 16];
        fadd(&mut a_plus_d, &a, &d);
        a = a_plus_d;

        let mut next_c = [0i64; 16];
        fmul(&mut next_c, &c, &a);
        c = next_c;

        fmul(&mut a, &d, &f);
        fmul(&mut d, &b, &x);
        fsqr(&mut b, &e);

        sel25519(&mut a, &mut b, r);
        sel25519(&mut c, &mut d, r);
    }

    let mut inv_c = [0i64; 16];
    finv25519(&mut inv_c, &c);
    let mut res = [0i64; 16];
    fmul(&mut res, &a, &inv_c);
    let mut out = [0u8; 32];
    pack25519(&mut out, &res);
    out
}

/// Generates a fresh X25519 keypair encoded in standard Base64: `(secret_b64, public_b64)`.
pub fn generate_keypair_b64() -> Result<(String, String), OicError> {
    let rng = SystemRandom::new();
    let mut secret = [0u8; 32];
    rng.fill(&mut secret)
        .map_err(|_| OicError::General("CSPRNG failed generating X25519 secret key".to_string()))?;
    secret[0] &= 248;
    secret[31] = (secret[31] & 127) | 64;
    let public = x25519(&secret, &X25519_BASEPOINT);
    Ok((B64.encode(secret), B64.encode(public)))
}

struct ChaChaKeyLen;
impl ring::hkdf::KeyType for ChaChaKeyLen {
    fn len(&self) -> usize {
        32
    }
}

fn derive_aead_key(
    shared_secret: &[u8; 32],
    sender_pub: &[u8; 32],
    recipient_pub: &[u8; 32],
    topic: &str,
) -> Result<LessSafeKey, OicError> {
    let mut all_zero = 0u8;
    for b in shared_secret {
        all_zero |= *b;
    }
    if all_zero == 0 {
        return Err(OicError::General(
            "rejected low-order X25519 public key".to_string(),
        ));
    }

    let mut salt_bytes = [0u8; 64];
    salt_bytes[..32].copy_from_slice(sender_pub);
    salt_bytes[32..].copy_from_slice(recipient_pub);
    let salt = Salt::new(HKDF_SHA256, &salt_bytes);
    let prk = salt.extract(shared_secret);

    let info_label = format!("openic-e2ee-v1:{topic}");
    let info_slices = [info_label.as_bytes()];
    let okm = prk
        .expand(&info_slices, ChaChaKeyLen)
        .map_err(|_| OicError::General("HKDF expansion failed".to_string()))?;

    let mut key_bytes = [0u8; 32];
    okm.fill(&mut key_bytes)
        .map_err(|_| OicError::General("HKDF key fill failed".to_string()))?;

    let unbound = UnboundKey::new(&CHACHA20_POLY1305, &key_bytes)
        .map_err(|_| OicError::General("ChaCha20-Poly1305 key init failed".to_string()))?;
    Ok(LessSafeKey::new(unbound))
}

fn decode_32_b64(label: &str, raw: &str) -> Result<[u8; 32], OicError> {
    let bytes = B64
        .decode(raw.trim())
        .map_err(|e| OicError::General(format!("invalid base64 in {label}: {e}")))?;
    if bytes.len() != 32 {
        return Err(OicError::General(format!(
            "invalid {label} length: expected 32 bytes, got {}",
            bytes.len()
        )));
    }
    let mut arr = [0u8; 32];
    arr.copy_from_slice(&bytes);
    Ok(arr)
}

/// Encrypts `plaintext` end-to-end to `recipient_pubkey_b64` using an ephemeral X25519 sender keypair.
pub fn encrypt_to_peer(
    recipient_pubkey_b64: &str,
    topic: &str,
    plaintext: &str,
) -> Result<EncryptedEnvelope, OicError> {
    let recipient_pub = decode_32_b64("recipient channelPubKey", recipient_pubkey_b64)?;
    let rng = SystemRandom::new();

    let mut ephem_secret = [0u8; 32];
    rng.fill(&mut ephem_secret)
        .map_err(|_| OicError::General("CSPRNG failed generating ephemeral key".to_string()))?;
    ephem_secret[0] &= 248;
    ephem_secret[31] = (ephem_secret[31] & 127) | 64;
    let ephem_pub = x25519(&ephem_secret, &X25519_BASEPOINT);

    let shared = x25519(&ephem_secret, &recipient_pub);
    let key = derive_aead_key(&shared, &ephem_pub, &recipient_pub, topic)?;

    let mut nonce_bytes = [0u8; 12];
    rng.fill(&mut nonce_bytes)
        .map_err(|_| OicError::General("CSPRNG failed generating AEAD nonce".to_string()))?;

    let mut in_out = plaintext.as_bytes().to_vec();
    key.seal_in_place_append_tag(
        Nonce::assume_unique_for_key(nonce_bytes),
        Aad::from(topic.as_bytes()),
        &mut in_out,
    )
    .map_err(|_| OicError::General("E2EE AEAD encryption failed".to_string()))?;

    Ok(EncryptedEnvelope {
        cipher_mode: CIPHER_MODE_E2EE.to_string(),
        payload_b64: B64.encode(&in_out),
        nonce_b64: B64.encode(nonce_bytes),
        sender_pubkey_b64: B64.encode(ephem_pub),
    })
}

/// Decrypts an incoming `e2ee-x25519-chacha20poly1305` envelope using our local `secret_key_b64`.
pub fn decrypt_from_peer(
    recipient_secret_b64: &str,
    sender_pubkey_b64: &str,
    nonce_b64: &str,
    payload_b64: &str,
    topic: &str,
) -> Result<String, OicError> {
    let my_secret = decode_32_b64("workspace channelSecretKey", recipient_secret_b64)?;
    let my_pub = x25519(&my_secret, &X25519_BASEPOINT);
    let sender_pub = decode_32_b64("senderPubKey", sender_pubkey_b64)?;

    let nonce_vec = B64
        .decode(nonce_b64.trim())
        .map_err(|e| OicError::General(format!("invalid E2EE nonce base64: {e}")))?;
    if nonce_vec.len() != 12 {
        return Err(OicError::General(format!(
            "invalid E2EE nonce length: {}",
            nonce_vec.len()
        )));
    }
    let mut nonce_bytes = [0u8; 12];
    nonce_bytes.copy_from_slice(&nonce_vec);

    let mut buf = B64
        .decode(payload_b64.trim())
        .map_err(|e| OicError::General(format!("invalid E2EE payload base64: {e}")))?;

    let shared = x25519(&my_secret, &sender_pub);
    let key = derive_aead_key(&shared, &sender_pub, &my_pub, topic)?;

    let plain_bytes = key
        .open_in_place(
            Nonce::assume_unique_for_key(nonce_bytes),
            Aad::from(topic.as_bytes()),
            &mut buf,
        )
        .map_err(|_| {
            OicError::General(
                "E2EE authentication/decryption failed (wrong recipient key or tampered ciphertext)"
                    .to_string(),
            )
        })?;

    String::from_utf8(plain_bytes.to_vec())
        .map_err(|e| OicError::General(format!("decrypted payload is not valid UTF-8: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_rfc7748_official_test_vector() {
        // RFC 7748 Section 6.1 test vector #1
        let alice_priv: [u8; 32] = [
            0x77, 0x07, 0x6d, 0x0a, 0x73, 0x18, 0xa5, 0x7d, 0x3c, 0x16, 0xc1, 0x72, 0x51, 0xb2,
            0x66, 0x45, 0xdf, 0x4c, 0x2f, 0x87, 0xeb, 0xc0, 0x99, 0x2a, 0xb1, 0x77, 0xfb, 0xa5,
            0x1d, 0xb9, 0x2c, 0x2a,
        ];
        let u_coord: [u8; 32] = [
            0xde, 0x9e, 0xdb, 0x7d, 0x7b, 0x7d, 0xc1, 0xb4, 0xd3, 0x5b, 0x61, 0xc2, 0xec, 0xe4,
            0x35, 0x37, 0x3f, 0x83, 0x43, 0xc8, 0x5b, 0x78, 0x67, 0x4d, 0xad, 0xfc, 0x7e, 0x14,
            0x6f, 0x88, 0x2b, 0x4f,
        ];
        let expected: [u8; 32] = [
            0x4a, 0x5d, 0x9d, 0x5b, 0xa4, 0xce, 0x2d, 0xe1, 0x72, 0x8e, 0x3b, 0xf4, 0x80, 0x35,
            0x0f, 0x25, 0xe0, 0x7e, 0x21, 0xc9, 0x47, 0xd1, 0x9e, 0x33, 0x76, 0xf0, 0x9b, 0x3c,
            0x1e, 0x16, 0x17, 0x42,
        ];
        assert_eq!(x25519(&alice_priv, &u_coord), expected);
    }

    #[test]
    fn roundtrip_e2ee_envelope() {
        let (bob_sec, bob_pub) = generate_keypair_b64().unwrap();
        let msg = "PTAT current trimmed to 140 nA @ 27C; handoff transient startup check";
        let env = encrypt_to_peer(&bob_pub, "handoff", msg).unwrap();
        assert_eq!(env.cipher_mode, CIPHER_MODE_E2EE);

        let dec = decrypt_from_peer(
            &bob_sec,
            &env.sender_pubkey_b64,
            &env.nonce_b64,
            &env.payload_b64,
            "handoff",
        )
        .unwrap();
        assert_eq!(dec, msg);

        // Wrong topic AAD must fail authentication
        assert!(decrypt_from_peer(
            &bob_sec,
            &env.sender_pubkey_b64,
            &env.nonce_b64,
            &env.payload_b64,
            "tampered-topic",
        )
        .is_err());
    }
}
