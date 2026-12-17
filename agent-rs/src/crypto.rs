//! Wire-compatible crypto for the BlockNexus Agent <-> Panel channel.
//!
//! Mirrors `agent/src/crypto.js` (and `panel/crypto.js`) byte for byte:
//! HKDF-SHA256 labels `blocknexus/*`, HMAC-SHA256 proofs, and AES-256-GCM
//! frames shaped `[version=1][prefix:4][counter:8 BE][ciphertext+tag]`.

use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Nonce};
use anyhow::{bail, Result};
use hkdf::Hkdf;
use hmac::{Hmac, Mac};
use rand::rngs::OsRng;
use rand::RngCore;
use sha2::Sha256;

type HmacSha256 = Hmac<Sha256>;

pub const FRAME_VERSION: u8 = 0x01;
pub const NONCE_LEN: usize = 16;
pub const KEY_LEN: usize = 32;
pub const FRAME_HEADER_LEN: usize = 1 + 4 + 8;
pub const GCM_TAG_LEN: usize = 16;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Keys {
    pub k_a2p: [u8; KEY_LEN],
    pub k_p2a: [u8; KEY_LEN],
    pub k_proof: [u8; KEY_LEN],
}

fn hkdf32(ikm: &[u8], salt: &[u8], info: &[u8]) -> [u8; KEY_LEN] {
    let hk = Hkdf::<Sha256>::new(Some(salt), ikm);
    let mut okm = [0u8; KEY_LEN];
    hk.expand(info, &mut okm)
        .expect("32-byte HKDF output is always valid for SHA-256");
    okm
}

/// HKDF token expansion, salt = nonceClient || nonceServer.
pub fn derive_keys(token: &[u8], nonce_c: &[u8; NONCE_LEN], nonce_p: &[u8; NONCE_LEN]) -> Keys {
    let mut salt = [0u8; NONCE_LEN * 2];
    salt[..NONCE_LEN].copy_from_slice(nonce_c);
    salt[NONCE_LEN..].copy_from_slice(nonce_p);
    Keys {
        k_a2p: hkdf32(token, &salt, b"blocknexus/a2p"),
        k_p2a: hkdf32(token, &salt, b"blocknexus/p2a"),
        k_proof: hkdf32(token, &salt, b"blocknexus/proof"),
    }
}

pub fn compute_proof(
    k_proof: &[u8; KEY_LEN],
    label: &str,
    nonce_c: &[u8; NONCE_LEN],
    nonce_p: &[u8; NONCE_LEN],
) -> [u8; KEY_LEN] {
    let mut mac = <HmacSha256 as Mac>::new_from_slice(k_proof).expect("HMAC accepts any key length");
    mac.update(label.as_bytes());
    mac.update(nonce_c);
    mac.update(nonce_p);
    mac.finalize().into_bytes().into()
}

/// Constant-time proof check (HMAC verify_slice).
pub fn verify_proof(
    k_proof: &[u8; KEY_LEN],
    label: &str,
    nonce_c: &[u8; NONCE_LEN],
    nonce_p: &[u8; NONCE_LEN],
    got: &[u8],
    who: &str,
) -> Result<()> {
    let mut mac = <HmacSha256 as Mac>::new_from_slice(k_proof).expect("HMAC accepts any key length");
    mac.update(label.as_bytes());
    mac.update(nonce_c);
    mac.update(nonce_p);
    if mac.verify_slice(got).is_err() {
        bail!("{who}未持有正确 token");
    }
    Ok(())
}

pub fn random_nonce() -> [u8; NONCE_LEN] {
    let mut out = [0u8; NONCE_LEN];
    OsRng.fill_bytes(&mut out);
    out
}

#[derive(Clone)]
pub struct Sealer {
    cipher: Aes256Gcm,
    prefix: [u8; 4],
    seq: u64,
}

impl Sealer {
    pub fn new(key: &[u8; KEY_LEN]) -> Self {
        Self::with_prefix(key, rand_prefix())
    }

    /// Deterministic constructor used by the golden-vector tests and for protocol debugging.
    pub fn with_prefix(key: &[u8; KEY_LEN], prefix: [u8; 4]) -> Self {
        Self {
            cipher: Aes256Gcm::new_from_slice(key).expect("AES-256 key is always 32 bytes"),
            prefix,
            seq: 0,
        }
    }

    pub fn seal(&mut self, plain: &[u8]) -> Vec<u8> {
        self.seq += 1;
        let counter = self.seq.to_be_bytes();
        let mut nonce_bytes = [0u8; 12];
        nonce_bytes[..4].copy_from_slice(&self.prefix);
        nonce_bytes[4..].copy_from_slice(&counter);
        let ct = self
            .cipher
            .encrypt(
                Nonce::from_slice(&nonce_bytes),
                Payload {
                    msg: plain,
                    aad: &counter,
                },
            )
            .expect("AES-GCM encryption of a small frame cannot fail");
        let mut out = Vec::with_capacity(FRAME_HEADER_LEN + ct.len());
        out.push(FRAME_VERSION);
        out.extend_from_slice(&self.prefix);
        out.extend_from_slice(&counter);
        out.extend_from_slice(&ct);
        out
    }
}

fn rand_prefix() -> [u8; 4] {
    let mut prefix = [0u8; 4];
    OsRng.fill_bytes(&mut prefix);
    prefix
}

pub struct Opener {
    cipher: Aes256Gcm,
    last: u64,
}

