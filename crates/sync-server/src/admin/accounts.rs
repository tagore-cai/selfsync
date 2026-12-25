//! Admin login and Gaia account management on the admin listener.
//!
//! Admins are a separate identity set from Gaia sync accounts: an admin can
//! create/update/delete Gaia accounts but their own credentials never sync
//! browser data. Password hashes and signed session cookies share the
//! `src/gaia/crypto.rs` formats with selfsync-worker.

use axum::{
    Extension, Form, Router,
    body::Body,
    extract::Query,
    http::{HeaderValue, StatusCode, header},
    middleware::Next,
    response::{IntoResponse, Redirect, Response},
    routing::{get, post},
};
use sea_orm::{DatabaseConnection, TransactionTrait};
use serde::Deserialize;

use crate::gaia::{cookie_value, crypto, escape_html, safe_next, store};
use crate::handler::init;

/// Routes that require a valid admin session cookie.
pub fn protected_router() -> Router {
    Router::new()
        .route("/accounts", get(accounts_page))
        .route("/accounts/add", post(account_add))
        .route("/accounts/delete", post(account_delete))
        .route("/logout", post(logout))
}

pub async fn auth_guard(req: axum::extract::Request, next: Next) -> Response {
    let cookie = cookie_value(req.headers(), crypto::admin_cookie());
    let ok = cookie
        .as_deref()
        .and_then(|v| crypto::verify_session(v, "admin"))
        .is_some();
    if !ok {
        let path = req.uri().path();
        return Redirect::to(&format!("/admin/login?next={}", urlencode(path))).into_response();
    }
    next.run(req).await
}

fn urlencode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

#[derive(Debug, Deserialize)]
pub struct LoginNext {
    #[serde(default)]
    pub next: String,
}

