//! FakeGaia: Chromium Dice sign-in against our own account DB (no Google).
//!
//! Chromium overrides its auth endpoints via --gaia-url/--lso-url. Flow:
//!   1. Chromium opens /signin/chrome/sync.
//!   2. If no valid gaia session cookie → serve an HTML login form.
//!   3. Form POSTs to /signin/submit; we verify against `accounts` table and
//!      set a signed gaia session cookie, then redirect back.
//!   4. Now /signin/chrome/sync sees the cookie and returns the Dice header
//!      with that account's email/gaia_id + redirect to /enable_sync.
//!   5. Sync engine starts, sends /command with the account email as identity.
//!
//! Based on jackyzy823/chromium-sync-server and Chromium's fake_gaia.cc.
//! EXPERIMENTAL: Dice internals vary by Chromium version (162 verified).

use std::sync::Arc;

use axum::{
    Form, Router,
    body::Body,
    extract::Extension,
    http::{HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde::Deserialize;
use worker::D1Database;

use crate::accounts;

/// Build the FakeGaia router (mounted at root). State-agnostic so it merges
/// into any router; D1 arrives as Extension.
pub fn router<S: Clone + Send + Sync + 'static>() -> Router<S> {
    Router::new()
        .route("/ListAccounts", post(list_accounts))
        .route("/signin/chrome/sync", get(signin_chrome_sync))
        .route("/signin/submit", post(signin_submit))
        .route("/enable_sync", get(enable_sync))
        .route("/oauth2/v4/token", post(oauth_token))
        .route("/oauth2/v2/tokeninfo", post(oauth_tokeninfo))
        .route("/oauth2/v1/userinfo", get(oauth_userinfo))
        .route("/GetUserInfo", get(get_user_info))
        .route("/ServiceLogin", get(service_login))
        .route("/blank.html", get(blank))
}

async fn list_accounts() -> Response {
    (
        StatusCode::OK,
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        )],
        r#"["gaia.l.a.r", [""]]"#,
    )
        .into_response()
}

/// Dice sign-in entry. With a valid gaia session → identity header; otherwise
/// serve the login page.
async fn signin_chrome_sync(
    Extension(d1): Extension<Arc<D1Database>>,
    headers: axum::http::HeaderMap,
) -> Response {
    let session = cookie_value(&headers, accounts::gaia_cookie());
    let account = match session
        .as_deref()
        .and_then(|v| accounts::verify_session(v, "gaia"))
    {
        Some(email) => match accounts::get_gaia(&d1, &email).await {
            Ok(Some(a)) => Some(a),
            _ => None,
        },
        None => None,
    };

    let Some(account) = account else {
        return login_page("");
    };

    dice_response("SIGNIN", &account.email, &account.gaia_id, Some("/enable_sync"))
}

#[derive(Debug, Deserialize)]
struct LoginForm {
    email: String,
    password: String,
}

/// Validate credentials and set a signed gaia session cookie.
async fn signin_submit(
    Extension(d1): Extension<Arc<D1Database>>,
    Form(form): Form<LoginForm>,
) -> Response {
    let email = form.email.trim().to_lowercase();
    match accounts::authenticate_gaia(&d1, &email, &form.password).await {
        Ok(Some(_account)) => {
            let session = accounts::make_session(&email, "gaia");
            let cookie = format!(
                "{}={}; Path=/; Max-Age={}; SameSite=Lax; HttpOnly",
                accounts::gaia_cookie(),
                session,
                accounts::cookie_max_age()
            );
            let mut resp = Response::new(Body::empty());
            *resp.status_mut() = StatusCode::FOUND;
            if let Ok(v) = HeaderValue::from_str(&cookie) {
                resp.headers_mut().insert(header::SET_COOKIE, v);
            }
            if let Ok(v) = HeaderValue::from_str("/signin/chrome/sync") {
                resp.headers_mut().insert(header::LOCATION, v);
            }
            resp
        }
        _ => login_page("邮箱或密码错误"),
    }
}

