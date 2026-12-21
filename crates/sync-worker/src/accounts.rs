//! Account storage for the two separate identity sets:
//!   - `accounts` (Gaia): Chromium sign-in identities managed by admins.
//!   - `admins`: management identities, which do NOT sync data.
//!
//! Password hashing is PBKDF2-SHA512 with a random per-user salt; sessions
//! are stateless signed cookies (HMAC-SHA256). All D1 futures are wrapped in
//! `worker::send::SendFuture` (axum handlers require Send).

use std::sync::Arc;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use hmac::{Hmac, Mac};
use pbkdf2::pbkdf2;
use serde::{Deserialize, Serialize};
use sha2::{Sha256, Sha512};
use worker::{D1Database, js_sys, send::SendFuture, wasm_bindgen::JsValue};

const ITERATIONS: u32 = 100_000;
const GAIA_SESSION_COOKIE: &str = "selfsync_gaia";
const ADMIN_SESSION_COOKIE: &str = "selfsync_admin";
const SESSION_MAX_AGE: i64 = 60 * 60 * 24 * 7; // 7 days

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Account {
    pub email: String,
    pub gaia_id: String,
}

// ---------------------------------------------------------------- password

/// Hash a password into `pbkdf2-sha256$<iter>$<salt_b64>$<hash_b64>`.
pub fn hash_password(password: &str) -> Result<String, String> {
    let mut salt = [0u8; 16];
    rand::RngCore::fill_bytes(&mut rand::rng(), &mut salt);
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
    if parts.len() != 4 || parts[0] != "pbkdf2-sha256" {
        return false;
    }
    let iterations: u32 = match parts[1].parse() {
        Ok(n) => n,
        Err(_) => return false,
    };
    let salt = match BASE64.decode(parts[2]) {
        Ok(s) => s,
        Err(_) => return false,
    };
    let expected = match BASE64.decode(parts[3]) {
        Ok(h) => h,
        Err(_) => return false,
    };
    let mut key = vec![0u8; expected.len()];
    if pbkdf2::<Hmac<Sha512>>(password.as_bytes(), &salt, iterations, &mut key).is_err() {
        return false;
    }
    let mut diff = 0u8;
    for (a, b) in key.iter().zip(expected.iter()) {
        diff |= a ^ b;
    }
    diff == 0 && key.len() == expected.len()
}

// ---------------------------------------------------------------- sessions

fn session_secret() -> &'static str {
    option_env!("SESSION_SECRET").unwrap_or("selfsync-dev-session-secret-change-me")
}

fn sign(payload: &str, kind: &str) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(session_secret().as_bytes())
        .expect("HMAC accepts any key length");
    mac.update(kind.as_bytes());
    mac.update(b".");
    mac.update(payload.as_bytes());
    BASE64.encode(mac.finalize().into_bytes())
}

/// Create a signed session value. `kind` separates admin vs gaia sessions so
/// a gaia cookie can never be used to access the admin backend.
pub fn make_session(email: &str, kind: &str) -> String {
    let payload = BASE64.encode(email.as_bytes());
    let sig = sign(&payload, kind);
    format!("{payload}.{sig}")
}