impl Opener {
    pub fn new(key: &[u8; KEY_LEN]) -> Self {
        Self {
            cipher: Aes256Gcm::new_from_slice(key).expect("AES-256 key is always 32 bytes"),
            last: 0,
        }
    }

    pub fn open(&mut self, frame: &[u8]) -> Result<Vec<u8>> {
        if frame.len() < FRAME_HEADER_LEN + GCM_TAG_LEN || frame[0] != FRAME_VERSION {
            bail!("坏帧");
        }
        let prefix = &frame[1..5];
        let counter_slice = &frame[5..13];
        let counter = u64::from_be_bytes(counter_slice.try_into().unwrap());
        if counter <= self.last {
            bail!("重放帧");
        }
        let mut nonce_bytes = [0u8; 12];
        nonce_bytes[..4].copy_from_slice(prefix);
        nonce_bytes[4..].copy_from_slice(counter_slice);
        let plain = self
            .cipher
            .decrypt(
                Nonce::from_slice(&nonce_bytes),
                Payload {
                    msg: &frame[FRAME_HEADER_LEN..],
                    aad: counter_slice,
                },
            )
            .map_err(|_| anyhow::anyhow!("坏帧"))?;
        self.last = counter;
        Ok(plain)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOKEN: &[u8] = b"BlockNexus-rust-vector-token-0123456789";
    const NONCE_C: [u8; 16] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15];
    const NONCE_P: [u8; 16] = [16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26, 27, 28, 29, 30, 31];

    // Golden vectors produced by the existing Node implementation
    // (`agent/src/crypto.js`) so a Rust-only self-consistency test cannot hide a wire drift.
    #[test]
    fn node_golden_keys_and_proofs() {
        let k = derive_keys(TOKEN, &NONCE_C, &NONCE_P);
        assert_eq!(
            hex::encode(k.k_a2p),
            "bae34bd4bc8f45d9b89cae3814153e9a618376f88a24decc8e696306538b2ec8"
        );
        assert_eq!(
            hex::encode(k.k_p2a),
            "dbf2ec06e9a195095241da6ee680068fa96cc5e7b012f264bdf4f5c1e66b5eda"
        );
        assert_eq!(
            hex::encode(k.k_proof),
            "ead98645b3de7bd866b6462096cd60d9a4afafa74c6c8d6f2e5e027dc760d340"
        );
        assert_eq!(
            hex::encode(compute_proof(&k.k_proof, "auth1", &NONCE_C, &NONCE_P)),
            "b46020a4d9194c5a32fd5a5972c07a823ff6b8b04ed4502c8bd626873daa74c8"
        );
        assert_eq!(
            hex::encode(compute_proof(&k.k_proof, "auth2", &NONCE_C, &NONCE_P)),
            "2954ba759c0f2cf8edf7e4bbe7d7dd6e51b462f7479716ce550cafabfc98cd86"
        );
    }

    #[test]
    fn node_golden_frame_and_replay_rule() {
        let k = derive_keys(TOKEN, &NONCE_C, &NONCE_P);
        let expected = hex::decode(
            "01a1b2c3d400000000000000012e8b20f5112da76076b35347f91e57c8aa90f96a2236ead2e5eb557b68",
        )
        .unwrap();

        let mut sealer = Sealer::with_prefix(&k.k_a2p, [0xa1, 0xb2, 0xc3, 0xd4]);
        let frame = sealer.seal(b"{\"t\":\"hello\"}");
        assert_eq!(frame, expected);

        let mut opener = Opener::new(&k.k_a2p);
        assert_eq!(opener.open(&frame).unwrap(), b"{\"t\":\"hello\"}");
        assert!(opener.open(&frame).is_err(), "replayed frame must be rejected");

        // Flipping the ciphertext or tag must fail authentication.
        let mut tampered = frame.clone();
        let last = tampered.len() - 1;
        tampered[last] ^= 0x01;
        let mut opener2 = Opener::new(&k.k_a2p);
        assert!(opener2.open(&tampered).is_err());
    }

    #[test]
    fn proof_verify_rejects_wrong_key() {
        let a = derive_keys(TOKEN, &NONCE_C, &NONCE_P);
        let b = derive_keys(b"another-token", &NONCE_C, &NONCE_P);
        let p = compute_proof(&a.k_proof, "auth1", &NONCE_C, &NONCE_P);
        assert!(verify_proof(&a.k_proof, "auth1", &NONCE_C, &NONCE_P, &p, "面板").is_ok());
        assert!(verify_proof(&b.k_proof, "auth1", &NONCE_C, &NONCE_P, &p, "面板").is_err());
    }

    #[test]
    fn fresh_sealer_prefix_is_random_and_base64url_nonce_ok() {
        use base64::engine::general_purpose::URL_SAFE_NO_PAD;
        use base64::Engine;
        let n = random_nonce();
        let s = URL_SAFE_NO_PAD.encode(n);
        assert_eq!(URL_SAFE_NO_PAD.decode(s).unwrap().len(), NONCE_LEN);
        assert_eq!(URL_SAFE_NO_PAD.encode(NONCE_C), "AAECAwQFBgcICQoLDA0ODw");
        assert_eq!(URL_SAFE_NO_PAD.encode(NONCE_P), "EBESExQVFhcYGRobHB0eHw");
        let k = derive_keys(TOKEN, &NONCE_C, &NONCE_P);
        let mut a = Sealer::new(&k.k_a2p);
        let mut b = Sealer::new(&k.k_a2p);
        assert_ne!(a.seal(b"x"), b.seal(b"x"), "each sealer gets a random prefix");
    }
}