/// Second leg of Dice: ENABLE_SYNC. Needs the gaia session to know identity.
async fn enable_sync(
    Extension(d1): Extension<Arc<D1Database>>,
    headers: axum::http::HeaderMap,
) -> Response {
    let session = cookie_value(&headers, accounts::gaia_cookie());
    let email = session
        .as_deref()
        .and_then(|v| accounts::verify_session(v, "gaia"));
    let account = match email {
        Some(e) => accounts::get_gaia(&d1, &e).await.ok().flatten(),
        None => None,
    };
    match account {
        Some(a) => dice_response("ENABLE_SYNC", &a.email, &a.gaia_id, None),
        None => (StatusCode::UNAUTHORIZED, "no session").into_response(),
    }
}

/// Build the `X-Chrome-ID-Consistency-Response` header Chromium expects.
fn dice_response(action: &str, email: &str, gaia_id: &str, redirect: Option<&str>) -> Response {
    let value = format!(
        "action={action},authuser=1,id={gaia_id},email={email},authorization_code=selfsync-auth-code"
    );
    let mut resp = Response::new(Body::empty());
    if let Ok(v) = HeaderValue::from_str(&value) {
        resp.headers_mut().insert("x-chrome-id-consistency-response", v);
    }
    if let Some(loc) = redirect {
        if let Ok(v) = HeaderValue::from_str(loc) {
            resp.headers_mut().insert(header::LOCATION, v);
            *resp.status_mut() = StatusCode::FOUND;
        }
    }
    resp
}

fn login_page(error: &str) -> Response {
    let err = if error.is_empty() {
        String::new()
    } else {
        format!("<p style='color:red'>{error}</p>")
    };
    let html = format!(
        r#"<!doctype html><html lang="zh"><head><meta charset="utf-8">
<title>selfsync 登录</title>
<style>body{{font-family:system-ui;max-width:360px;margin:80px auto;padding:0 16px}}
input,button{{width:100%;padding:10px;margin:6px 0;box-sizing:border-box}}
button{{background:#1a73e8;color:#fff;border:0;border-radius:4px;cursor:pointer}}</style>
</head><body><h2>selfsync 登录</h2>
<form method="post" action="/signin/submit">
<input name="email" type="email" placeholder="邮箱" required>
<input name="password" type="password" placeholder="密码" required>
<button type="submit">登录并同步</button></form>{err}</body></html>"#
    );
    (
        StatusCode::OK,
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/html; charset=utf-8"),
        )],
        html,
    )
        .into_response()
}

fn cookie_value(headers: &axum::http::HeaderMap, name: &str) -> Option<String> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(|pair| pair.trim().split_once('='))
        .find(|(k, _)| *k == name)
        .map(|(_, v)| v.to_string())
}

// ------------------------------------------------------------ OAuth stubs

async fn oauth_token() -> Response {
    (
        StatusCode::OK,
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        )],
        r#"{"access_token":"selfsync_access_token","refresh_token":"selfsync_refresh_token","expires_in":10000,"token_type":"Bearer"}"#,
    )
        .into_response()
}

async fn oauth_tokeninfo() -> Response {
    let body = r#"{"issued_to":"1234","audience":"1234","user_id":"12345","scope":"https://www.googleapis.com/auth/chrome-sync","expires_in":10000,"email":"selfsync@example.com","verified_email":true}"#;
    (
        StatusCode::OK,
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        )],
        body,
    )
        .into_response()
}

async fn oauth_userinfo() -> Response {
    (
        StatusCode::OK,
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        )],
        r#"{"id":"12345","email":"selfsync@example.com","verified_email":true}"#,
    )
        .into_response()
}

async fn get_user_info() -> Response {
    (
        StatusCode::OK,
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        )],
        r#"{"email":"selfsync@example.com","gaia_id":"12345","is_saml":false}"#,
    )
        .into_response()
}

async fn service_login() -> Response {
    (
        StatusCode::OK,
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/html"),
        )],
        "<html><body>selfsync gaia</body></html>",
    )
        .into_response()
}

async fn blank() -> Response {
    (
        StatusCode::OK,
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/html"),
        )],
        "<html><body></body></html>",
    )
        .into_response()
}
