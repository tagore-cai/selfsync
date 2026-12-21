//! Progress token: `v1,{data_type_id},{version}` base64-encoded.
//! Ported verbatim from sync-server::progress (wire format must match).

use base64::Engine;

pub(crate) use base64::engine::general_purpose::STANDARD as BASE64;

pub struct Progress {
    pub data_type_id: i32,
    pub version: i64,
}

impl Progress {
    pub fn from_token(token: &[u8], data_type_id: i32) -> Self {
        if token.is_empty() {
            return Self {
                data_type_id,
                version: 0,
            };
        }
        let Ok(decoded) = BASE64.decode(token) else {
            return Self {
                data_type_id,
                version: 0,
            };
        };
        let Ok(s) = String::from_utf8(decoded) else {
            return Self {
                data_type_id,
                version: 0,
            };
        };
        if let Some(rest) = s.strip_prefix("v1,") {
            let mut parts = rest.splitn(3, ',');
            let dtype = parts
                .next()
                .and_then(|s| s.parse().ok())
                .unwrap_or(data_type_id);
            let version = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
            return Self {
                data_type_id: dtype,
                version,
            };
        }
        Self {
            data_type_id,
            version: 0,
        }
    }

    pub fn to_token(&self) -> Vec<u8> {
        let payload = format!("v1,{},{}", self.data_type_id, self.version);
        BASE64.encode(payload.as_bytes()).into_bytes()
    }
}
