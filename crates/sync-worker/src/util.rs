use base64::Engine;

pub(crate) use base64::engine::general_purpose::STANDARD as BASE64;

/// base64(prefix-chars + uuid). Prefix is truncated by *chars* to avoid
/// panicking on multi-byte bookmark titles.
pub(crate) fn gen_id(prefix: Option<&str>) -> String {
    let uuid = uuid::Uuid::new_v4().to_string();
    let raw = match prefix {
        Some(p) if !p.is_empty() => {
            let head: String = p.chars().take(8).collect();
            format!("{head}{uuid}")
        }
        _ => uuid,
    };
    BASE64.encode(raw.as_bytes())
}

pub(crate) fn now_millis() -> i64 {
    // std::time::SystemTime::now() panics on wasm32-unknown-unknown (Workers
    // has no OS clock). js_sys::Date::now() returns Unix time in milliseconds.
    js_sys::Date::now() as i64
}

/// 32 random bytes, base64-encoded — the server-issued keystore key.
pub(crate) fn gen_encryption_key() -> String {
    let mut bytes = [0u8; 32];
    rand::RngCore::fill_bytes(&mut rand::rng(), &mut bytes);
    BASE64.encode(bytes)
}
