//! Browser identity. Ported from sync-server::auth. Edge detection reads
//! `X-AFS-ClientInfo`; Chromium-family browsers omit it.

use axum::http::HeaderMap;

use crate::proto::sync_pb;

pub const DEFAULT_EMAIL: &str = "anonymous@localhost";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BrowserKind {
    Chromium,
    Edge,
}

impl BrowserKind {
    pub const fn as_db_str(self) -> &'static str {
        match self {
            BrowserKind::Chromium => "chromium",
            BrowserKind::Edge => "edge",
        }
    }
    pub fn from_db(s: &str) -> Self {
        match s {
            "edge" => BrowserKind::Edge,
            _ => BrowserKind::Chromium,
        }
    }
}

impl std::fmt::Display for BrowserKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_db_str())
    }
}

#[derive(Debug, Clone)]
pub struct ClientIdentity {
    pub email: String,
    pub browser: BrowserKind,
}

impl ClientIdentity {
    pub fn from_request(headers: &HeaderMap, msg: &sync_pb::ClientToServerMessage) -> Self {
        let browser = detect_browser(headers);
        let email = extract_email(&msg.share, browser);
        Self { email, browser }
    }
}

fn detect_browser(headers: &HeaderMap) -> BrowserKind {
    headers
        .get("x-afs-clientinfo")
        .and_then(|v| v.to_str().ok())
        .filter(|v| v.to_ascii_lowercase().contains("microsoft edge"))
        .map(|_| BrowserKind::Edge)
        .unwrap_or(BrowserKind::Chromium)
}

/// Edge puts a base64 cache_guid in `share` rather than an email, so it is
/// single-user. Chromium carries the signed-in email.
fn extract_email(share: &str, browser: BrowserKind) -> String {
    match browser {
        BrowserKind::Edge => DEFAULT_EMAIL.to_string(),
        BrowserKind::Chromium if share.trim().is_empty() => DEFAULT_EMAIL.to_string(),
        BrowserKind::Chromium => share.to_string(),
    }
}
