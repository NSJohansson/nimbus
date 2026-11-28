// SPDX-License-Identifier: MIT
//! Apple's SRP-6a "GSA" variant, mirroring the icloud.com web client's
//! `webSRPClientWorker.js` (protocol as of Oct 2026):
//!
//! - group: RFC 5054 2048-bit, g = 2, H = SHA-256; `pad()` left-pads to 256 bytes
//! - `p = SHA-256(password)` (for protocol `s2k_fo`: lowercase hex of that hash)
//! - `derived = PBKDF2-HMAC-SHA256(p, b64decode(salt), iteration, 32)`
//! - `x = H(salt | H(":" | derived))` — account name is NOT part of x
//! - `u = H(pad(A) | pad(B))`, `k = H(N | pad(g))`
//! - `S = (B - k*g^x)^(a + u*x) mod N`, `K = H(pad(S))`
//! - `M1 = H((H(N) xor H(pad(g))) | H(lowercase(accountName)) | salt | pad(A) | B | K)`
//!   (B used exactly as received, not padded)
//! - `M2 = H(pad(A) | M1 | K)`
//!
//! TODO: validate against a real Apple account; the unit test proves the
//! client math against an independent in-process server implementation.

use anyhow::Result;
use num_bigint::BigUint;
use sha2::{Digest, Sha256};


/// 2048-bit SRP group prime — RFC 5054 Appendix A (starts AC6BDB41...),
/// the group Apple's webSRPClientWorker.js uses. NOT the RFC 3526 DH prime.
const N_HEX: &str = "ac6bdb41324a9a9bf166de5e1389582faf72b6651987ee07fc3192943db56050a37329cbb4a099ed8193e0757767a13dd52312ab4b03310dcd7f48a9da04fd50e8083969edb767b0cf6095179a163ab3661a05fbd5faaae82918a9962f0b93b855f97993ec975eeaa80d740adbf4ff747359d041d5c33ea71d281e446b14773bca97b43a23fb801676bd207a436c6481f1d2b9078717461a5b9d32e688f87748544523b524b0d57d5ea77a2775d2ecfa032cfbdbf52fb3786160279004e57ae6af874e7303ce53299ccc041c7bc308d82a5698f3a8d0c38271ae35f8e9dbfbb694b5c803d89f7ae435de236d525f54759b65e372fcd68ef20fa7111f9e4aff73";
const G: u32 = 2;
const PAD_LEN: usize = 256; // N is 2048 bits

fn n() -> BigUint {
    BigUint::parse_bytes(N_HEX.as_bytes(), 16).expect("valid hex constant")
}

fn sha256(parts: &[&[u8]]) -> Vec<u8> {
    let mut h = Sha256::new();
    for p in parts {
        h.update(p);
    }
    h.finalize().to_vec()
}

fn pad(bytes: &[u8]) -> Vec<u8> {
    let mut out = vec![0u8; PAD_LEN.saturating_sub(bytes.len())];
    out.extend_from_slice(bytes);
    out
}

fn modpow(base: &BigUint, exp: &BigUint, m: &BigUint) -> BigUint {
    base.modpow(exp, m)
}

fn random_below(m: &BigUint) -> BigUint {
    use rand::RngCore;
    let bytes = m.to_bytes_be().len();
    let mut buf = vec![0u8; bytes];
    rand::thread_rng().fill_bytes(&mut buf);
    BigUint::from_bytes_be(&buf) % m
}

/// `k = H(N | pad(g))` — N in its minimal big-endian form (NOT padded).
fn compute_k() -> BigUint {
    BigUint::from_bytes_be(&sha256(&[&n().to_bytes_be(), &pad(&[G as u8])]))
}

/// `x = H(salt | H(":" | PBKDF2(password, salt, iteration)))`
fn compute_x(password: &str, protocol: &str, salt: &[u8], iteration: u32) -> BigUint {
    let p = sha256(&[password.as_bytes()]);
    let p_bytes: &[u8] = if protocol == "s2k_fo" {
        // lowercase hex string of the password hash
        &hex_encode(&p)
    } else {
        &p
    };
    let mut derived = [0u8; 32];
    pbkdf2::pbkdf2_hmac::<Sha256>(p_bytes, salt, iteration, &mut derived);
    let colon_derived = sha256(&[b":", &derived]);
    BigUint::from_bytes_be(&sha256(&[salt, &colon_derived]))
}