/// Validate and decode a session cookie back to an email.
pub fn verify_session(value: &str, kind: &str) -> Option<String> {
    let (payload, sig) = value.split_once('.')?;
    if sign(payload, kind) != sig {
        return None;
    }
    String::from_utf8(BASE64.decode(payload).ok()?).ok()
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

// ---------------------------------------------------------------- Gaia accounts

async fn query_accounts(
    d1: &Arc<D1Database>,
    sql: &str,
    binds: Vec<JsValue>,
) -> Result<Vec<Account>, String> {
    let d1 = Arc::clone(d1);
    let rows = SendFuture::new(async move {
        let stmt = if binds.is_empty() {
            d1.prepare(sql)
        } else {
            d1.prepare(sql).bind(&binds)?
        };
        stmt.all().await?.results::<serde_json::Value>()
    })
    .await
    .map_err(|e| format!("D1 query failed: {e:?}"))?;
    Ok(rows
        .into_iter()
        .map(|row| Account {
            email: row.get("email").and_then(|v| v.as_str()).unwrap_or("").to_string(),
            gaia_id: row.get("gaia_id").and_then(|v| v.as_str()).unwrap_or("").to_string(),
        })
        .collect())
}

/// Authenticate a Gaia account (for Chromium sign-in).
pub async fn authenticate_gaia(
    d1: &Arc<D1Database>,
    email: &str,
    password: &str,
) -> Result<Option<Account>, String> {
    let d1 = Arc::clone(d1);
    let email = email.to_string();
    let password = password.to_string();
    let rows = SendFuture::new(async move {
        d1.prepare("SELECT email, password_hash, gaia_id FROM accounts WHERE email = ?")
            .bind(&[JsValue::from_str(&email)])?
            .all()
            .await?
            .results::<serde_json::Value>()
    })
    .await
    .map_err(|e| format!("D1 query failed: {e:?}"))?;
    let Some(row) = rows.into_iter().next() else {
        return Ok(None);
    };
    let hash = row.get("password_hash").and_then(|v| v.as_str()).unwrap_or("");
    if !verify_password(&password, hash) {
        return Ok(None);
    }
    Ok(Some(Account {
        email: row.get("email").and_then(|v| v.as_str()).unwrap_or("").to_string(),
        gaia_id: row.get("gaia_id").and_then(|v| v.as_str()).unwrap_or("").to_string(),
    }))
}

pub async fn get_gaia(d1: &Arc<D1Database>, email: &str) -> Result<Option<Account>, String> {
    query_accounts(
        d1,
        "SELECT email, gaia_id FROM accounts WHERE email = ?",
        vec![JsValue::from_str(email)],
    )
    .await
    .map(|mut v| v.pop())
}

pub async fn list_gaia(d1: &Arc<D1Database>) -> Result<Vec<Account>, String> {
    query_accounts(d1, "SELECT email, gaia_id FROM accounts ORDER BY email", vec![]).await
}

pub async fn upsert_gaia(
    d1: &Arc<D1Database>,
    email: &str,
    password: &str,
) -> Result<(), String> {
    let d1 = Arc::clone(d1);
    let email = email.to_string();
    let now = js_sys::Date::now() as i64;
    let (sql, binds): (&str, Vec<JsValue>) = if password.is_empty() {
        // Create only — an existing account keeps its password.
        (
            "INSERT OR IGNORE INTO accounts (email, password_hash, gaia_id, created_at) \
             VALUES (?, '', ?, ?)",
            vec![
                JsValue::from_str(&email),
                JsValue::from_str(&format!("{}", now as u64)),
                JsValue::from_f64(now as f64),
            ],
        )
    } else {
        let hash = hash_password(password)?;
        (
            "INSERT INTO accounts (email, password_hash, gaia_id, created_at) \
             VALUES (?, ?, ?, ?) \
             ON CONFLICT(email) DO UPDATE SET password_hash=excluded.password_hash",
            vec![
                JsValue::from_str(&email),
                JsValue::from_str(&hash),
                JsValue::from_str(&format!("{}", now as u64)),
                JsValue::from_f64(now as f64),
            ],
        )
    };
    SendFuture::new(async move {
        d1.prepare(sql).bind(&binds)?.run().await?;
        Ok::<(), worker::Error>(())
    })
    .await
    .map_err(|e| format!("D1 write failed: {e:?}"))
}

pub async fn delete_gaia(d1: &Arc<D1Database>, email: &str) -> Result<(), String> {
    let d1 = Arc::clone(d1);
    let email = email.to_string();
    SendFuture::new(async move {
        d1.prepare("DELETE FROM accounts WHERE email = ?")
            .bind(&[JsValue::from_str(&email)])?
            .run()
            .await?;
        Ok::<(), worker::Error>(())
    })
    .await
    .map_err(|e| format!("D1 delete failed: {e:?}"))
}

// ---------------------------------------------------------------- admins

pub async fn authenticate_admin(
    d1: &Arc<D1Database>,
    email: &str,
    password: &str,
) -> Result<bool, String> {
    let d1 = Arc::clone(d1);
    let email = email.to_string();
    let password = password.to_string();
    let rows = SendFuture::new(async move {
        d1.prepare("SELECT password_hash FROM admins WHERE email = ?")
            .bind(&[JsValue::from_str(&email)])?
            .all()
            .await?
            .results::<serde_json::Value>()
    })
    .await
    .map_err(|e| format!("D1 query failed: {e:?}"))?;
    let Some(row) = rows.into_iter().next() else {
        return Ok(false);
    };
    Ok(verify_password(
        &password,
        row.get("password_hash").and_then(|v| v.as_str()).unwrap_or(""),
    ))
}

pub async fn upsert_admin(
    d1: &Arc<D1Database>,
    email: &str,
    password: &str,
) -> Result<(), String> {
    let d1 = Arc::clone(d1);
    let email = email.to_string();
    let now = js_sys::Date::now() as i64;
    let (sql, binds): (&str, Vec<JsValue>) = if password.is_empty() {
        ("INSERT OR IGNORE INTO admins (email, password_hash, created_at) VALUES (?, '', ?)",
         vec![JsValue::from_str(&email), JsValue::from_f64(now as f64)])
    } else {
        let hash = hash_password(password)?;
        ("INSERT INTO admins (email, password_hash, created_at) VALUES (?, ?, ?) \
          ON CONFLICT(email) DO UPDATE SET password_hash=excluded.password_hash",
         vec![JsValue::from_str(&email), JsValue::from_str(&hash), JsValue::from_f64(now as f64)])
    };
    SendFuture::new(async move {
        d1.prepare(sql).bind(&binds)?.run().await?;
        Ok::<(), worker::Error>(())
    })
    .await
    .map_err(|e| format!("D1 write failed: {e:?}"))
}

pub async fn list_admins(d1: &Arc<D1Database>) -> Result<Vec<String>, String> {
    let d1 = Arc::clone(d1);
    let rows = SendFuture::new(async move {
        d1.prepare("SELECT email FROM admins ORDER BY email")
            .all()
            .await?
            .results::<serde_json::Value>()
    })
    .await
    .map_err(|e| format!("D1 query failed: {e:?}"))?;
    Ok(rows
        .into_iter()
        .filter_map(|r| r.get("email").and_then(|v| v.as_str()).map(str::to_string))
        .collect())
}

/// Count admins — used to allow first-admin bootstrap when the table is empty.
pub async fn count_admins(d1: &Arc<D1Database>) -> Result<u64, String> {
    let d1 = Arc::clone(d1);
    let rows = SendFuture::new(async move {
        d1.prepare("SELECT COUNT(*) AS n FROM admins")
            .all()
            .await?
            .results::<serde_json::Value>()
    })
    .await
    .map_err(|e| format!("D1 query failed: {e:?}"))?;
    Ok(rows
        .first()
        .and_then(|r| r.get("n"))
        .and_then(|v| v.as_i64())
        .unwrap_or(0) as u64)
}