pub async fn login_page(
    Extension(db): Extension<DatabaseConnection>,
    Query(params): Query<LoginNext>,
) -> Response {
    let bootstrap = store::count_admins(&db).await.unwrap_or(0) == 0;
    let next = escape_html(&params.next);
    let (title, hint, btn) = if bootstrap {
        (
            "创建第一个管理员",
            "系统还没有管理员。设置后请妥善保存，之后用它管理 Gaia 同步账户。",
            "创建并登录",
        )
    } else {
        (
            "selfsync 管理后台",
            "用管理员账号登录（与 Gaia 同步账号是两套）",
            "登录",
        )
    };
    page_response(&format!(
        r#"<!doctype html><html lang="zh"><head><meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1">
<title>{title}</title>
<style>body{{font-family:system-ui;max-width:380px;margin:80px auto;padding:0 16px}}
input,button{{width:100%;padding:11px;margin:7px 0;box-sizing:border-box;border:1px solid #ccc;border-radius:4px}}
button{{background:#1a73e8;color:#fff;border:0;cursor:pointer;font-size:15px}}
h2{{margin-bottom:4px}}p.hint{{color:#666;font-size:13px}}</style></head>
<body><h2>{title}</h2><p class="hint">{hint}</p>
<form method="post" action="/admin/login">
<input type="hidden" name="next" value="{next}">
<input name="email" type="email" placeholder="管理员邮箱" required>
<input name="password" type="password" placeholder="密码" required>
<button type="submit">{btn}</button></form></body></html>"#
    ))
}

#[derive(Debug, Deserialize)]
pub struct LoginForm {
    email: String,
    password: String,
    #[serde(default)]
    next: String,
}

pub async fn login_submit(
    Extension(db): Extension<DatabaseConnection>,
    Form(form): Form<LoginForm>,
) -> Response {
    let email = form.email.trim().to_lowercase();
    if email.is_empty() || form.password.is_empty() {
        return (StatusCode::BAD_REQUEST, "邮箱和密码不能为空").into_response();
    }
    if store::count_admins(&db).await.unwrap_or(0) == 0
        && let Err(e) = store::upsert_admin(&db, &email, &form.password).await
    {
        tracing::error!("admin bootstrap failed: {e}");
        return (StatusCode::INTERNAL_SERVER_ERROR, "internal error").into_response();
    }
    let ok = match store::authenticate_admin(&db, &email, &form.password).await {
        Ok(v) => v,
        Err(e) => {
            tracing::error!("admin auth failed: {e}");
            return (StatusCode::INTERNAL_SERVER_ERROR, "internal error").into_response();
        }
    };
    if !ok {
        return (StatusCode::UNAUTHORIZED, "管理员邮箱或密码错误").into_response();
    }
    let session = crypto::make_session(&email, "admin");
    let cookie = format!(
        "{}={}; Path=/; Max-Age={}; SameSite=Lax; HttpOnly",
        crypto::admin_cookie(),
        session,
        crypto::cookie_max_age()
    );
    let mut resp = Response::new(Body::empty());
    *resp.status_mut() = StatusCode::FOUND;
    if let Ok(v) = HeaderValue::from_str(&cookie) {
        resp.headers_mut().insert(header::SET_COOKIE, v);
    }
    let dest = safe_next(&form.next).unwrap_or_else(|| "/".to_string());
    if let Ok(v) = HeaderValue::from_str(&dest) {
        resp.headers_mut().insert(header::LOCATION, v);
    }
    resp
}

pub async fn logout() -> Response {
    let cookie = format!(
        "{}=; Path=/; Max-Age=0; SameSite=Lax; HttpOnly",
        crypto::admin_cookie()
    );
    let mut resp = Redirect::to("/admin/login").into_response();
    if let Ok(v) = HeaderValue::from_str(&cookie) {
        resp.headers_mut().insert(header::SET_COOKIE, v);
    }
    resp
}

async fn accounts_page(Extension(db): Extension<DatabaseConnection>) -> Response {
    let accounts = match store::list_gaia(&db).await {
        Ok(a) => a,
        Err(e) => {
            tracing::error!("gaia account list failed: {e}");
            return (StatusCode::INTERNAL_SERVER_ERROR, "internal error").into_response();
        }
    };
    let rows = accounts
        .iter()
        .map(|a| {
            format!(
                "<tr><td>{}</td><td>{}</td><td><form method='post' action='/accounts/delete' \
                 style='display:inline'><input type='hidden' name='email' value='{}'/>\
                 <button type='submit'>删除</button></form></td></tr>",
                escape_html(&a.email),
                escape_html(&a.gaia_id),
                escape_html(&a.email)
            )
        })
        .collect::<Vec<_>>()
        .join("");
    page_response(&format!(
        r#"<!doctype html><html lang="zh"><head><meta charset="utf-8">
<title>selfsync 账户管理</title>
<style>body{{font-family:system-ui;max-width:760px;margin:40px auto;padding:0 16px}}
table{{border-collapse:collapse;width:100%}}td,th{{border:1px solid #ddd;padding:8px;text-align:left}}
input,button{{padding:8px;margin:4px 0}}nav a{{margin-right:14px}}</style></head>
<body><nav><a href="/">设备与用户</a><a href="/accounts">Gaia 账户</a></nav>
<h2>Gaia 同步账户</h2>
<p>这些邮箱+密码用于 Chromium 登录 Gaia，各自同步到独立数据空间。</p>
<form method="post" action="/accounts/add">
<input name="email" type="email" placeholder="邮箱" required>
<input name="password" type="password" placeholder="密码（留空则保留原密码）">
<button type="submit">添加 / 更新</button></form>
<table><tr><th>邮箱</th><th>Gaia ID</th><th>操作</th></tr>{rows}</table>
<form method="post" action="/logout"><button type="submit">退出登录</button></form>
</body></html>"#
    ))
}

#[derive(Debug, Deserialize)]
struct AccountForm {
    email: String,
    #[serde(default)]
    password: String,
}

async fn account_add(
    Extension(db): Extension<DatabaseConnection>,
    Form(form): Form<AccountForm>,
) -> Response {
    let email = form.email.trim().to_lowercase();
    if email.is_empty() || !email.contains('@') || email.len() > 254 {
        return (StatusCode::BAD_REQUEST, "邮箱格式不正确").into_response();
    }
    match store::upsert_gaia(&db, &email, &form.password).await {
        Ok(()) => Redirect::to("/accounts").into_response(),
        Err(e) => {
            tracing::error!("gaia account upsert failed: {e}");
            (StatusCode::INTERNAL_SERVER_ERROR, "internal error").into_response()
        }
    }
}

#[derive(Debug, Deserialize)]
struct AccountDeleteForm {
    email: String,
}

async fn account_delete(
    Extension(db): Extension<DatabaseConnection>,
    Form(form): Form<AccountDeleteForm>,
) -> Response {
    let email = form.email.trim().to_lowercase();
    match delete_gaia_account(&db, &email).await {
        Ok(()) => Redirect::to("/accounts").into_response(),
        Err(e) => {
            tracing::error!(email = %email, "gaia account delete failed: {e}");
            (StatusCode::INTERNAL_SERVER_ERROR, "internal error").into_response()
        }
    }
}

/// Remove the Gaia identity, its OAuth credentials, and all synced data for
/// the same email in one transaction.
async fn delete_gaia_account(db: &DatabaseConnection, email: &str) -> anyhow::Result<()> {
    let txn = db.begin().await?;
    let profiles = init::delete_email_data_in(&txn, email).await?;
    store::delete_gaia_in(&txn, email).await?;
    txn.commit().await?;
    tracing::info!(
        email = %email,
        profiles,
        "gaia account, tokens and sync data deleted"
    );
    Ok(())
}

fn page_response(html: &str) -> Response {
    (
        StatusCode::OK,
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/html; charset=utf-8"),
        )],
        html.to_string(),
    )
        .into_response()
}