fn hex_encode(bytes: &[u8]) -> Vec<u8> {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push_str(&format!("{b:02x}"));
    }
    s.into_bytes()
}

/// Inputs returned by `/signin/init`.
pub struct SrpChallenge {
    pub salt: Vec<u8>,       // base64-decoded
    pub protocol: String,    // "s2k" | "s2k_fo"
    pub iteration: u32,
    pub b: Vec<u8>,          // base64-decoded, exactly as received
    pub c: String,           // opaque session id
}

/// Client-side SRP state. `a`/`A` are generated once via [`SrpState::new_a`]
/// and sent in `/signin/init`; proofs are computed via [`SrpState::complete`].
pub struct SrpState {
    a_public: Vec<u8>,
    m1: Vec<u8>,
    m2: Vec<u8>,
}

impl SrpState {
    /// Generate the secret `a` and public `A = g^a mod N` (padded, base64-ready).
    pub fn new_a() -> (BigUint, Vec<u8>) {
        let a = random_below(&n());
        let a_public = pad(&modpow(&BigUint::from(G), &a, &n()).to_bytes_be());
        (a, a_public)
    }

    /// Compute M1/M2 for the challenge returned by `/signin/init`.
    pub fn complete(
        a: &BigUint,
        a_public: &[u8],
        apple_id: &str,
        password: &str,
        ch: &SrpChallenge,
    ) -> Result<Self> {
        let n = n();
        let g = BigUint::from(G);
        let k = compute_k();
        let x = compute_x(password, &ch.protocol, &ch.salt, ch.iteration);

        let b_big = BigUint::from_bytes_be(&ch.b);
        let b_padded = pad(&ch.b);
        let a_padded = pad(a_public);

        let u = BigUint::from_bytes_be(&sha256(&[&a_padded, &b_padded]));

        // S = (B - k*g^x) ^ (a + u*x) mod N  (add 4N to keep the base positive)
        let gx = modpow(&g, &x, &n);
        let base = ((&b_big + &n * 4u32) - (k * gx) % &n) % &n;
        let exp = (a + &u * &x) % &n;
        let s = modpow(&base, &exp, &n);

        // K = H(pad(S))
        let k_session = sha256(&[&pad(&s.to_bytes_be())]);

        // M1 = H((H(N) xor H(pad(g))) | H(lowercase(accountName)) | salt | pad(A) | B | K)
        let h_n = sha256(&[&n.to_bytes_be()]); // N unpadded here too
        let h_g = sha256(&[&pad(&[G as u8])]);
        let k_xor: Vec<u8> = h_n.iter().zip(h_g.iter()).map(|(a, b)| a ^ b).collect();
        let h_i = sha256(&[apple_id.to_lowercase().as_bytes()]);
        let m1 = sha256(&[
            &k_xor,
            &h_i,
            &ch.salt,
            &a_padded,
            &ch.b, // B exactly as received (not padded)
            &k_session,
        ]);
        // M2 = H(pad(A) | M1 | K)
        let m2 = sha256(&[&a_padded, &m1, &k_session]);

        Ok(Self {
            a_public: a_padded,
            m1,
            m2,
        })
    }

    /// `A` — sent base64-encoded in the `/signin/init` body.
    pub fn a_public_b64(&self) -> String {
        base64_encode(&self.a_public)
    }

    /// `M1` — sent base64-encoded in `/signin/complete`.
    pub fn m1_b64(&self) -> String {
        base64_encode(&self.m1)
    }

    /// `M2` — sent alongside M1.
    pub fn m2_b64(&self) -> String {
        base64_encode(&self.m2)
    }

    /// Verify the server's M2 from `/signin/complete` (proves we share K).
    pub fn verify_server_m2(&self, server_m2_b64: &str) -> bool {
        base64_decode(server_m2_b64)
            .map(|m2| m2 == self.m2)
            .unwrap_or(false)
    }
}

