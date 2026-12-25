//! Dice sign-in endpoints served under `--gaia-url`.

use axum::{
    Extension, Form,
    body::Body,
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use sea_orm::DatabaseConnection;
use serde::Deserialize;

use crate::gaia::{
    SYNC_SCOPE, crypto, escape_html, html_response, json_response, safe_next, session_account,
    set_cookie, store,
};
use store::Account;

/// Chromium's `ListAccounts?json=standard&laf=b64bin` probe. The empty
/// account list is the format verified to work with Chromium 162 Dice.
pub async fn list_accounts() -> Response {
    json_response(StatusCode::OK, serde_json::json!(["gaia.l.a.r", [""]]))
}

/// Dice SIGNIN leg: return the consistency header with the signed-in
/// identity and a real single-use authorization code, or show the login form.
pub async fn signin_chrome_sync(
    Extension(db): Extension<DatabaseConnection>,
    headers: HeaderMap,
) -> Response {
    let Some(account) = session_account(&db, &headers).await else {
        return login_page("", "/signin/chrome/sync");
    };
    let code = match store::create_code(&db, &account, "", "", SYNC_SCOPE, store::CODE_TTL_MS).await
    {
        Ok(c) => c,
        Err(e) => {
            tracing::error!("gaia code creation failed: {e}");
            return (StatusCode::INTERNAL_SERVER_ERROR, "internal error").into_response();
        }
    };
    dice_response("SIGNIN", &account, Some("/enable_sync"), Some(&code))
}

#[derive(Debug, Deserialize)]
pub struct LoginForm {
    email: String,
    password: String,
    #[serde(default)]
    next: String,
}

/// Verify credentials against `accounts` and set a signed Gaia session cookie.
pub async fn signin_submit(
    Extension(db): Extension<DatabaseConnection>,
    Form(form): Form<LoginForm>,
) -> Response {
    let email = form.email.trim().to_lowercase();
    let destination = safe_next(&form.next).unwrap_or_else(|| "/signin/chrome/sync".to_string());
    if email.is_empty() || form.password.is_empty() {
        return login_page("邮箱或密码错误", &destination);
    }
    match store::authenticate_gaia(&db, &email, &form.password).await {
        Ok(Some(_account)) => {
            let session = crypto::make_session(&email, "gaia");
            let cookie = format!(
                "{}={}; Path=/; Max-Age={}; SameSite=Lax; HttpOnly",
                crypto::gaia_cookie(),
                session,
                crypto::cookie_max_age()
            );
            let mut resp = Response::new(Body::empty());
            *resp.status_mut() = StatusCode::FOUND;
            set_cookie(&mut resp, cookie);
            if let Ok(v) = HeaderValue::from_str(&destination) {
                resp.headers_mut().insert(header::LOCATION, v);
            }
            resp
        }
        Ok(None) => login_page("邮箱或密码错误", &destination),
        Err(e) => {
            tracing::error!("gaia login failed: {e}");
            (StatusCode::INTERNAL_SERVER_ERROR, "internal error").into_response()
        }
    }
}

/// Dice ENABLE_SYNC leg: confirms the signed-in identity.
pub async fn enable_sync(
    Extension(db): Extension<DatabaseConnection>,
    headers: HeaderMap,
) -> Response {
    match session_account(&db, &headers).await {
        Some(account) => dice_response("ENABLE_SYNC", &account, None, None),
        None => (StatusCode::UNAUTHORIZED, "no session").into_response(),
    }
}

/// Build `X-Chrome-ID-Consistency-Response` for Chromium's Dice flow.
fn dice_response(
    action: &str,
    account: &Account,
    redirect: Option<&str>,
    code: Option<&str>,
) -> Response {
    let mut value = format!(
        "action={action},authuser=1,id={},email={}",
        account.gaia_id, account.email
    );
    if let Some(code) = code {
        value.push_str(",authorization_code=");
        value.push_str(code);
    }
    let mut resp = Response::new(Body::empty());
    if let Ok(v) = HeaderValue::from_str(&value) {
        resp.headers_mut()
            .insert("x-chrome-id-consistency-response", v);
    }
    if let Some(loc) = redirect
        && let Ok(v) = HeaderValue::from_str(loc)
    {
        resp.headers_mut().insert(header::LOCATION, v);
        *resp.status_mut() = StatusCode::FOUND;
    }
    resp
}

pub(crate) fn login_page(error: &str, next: &str) -> Response {
    let err = if error.is_empty() {
        String::new()
    } else {
        format!("<p style='color:red'>{}</p>", escape_html(error))
    };
    let next = escape_html(next);
    let html = format!(
        r#"<!doctype html><html lang="zh"><head><meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1">
<title>selfsync 登录</title>
<style>body{{font-family:system-ui;max-width:360px;margin:80px auto;padding:0 16px}}
input,button{{width:100%;padding:10px;margin:6px 0;box-sizing:border-box;border:1px solid #ccc;border-radius:4px}}
button{{background:#1a73e8;color:#fff;border:0;border-radius:4px;cursor:pointer}}</style>
</head><body><h2>selfsync 登录</h2>
<form method="post" action="/signin/submit">
<input type="hidden" name="next" value="{next}">
<input name="email" type="email" placeholder="邮箱" required>
<input name="password" type="password" placeholder="密码" required>
<button type="submit">登录并同步</button></form>{err}</body></html>"#
    );
    html_response(StatusCode::OK, html)
}

pub async fn service_login(headers: HeaderMap) -> Response {
    let next = headers
        .get(header::REFERER)
        .and_then(|v| v.to_str().ok())
        .and_then(safe_next)
        .unwrap_or_else(|| "/signin/chrome/sync".to_string());
    login_page("", &next)
}

pub async fn logout() -> Response {
    let cookie = format!(
        "{}=; Path=/; Max-Age=0; SameSite=Lax; HttpOnly",
        crypto::gaia_cookie()
    );
    let mut resp = Response::new(Body::empty());
    *resp.status_mut() = StatusCode::FOUND;
    set_cookie(&mut resp, cookie);
    if let Ok(v) = HeaderValue::from_str("/blank.html") {
        resp.headers_mut().insert(header::LOCATION, v);
    }
    resp
}

pub async fn blank() -> Response {
    html_response(StatusCode::OK, "<html><body></body></html>".to_string())
}

pub async fn check_connection_info() -> Response {
    json_response(StatusCode::OK, serde_json::json!([]))
}
