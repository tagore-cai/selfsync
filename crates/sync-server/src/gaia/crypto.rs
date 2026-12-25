//! Password hashing, signed session cookies, and Gaia ID derivation.
//!
//! The hash and session formats match `crates/sync-worker/src/accounts.rs` so
//! a D1 database export can be imported into SQLite without invalidating
//! existing accounts or cookies.

use base64::Engine;
use base64::engine::general_purpose::{STANDARD as BASE64, URL_SAFE_NO_PAD};
use hmac::{Hmac, Mac};
use pbkdf2::pbkdf2;
use rand::RngCore;
use sha2::{Digest, Sha256, Sha512};

const ITERATIONS: u32 = 100_000;
const GAIA_SESSION_COOKIE: &str = "selfsync_gaia";
const ADMIN_SESSION_COOKIE: &str = "selfsync_admin";
const SESSION_MAX_AGE: i64 = 60 * 60 * 24 * 7; // 7 days
const DEV_SESSION_SECRET: &str = "selfsync-dev-session-secret-change-me";

/// Hash a password into `pbkdf2-sha256$<iter>$<salt_b64>$<hash_b64>`.
///
/// Note: the label is kept as `pbkdf2-sha256` for compatibility with
/// selfsync-worker even though the PRF is HMAC-SHA512 (the worker uses the
/// same algorithm under that label).
pub fn hash_password(password: &str) -> Result<String, String> {
    let mut salt = [0u8; 16];
    rand::rng().fill_bytes(&mut salt);
    let mut key = [0u8; 32];
    pbkdf2::<Hmac<Sha512>>(password.as_bytes(), &salt, ITERATIONS, &mut key)
        .map_err(|e| format!("pbkdf2 failed: {e:?}"))?;
    Ok(format!(
        "pbkdf2-sha256${}${}${}",
        ITERATIONS,
        BASE64.encode(salt),
        BASE64.encode(key)
    ))
}

/// Verify a password against a stored hash with a constant-time compare.
pub fn verify_password(password: &str, stored: &str) -> bool {
    let parts: Vec<&str> = stored.split('$').collect();
    if parts.len() != 4 || !matches!(parts[0], "pbkdf2-sha256" | "pbkdf2-sha512") {
        return false;
    }
    let Ok(iterations) = parts[1].parse::<u32>() else {
        return false;
    };
    let (Ok(salt), Ok(expected)) = (BASE64.decode(parts[2]), BASE64.decode(parts[3])) else {
        return false;
    };
    let mut key = vec![0u8; expected.len()];
    if pbkdf2::<Hmac<Sha512>>(password.as_bytes(), &salt, iterations, &mut key).is_err() {
        return false;
    }
    constant_time_eq(&key, &expected)
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Runtime `SESSION_SECRET` overrides the compile-time value (which itself
/// falls back to a development constant). Warn on startup if using the default.
pub fn session_secret() -> String {
    std::env::var("SESSION_SECRET")
        .ok()
        .filter(|s| !s.is_empty())
        .or_else(|| option_env!("SESSION_SECRET").map(str::to_string))
        .unwrap_or_else(|| DEV_SESSION_SECRET.to_string())
}

pub fn is_default_secret() -> bool {
    session_secret() == DEV_SESSION_SECRET
}

fn sign(payload: &str, kind: &str) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(session_secret().as_bytes())
        .expect("HMAC accepts any key length");
    mac.update(kind.as_bytes());
    mac.update(b".");
    mac.update(payload.as_bytes());
    BASE64.encode(mac.finalize().into_bytes())
}

/// Create a signed session value. `kind` separates admin vs gaia sessions.
pub fn make_session(email: &str, kind: &str) -> String {
    let payload = BASE64.encode(email.as_bytes());
    let sig = sign(&payload, kind);
    format!("{payload}.{sig}")
}

/// Validate and decode a session cookie back to an email.
pub fn verify_session(value: &str, kind: &str) -> Option<String> {
    let (payload, sig) = value.split_once('.')?;
    if !constant_time_eq(sign(payload, kind).as_bytes(), sig.as_bytes()) {
        return None;
    }
    String::from_utf8(BASE64.decode(payload).ok()?).ok()
}

/// Stable, numeric, 18-digit Gaia ID derived from the email. Chromium expects
/// a numeric id in the Dice consistency header and tokeninfo responses.
pub fn gaia_id_for_email(email: &str) -> String {
    let digest = Sha256::digest(email.to_lowercase().as_bytes());
    let n = u64::from_be_bytes(digest[..8].try_into().expect("sha256 is 32 bytes"));
    format!(
        "{}",
        100_000_000_000_000_000u64 + (n % 899_999_999_999_999_999)
    )
}

/// URL-safe random credential (32 bytes of entropy, base64url no padding).
pub fn random_token() -> String {
    let mut bytes = [0u8; 32];
    rand::rng().fill_bytes(&mut bytes);
    URL_SAFE_NO_PAD.encode(bytes)
}

pub const fn gaia_cookie() -> &'static str {
    GAIA_SESSION_COOKIE
}
pub const fn admin_cookie() -> &'static str {
    ADMIN_SESSION_COOKIE
}
pub const fn cookie_max_age() -> i64 {
    SESSION_MAX_AGE
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn password_hash_roundtrip_and_mismatch() {
        let h = hash_password("correct horse battery staple").unwrap();
        assert!(h.starts_with("pbkdf2-sha256$100000$"));
        assert!(verify_password("correct horse battery staple", &h));
        assert!(!verify_password("wrong", &h));
        assert!(!verify_password("x", "not-a-hash"));
    }

    #[test]
    fn sessions_are_kind_scoped_and_tamper_evident() {
        let s = make_session("alice@example.com", "gaia");
        assert_eq!(
            verify_session(&s, "gaia").as_deref(),
            Some("alice@example.com")
        );
        assert_eq!(verify_session(&s, "admin"), None);
        let mut bad = s.clone();
        bad.pop();
        assert_eq!(verify_session(&bad, "gaia"), None);
    }

    #[test]
    fn gaia_id_is_stable_numeric_and_email_scoped() {
        let a = gaia_id_for_email("Alice@Example.com");
        assert_eq!(a, gaia_id_for_email("alice@example.com"));
        assert_eq!(a.len(), 18);
        assert!(a.bytes().all(|b| b.is_ascii_digit()));
        assert_ne!(a, gaia_id_for_email("bob@example.com"));
    }

    #[test]
    fn random_tokens_are_url_safe_and_unique() {
        let a = random_token();
        let b = random_token();
        assert_ne!(a, b);
        assert!(
            a.bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
        );
    }
}
