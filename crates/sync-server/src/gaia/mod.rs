//! Gaia identity service for Google-free Chromium sign-in.
//!
//! Chromium splits its auth endpoints across three command-line flags:
//!   - `--gaia-url`          → `/signin/chrome/sync`, `/ListAccounts`, `/ServiceLogin`, `/Logout`
//!   - `--google-apis-url`   → `/oauth2/v4/token`, `/oauth2/v2/tokeninfo`, `/oauth2/v1/userinfo`
//!   - `--lso-url`           → `/o/oauth2/revoke` (legacy)
//!   - `--sync-url`          → `/command/` (data plane, Bearer token + `share`)
//!
//! All four flags may point to the same origin, or Gaia routes may be exposed
//! on a separate listener via `--gaia-addr`. Sync requests omit cookies
//! (`credentials_mode = Omit` in `http_bridge.cc`), so the link between Gaia
//! and sync is the OAuth token / `share` email, never a cookie.
//!
//! The Dice sign-in flow issues a real single-use authorization code which
//! Chromium exchanges for a database-backed access/refresh token pair; every
//! tokeninfo/userinfo/GetUserInfo response resolves the real account.

pub(crate) mod crypto;
pub(crate) mod oauth;
pub(crate) mod signin;
pub(crate) mod store;

use std::collections::HashMap;

use axum::{
    Router,
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use sea_orm::DatabaseConnection;

use store::Account;

pub const SYNC_SCOPE: &str = "https://www.googleapis.com/auth/chrome-sync";

/// How `/command` treats the `Authorization: Bearer` header.
#[derive(Clone, Copy, Debug, Default)]
pub struct BearerPolicy {
    /// When true, reject requests without a locally issued, valid OAuth token
    /// with HTTP 401 (Chromium then refreshes its token via our Gaia).
    pub require_token: bool,
}

/// Build the Gaia router. Uses `Extension<DatabaseConnection>` so it merges
/// into any router regardless of state type.
pub fn router() -> Router {
    Router::new()
        // LSO / Dice sign-in endpoints (--gaia-url)
        .route(
            "/ListAccounts",
            get(signin::list_accounts).post(signin::list_accounts),
        )
        .route("/signin/chrome/sync", get(signin::signin_chrome_sync))
        .route("/signin/submit", post(signin::signin_submit))
        .route("/enable_sync", get(signin::enable_sync))
        .route("/ServiceLogin", get(signin::service_login))
        .route("/Logout", get(signin::logout).post(signin::logout))
        .route("/signout", post(signin::logout))
        .route("/blank.html", get(signin::blank))
        .route("/chrome/blank.html", get(signin::blank))
        .route(
            "/GetCheckConnectionInfo",
            get(signin::check_connection_info),
        )
        // OAuth2 endpoints (--google-apis-url / --lso-url)
        .route("/o/oauth2/auth", get(oauth::authorize))
        .route("/oauth2/v4/auth", get(oauth::authorize))
        .route("/oauth2/v4/token", post(oauth::token))
        .route("/o/oauth2/token", post(oauth::token))
        .route(
            "/oauth2/v2/tokeninfo",
            get(oauth::tokeninfo).post(oauth::tokeninfo),
        )
        .route(
            "/oauth2/v1/userinfo",
            get(oauth::userinfo).post(oauth::userinfo),
        )
        .route(
            "/GetUserInfo",
            get(oauth::get_user_info).post(oauth::get_user_info),
        )
        .route("/o/oauth2/revoke", post(oauth::revoke))
}

pub(crate) fn json_response(status: StatusCode, value: serde_json::Value) -> Response {
    (
        status,
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        )],
        value.to_string(),
    )
        .into_response()
}

pub(crate) fn html_response(status: StatusCode, html: String) -> Response {
    (
        status,
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/html; charset=utf-8"),
        )],
        html,
    )
        .into_response()
}

pub(crate) fn set_cookie(resp: &mut Response, cookie: String) {
    if let Ok(v) = HeaderValue::from_str(&cookie) {
        resp.headers_mut().insert(header::SET_COOKIE, v);
    }
}

pub(crate) fn cookie_value(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(|pair| pair.trim().split_once('='))
        .find(|(k, _)| *k == name)
        .map(|(_, v)| v.to_string())
}

pub(crate) async fn session_account(
    db: &DatabaseConnection,
    headers: &HeaderMap,
) -> Option<Account> {
    let email = cookie_value(headers, crypto::gaia_cookie())
        .and_then(|v| crypto::verify_session(&v, "gaia"))?;
    store::get_gaia(db, &email).await.ok().flatten()
}

/// Parse `application/x-www-form-urlencoded` bytes.
pub(crate) fn parse_form(bytes: &[u8]) -> HashMap<String, String> {
    parse_query(&String::from_utf8_lossy(bytes))
}

/// Parse a URL query string.
pub(crate) fn parse_query(query: &str) -> HashMap<String, String> {
    query
        .split('&')
        .filter(|p| !p.is_empty())
        .map(|pair| {
            let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
            (percent_decode(k), percent_decode(v))
        })
        .collect()
}

pub(crate) fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' if i + 2 < bytes.len() => {
                if let (Some(h), Some(l)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                    out.push(h * 16 + l);
                    i += 3;
                    continue;
                }
                out.push(bytes[i]);
            }
            b'+' => out.push(b' '),
            b => out.push(b),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Percent-encode a query component, leaving RFC 3986 unreserved bytes as-is.