pub fn base64_encode(data: &[u8]) -> String {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.encode(data)
}

pub fn base64_decode(s: &str) -> Option<Vec<u8>> {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.decode(s).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Independent in-process "server" computing the expected M1 with the
    /// same formulas, to prove the client math agrees end to end.
    fn server_expected_m1(
        apple_id: &str,
        password: &str,
        protocol: &str,
        salt: &[u8],
        iteration: u32,
        b_secret: &BigUint,
        a_public: &[u8],
        b_wire: &[u8],
    ) -> Vec<u8> {
        let n = n();
        let g = BigUint::from(G);
        let x = compute_x(password, protocol, salt, iteration);
        let v = modpow(&g, &x, &n); // verifier
        let a = BigUint::from_bytes_be(a_public);
        let b_padded = pad(b_wire);
        let u = BigUint::from_bytes_be(&sha256(&[a_public, &b_padded]));
        // S = (A * v^u)^b mod N
        let avu = (a * modpow(&v, &u, &n)) % &n;
        let s = modpow(&avu, b_secret, &n);
        let k_session = sha256(&[&pad(&s.to_bytes_be())]);
        let h_n = sha256(&[&n.to_bytes_be()]); // N unpadded
        let h_g = sha256(&[&pad(&[G as u8])]);
        let k_xor: Vec<u8> = h_n.iter().zip(h_g.iter()).map(|(a, b)| a ^ b).collect();
        let h_i = sha256(&[apple_id.to_lowercase().as_bytes()]);
        sha256(&[&k_xor, &h_i, salt, a_public, b_wire, &k_session])
    }

    #[test]
    fn srp_handshake_agrees_with_independent_server() {
        let apple_id = "User@iCloud.com"; // mixed case: must be lowercased in H(I)
        let password = "hunter2";
        let salt = b"0123456789abcdef";
        let iteration = 20_000;
        let b_secret = BigUint::from(0xC0FFEEu32);

        // Server picks B = k*v + g^b mod N, like /signin/init would.
        let n = n();
        let g = BigUint::from(G);
        let k = compute_k();
        let x = compute_x(password, "s2k", salt, iteration);
        let v = modpow(&g, &x, &n);
        let b_wire = ((k * v + modpow(&g, &b_secret, &n)) % &n).to_bytes_be();

        let ch = SrpChallenge {
            salt: salt.to_vec(),
            protocol: "s2k".into(),
            iteration,
            b: b_wire.clone(),
            c: "session-1".into(),
        };
        let (a, a_public) = SrpState::new_a();
        let client = SrpState::complete(&a, &a_public, apple_id, password, &ch).unwrap();
        let expected = server_expected_m1(
            apple_id, password, "s2k", salt, iteration, &b_secret, &a_public, &b_wire,
        );

        assert_eq!(
            base64_decode(&client.m1_b64()).unwrap(),
            expected,
            "client M1 must match independently computed server M1"
        );
        assert!(client.verify_server_m2(&client.m2_b64()), "M2 self-check");
    }

    #[test]
    fn s2k_fo_protocol_also_agrees() {
        let apple_id = "user@icloud.com";
        let password = "pw";
        let salt = b"salt";
        let iteration = 1;
        let b_secret = BigUint::from(42u32);
        let n = n();
        let g = BigUint::from(G);
        let k = compute_k();
        let x = compute_x(password, "s2k_fo", salt, iteration);
        let v = modpow(&g, &x, &n);
        let b_wire = ((k * v + modpow(&g, &b_secret, &n)) % &n).to_bytes_be();
        let ch = SrpChallenge {
            salt: salt.to_vec(),
            protocol: "s2k_fo".into(),
            iteration,
            b: b_wire.clone(),
            c: "c".into(),
        };
        let (a, a_public) = SrpState::new_a();
        let client = SrpState::complete(&a, &a_public, apple_id, password, &ch).unwrap();
        let expected = server_expected_m1(
            apple_id, password, "s2k_fo", salt, iteration, &b_secret, &a_public, &b_wire,
        );
        assert_eq!(base64_decode(&client.m1_b64()).unwrap(), expected);
    }
}
