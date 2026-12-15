//! Mutual authentication of the WebSocket handshake. The token never goes
//! on the wire.
//!
//! The client sends a fresh nonce (`x-rustfall-nonce`, 16 random bytes in
//! hex) and `Authorization: Rustfall-Proof <hex>`, the HMAC-SHA256 of
//! `rustfall-client-v1:<nonce>` keyed with the brain token. The brain checks
//! it, refuses a nonce it has seen before, and answers with
//! `x-rustfall-server-proof`, the HMAC of `rustfall-server-v1:<nonce>`. The
//! client checks that before it sends anything, so a process that took the
//! port first learns neither the token nor any frame.

use ring::hmac;

pub const NONCE_HEADER: &str = "x-rustfall-nonce";
pub const SERVER_PROOF_HEADER: &str = "x-rustfall-server-proof";
/// Scheme of the client proof in `Authorization`.
pub const PROOF_SCHEME: &str = "Rustfall-Proof";
const CLIENT_LABEL: &str = "rustfall-client-v1:";
const SERVER_LABEL: &str = "rustfall-server-v1:";
/// Nonces are 16..=64 random bytes in lowercase hex.
const NONCE_HEX: std::ops::RangeInclusive<usize> = 32..=128;

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn unhex(s: &str) -> Option<Vec<u8>> {
    if s.len() % 2 != 0 {
        return None;
    }
    (0..s.len()).step_by(2).map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok()).collect()
}

/// 16 random bytes as lowercase hex.
pub fn new_nonce() -> Result<String, String> {
    let mut raw = [0u8; 16];
    getrandom::fill(&mut raw).map_err(|e| format!("no random source: {e}"))?;
    Ok(hex(&raw))
}

/// True for a nonce of the expected shape (lowercase hex, 16..=64 bytes).
pub fn nonce_ok(nonce: &str) -> bool {
    NONCE_HEX.contains(&nonce.len()) && nonce.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn tag(token: &str, label: &str, nonce: &str) -> hmac::Tag {
    let key = hmac::Key::new(hmac::HMAC_SHA256, token.as_bytes());
    hmac::sign(&key, format!("{label}{nonce}").as_bytes())
}

fn verify(token: &str, label: &str, nonce: &str, proof_hex: &str) -> bool {
    let Some(proof) = unhex(proof_hex) else { return false };
    let key = hmac::Key::new(hmac::HMAC_SHA256, token.as_bytes());
    hmac::verify(&key, format!("{label}{nonce}").as_bytes(), &proof).is_ok() // constant time
}

/// The client proof for `nonce`, hex.
pub fn client_proof(token: &str, nonce: &str) -> String {
    hex(tag(token, CLIENT_LABEL, nonce).as_ref())
}

/// The server proof for `nonce`, hex.
pub fn server_proof(token: &str, nonce: &str) -> String {
    hex(tag(token, SERVER_LABEL, nonce).as_ref())
}

/// The value of the client's `Authorization` header.
pub fn authorization(token: &str, nonce: &str) -> String {
    format!("{PROOF_SCHEME} {}", client_proof(token, nonce))
}

/// True when `authorization` is `Rustfall-Proof <client proof for nonce>`.
pub fn client_proof_matches(authorization: Option<&[u8]>, nonce: &str, token: &str) -> bool {
    let Some(proof) = authorization
        .and_then(|h| h.strip_prefix(PROOF_SCHEME.as_bytes()))
        .and_then(|h| h.strip_prefix(b" "))
        .and_then(|h| std::str::from_utf8(h).ok())
    else {
        return false;
    };
    nonce_ok(nonce) && verify(token, CLIENT_LABEL, nonce, proof)
}

/// True when `proof` is the server proof for `nonce`.
pub fn server_proof_matches(proof: Option<&[u8]>, nonce: &str, token: &str) -> bool {
    let Some(proof) = proof.and_then(|p| std::str::from_utf8(p).ok()) else { return false };
    verify(token, SERVER_LABEL, nonce, proof)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proofs_check_both_ways() {
        let (t, n) = ("a".repeat(64), new_nonce().unwrap());
        assert!(nonce_ok(&n) && n != new_nonce().unwrap());
        let auth = authorization(&t, &n);
        assert!(client_proof_matches(Some(auth.as_bytes()), &n, &t));
        assert!(!client_proof_matches(Some(auth.as_bytes()), &n, &"b".repeat(64)));
        assert!(!client_proof_matches(Some(auth.as_bytes()), &new_nonce().unwrap(), &t));
        assert!(!client_proof_matches(Some(format!("Bearer {t}").as_bytes()), &n, &t));
        assert!(!client_proof_matches(None, &n, &t));
        let sp = server_proof(&t, &n);
        assert!(server_proof_matches(Some(sp.as_bytes()), &n, &t));
        // The two directions never stand in for each other.
        assert!(!server_proof_matches(Some(client_proof(&t, &n).as_bytes()), &n, &t));
        assert!(!server_proof_matches(Some(b"zz"), &n, &t) && !server_proof_matches(None, &n, &t));
        assert!(!nonce_ok("ABCD") && !nonce_ok(&"0".repeat(31)) && !nonce_ok(&"0".repeat(130)));
    }
}