pub(crate) fn percent_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// Extract an OAuth access token from `Authorization: Bearer`, query string,
/// or form body (Chromium uses different transports across endpoints).
pub(crate) fn token_from_request(
    headers: &HeaderMap,
    query: Option<&str>,
    body: &[u8],
) -> Option<String> {
    if let Some(auth) = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        && let Some(tok) = auth
            .strip_prefix("Bearer ")
            .or_else(|| auth.strip_prefix("bearer "))
        && !tok.trim().is_empty()
    {
        return Some(tok.trim().to_string());
    }
    if let Some(tok) = query.and_then(|q| parse_query(q).remove("access_token"))
        && !tok.is_empty()
    {
        return Some(tok);
    }
    parse_form(body)
        .remove("access_token")
        .filter(|s| !s.is_empty())
}

/// Only allow redirects to our own origin, a relative path, or a local
/// loopback client — never an arbitrary external host.
pub(crate) fn redirect_uri_allowed(uri: &str, headers: &HeaderMap) -> bool {
    if uri.is_empty() || uri.bytes().any(|b| b < 0x20 || b == 0x7f || b == b'\\') {
        return false;
    }
    if let Some(path) = uri.strip_prefix('/') {
        return !path.starts_with('/');
    }
    let Some((scheme, rest)) = uri.split_once("://") else {
        return false;
    };
    if scheme != "http" && scheme != "https" {
        return false;
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    // Never accept userinfo (`user:pass@host`): a prefix check on the whole
    // URI would otherwise let `http://localhost:80@evil.com` through.
    if authority.contains('@') {
        return false;
    }
    if scheme == "http" && is_loopback_authority(authority) {
        return true;
    }
    let host = headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    authority.eq_ignore_ascii_case(host)
}

/// `localhost:<port>`, `127.0.0.1:<port>`, or `[::1]:<port>`.
fn is_loopback_authority(authority: &str) -> bool {
    let Some((host, port)) = authority.rsplit_once(':') else {
        return false;
    };
    !port.is_empty()
        && port.bytes().all(|b| b.is_ascii_digit())
        && matches!(host, "localhost" | "127.0.0.1" | "[::1]")
}

/// Restrict post-login redirects to same-origin relative paths.
pub(crate) fn safe_next(next: &str) -> Option<String> {
    let path = next.strip_prefix('/')?;
    if path.starts_with('/') || path.contains('\\') || next.bytes().any(|b| b < 0x20) {
        return None;
    }
    Some(next.to_string())
}

pub(crate) fn escape_html(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn form_and_query_parsing() {
        let m = parse_form(b"email=alice%40example.com&password=a+b&empty=");
        assert_eq!(
            m.get("email").map(String::as_str),
            Some("alice@example.com")
        );
        assert_eq!(m.get("password").map(String::as_str), Some("a b"));
        assert_eq!(m.get("empty").map(String::as_str), Some(""));
        assert_eq!(
            parse_query("code=abc%2Fdef&state=1")
                .get("code")
                .map(String::as_str),
            Some("abc/def")
        );
    }

    #[test]
    fn redirect_uri_validation() {
        let mut h = HeaderMap::new();
        h.insert(header::HOST, "auth.example.com".parse().unwrap());
        assert!(redirect_uri_allowed("/enable_sync", &h));
        assert!(redirect_uri_allowed("https://auth.example.com/cb", &h));
        assert!(redirect_uri_allowed("http://localhost:9333/cb", &h));
        assert!(redirect_uri_allowed("http://127.0.0.1:9333/cb", &h));
        assert!(redirect_uri_allowed("http://[::1]:9333/cb", &h));
        assert!(!redirect_uri_allowed("//evil.com/cb", &h));
        assert!(!redirect_uri_allowed("https://evil.com/cb", &h));
        assert!(!redirect_uri_allowed("javascript:alert(1)", &h));
        // Loopback-looking prefixes with userinfo must be rejected.
        assert!(!redirect_uri_allowed("http://localhost:80@evil.com/cb", &h));
        assert!(!redirect_uri_allowed("http://127.0.0.1:80@evil.com/cb", &h));
        assert!(!redirect_uri_allowed("http://[::1]:80@evil.com/cb", &h));
        assert!(!redirect_uri_allowed("http://localhost:abc/cb", &h));
        assert!(!redirect_uri_allowed("http://localhost/cb", &h));
        assert_eq!(
            safe_next("/signin/chrome/sync?ssp=1"),
            Some("/signin/chrome/sync?ssp=1".into())
        );
        assert_eq!(safe_next("//evil.com"), None);
        assert_eq!(safe_next("https://evil.com"), None);
    }

    #[test]
    fn bearer_token_extraction() {
        let mut h = HeaderMap::new();
        h.insert(header::AUTHORIZATION, "Bearer abc123".parse().unwrap());
        assert_eq!(token_from_request(&h, None, b""), Some("abc123".into()));
        assert_eq!(
            token_from_request(&HeaderMap::new(), Some("access_token=xyz"), b""),
            Some("xyz".into())
        );
        assert_eq!(
            token_from_request(&HeaderMap::new(), None, b"access_token=pqr"),
            Some("pqr".into())
        );
    }
}
