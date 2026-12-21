//! Admin page on Cloudflare Workers, served under `/admin/*`.
//!
//! The native server relied on a loopback listener for security. Workers have
//! no loopback, so authentication is delegated to Cloudflare Access protecting
//! `/admin/*`; this module additionally enforces same-origin POSTs. The sync
//! endpoints stay unauthenticated (browser sync protocol cannot do interactive
//! login) — see README.

mod i18n;
mod ua;

use std::collections::HashMap;
use std::sync::Arc;

use worker::D1Database;

use askama::Template;
use axum::{
    Extension, Form, Router,
    body::Body,
    extract::Path,
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    middleware::{self, Next},
    response::{Html, IntoResponse, Redirect, Response},
    routing::{get, post},
};
use prost::Message;
use sea_orm::{ColumnTrait, DatabaseConnection, EntityTrait, Order, QueryFilter, QueryOrder};
use serde::Deserialize;

use crate::device;
use crate::entity::{device as device_entity, sync_entity, user};
use crate::proto::sync_pb;
use crate::util::now_millis;
use i18n::{LANG_COOKIE, Lang, Texts};

const DATA_TYPE_DEVICE_INFO: i32 = 154522;

/// Build the admin router with full `/admin/*` paths (merged into the main
/// router). Uses Extension<DatabaseConnection> (not State) so it merges into
/// any router regardless of that router's state type.
pub fn router<S: Clone + Send + Sync + 'static>(db: DatabaseConnection) -> Router<S> {
    // Login endpoints are public; everything else requires an admin session.
    Router::new()
        .route("/admin/login", get(login_page).post(login_submit))
        .merge(
            Router::new()
                .route("/admin", get(index))
                .route("/admin/", get(index))
                .route("/admin/settings/device-approval", post(toggle_approval))
                .route("/admin/settings/device-limit", post(update_limit))
                .route("/admin/devices/clear-pending", post(clear_pending_devices))
                .route("/admin/devices/{id}/approve", post(approve))
                .route("/admin/devices/{id}/reject", post(reject))
                .route("/admin/devices/{id}/delete", post(delete_device))
                .route("/admin/accounts", get(accounts_page))
                .route("/admin/accounts/add", post(account_add))
                .route("/admin/accounts/delete", post(account_delete))
                .layer(middleware::from_fn(auth_guard)),
        )
        .layer(middleware::from_fn(check_request))
        .layer(Extension(db))
}

/// Require a valid admin session cookie; redirect to login otherwise.
async fn auth_guard(req: axum::extract::Request, next: Next) -> Response {
    let path = req.uri().path().to_string();
    let cookie = req
        .headers()
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(|p| p.trim().split_once('='))
        .find(|(k, _)| *k == crate::accounts::admin_cookie())
        .map(|(_, v)| v.to_string());
    let ok = cookie
        .as_deref()
        .and_then(|v| crate::accounts::verify_session(v, "admin"))
        .is_some();
    if !ok {
        return axum::response::Redirect::to(&format!(
            "/admin/login?next={}",
            urlencode(&path)
        ))
        .into_response();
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
            _ => out.push_str(&format!("%{:02X}", b)),
        }
    }
    out
}

/// Refuse cross-site form POSTs. CSRF cookie/SameSite is handled by Access;
/// this is defence in depth (mirrors sync-server's same_origin check).
async fn check_request(req: axum::extract::Request, next: Next) -> Response {
    if req.method() == Method::POST && !same_origin(req.headers()) {
        return (
            StatusCode::FORBIDDEN,
            "admin page: cross-site request refused",
        )
            .into_response();
    }
    next.run(req).await
}

fn same_origin(headers: &HeaderMap) -> bool {
    let get = |name| headers.get(name).and_then(|v: &HeaderValue| v.to_str().ok());
    if let Some(site) = get("sec-fetch-site") {
        return matches!(site, "same-origin" | "none");
    }
    match (get("origin"), get("host")) {
        (None, _) => true,
        (Some(origin), Some(host)) => {
            origin.split_once("://").map(|(_, rest)| rest) == Some(host)
        }
        (Some(_), None) => false,
    }
}

#[derive(Template)]
#[template(path = "admin.html")]
struct AdminPage {
    t: &'static Texts,
    lang: &'static str,
    approval_on: bool,
    device_limit: u64,
    active_devices: usize,
    limit_min: u64,
    limit_max: u64,
    admin_addr: String,
    version: &'static str,
    loopback: bool,
    flash: Option<String>,
    resume_hint: bool,
    pending: Vec<DeviceRow>,
    approved: Vec<DeviceRow>,
    rejected: Vec<DeviceRow>,
    users: Vec<UserRow>,
}

struct DeviceRow {
    id: i32,
    title: String,
    sub: String,
    email: String,
    ip: String,
    first_seen: String,
    last_seen: String,
    guid: String,
}
struct UserRow {
    email: String,
    browser: String,
    devices: usize,
    version: i64,
}

async fn index(
    Extension(db): Extension<DatabaseConnection>,
    Extension(query): Extension<crate::route::QueryString>,
    headers: HeaderMap,
) -> Response {
    let params = parse_query(query.0.as_deref());
    let lang = Lang::negotiate(params.get("lang").map(String::as_str), &headers);
    match render_index(&db, lang, &params).await {
        Ok(html) => {
            let mut resp = Html(html).into_response();
            if params
                .get("lang")
                .and_then(|s| Lang::parse(s))
                .is_some()
            {
                let cookie = format!(
                    "{LANG_COOKIE}={}; Path=/admin; Max-Age=31536000; SameSite=Lax",
                    lang.code()
                );
                if let Ok(v) = HeaderValue::from_str(&cookie) {
                    resp.headers_mut().insert(header::SET_COOKIE, v);
                }
            }
            resp
        }
        Err(e) => {
            worker::console_error!("admin page failed: {e:?}");
            (StatusCode::INTERNAL_SERVER_ERROR, "internal error").into_response()
        }
    }
}

fn parse_query(q: Option<&str>) -> HashMap<String, String> {
    let mut map = HashMap::new();
    if let Some(q) = q {
        for kv in q.split('&') {
            let mut it = kv.splitn(2, '=');
            if let (Some(k), Some(v)) = (it.next(), it.next()) {
                map.insert(k.to_string(), v.to_string());
            }
        }
    }
    map
}

async fn render_index(
    db: &DatabaseConnection,
    lang: Lang,
    params: &HashMap<String, String>,
) -> anyhow::Result<String> {
    let t = lang.texts();
    let now = now_millis();
    let approval_on = device::approval_required(db).await?;
    let limit = device::device_limit(db).await?;
    let devices = device_entity::Entity::find()
        .order_by(device_entity::Column::LastSeen, Order::Desc)
        .all(db)
        .await?;
    let names = device_names(db).await?;

    let row = |d: &device_entity::Model| {
        let ua_label = ua::label(&d.user_agent);
        let (title, sub) = match names.get(&d.cache_guid) {
            Some(name) => (name.clone(), ua_label),
            None => (ua_label, t.name_after_sync.to_string()),
        };
        DeviceRow {
            id: d.id,
            title,
            sub,
            email: d.email.clone(),
            ip: d.remote_addr.clone(),
            first_seen: utc_date(d.first_seen),
            last_seen: t.ago(now, d.last_seen),
            guid: short_guid(&d.cache_guid),
        }
    };
    let with_status = |s: device_entity::Status| -> Vec<DeviceRow> {
        devices
            .iter()
            .filter(|d| d.status() == s)
            .map(row)
            .collect()
    };
    let pending = with_status(device_entity::Status::Pending);
    let approved = with_status(device_entity::Status::Approved);
    let rejected = with_status(device_entity::Status::Rejected);

    let users = user::Entity::find()
        .order_by(user::Column::Id, Order::Asc)
        .all(db)
        .await?
        .into_iter()
        .map(|u| UserRow {
            devices: devices
                .iter()
                .filter(|d| {
                    d.status() == device_entity::Status::Approved
                        && d.email == u.email
                        && d.browser_kind == u.browser_kind
                })
                .count(),
            email: u.email,
            browser: u.browser_kind,
            version: u.next_version,
        })
        .collect();

    let flash = flash_message(t, params, &devices, &names);
    let resume_hint = flash.is_some() && params.get("done").map(String::as_str) == Some("approved");

    let page = AdminPage {
        t,
        lang: lang.code(),
        approval_on,
        device_limit: limit,
        active_devices: pending.len() + approved.len(),
        limit_min: *device::DEVICE_LIMIT_RANGE.start(),
        limit_max: *device::DEVICE_LIMIT_RANGE.end(),
        admin_addr: "Cloudflare Workers".to_string(),
        version: env!("CARGO_PKG_VERSION"),
        loopback: false, // Access protects /admin instead of loopback binding
        flash,
        resume_hint,
        pending,
        approved,
        rejected,
        users,
    };
    Ok(page.render()?)
}

fn flash_message(
    t: &'static Texts,
    params: &HashMap<String, String>,
    devices: &[device_entity::Model],
    names: &HashMap<String, String>,
) -> Option<String> {
    let described = |prefix: &str| {
        let id: i32 = params.get("device")?.parse().ok()?;
        let d = devices.iter().find(|d| d.id == id)?;
        let label = names.get(&d.cache_guid).cloned().unwrap_or_else(|| ua::label(&d.user_agent));
        Some(format!("{prefix}: {label} ({})", d.email))
    };
    match params.get("done").map(String::as_str)? {
        "approved" => described(t.done_approved),
        "rejected" => described(t.done_rejected),
        "on" => Some(t.done_on.to_string()),
        "off" => Some(t.done_off.to_string()),
        "limit" => Some(t.done_limit.to_string()),
        "deleted" => described(t.done_deleted),
        "cleared" => Some(t.cleared(params.get("n").and_then(|s| s.parse().ok()).unwrap_or(0))),
        _ => None,
    }
}

async fn device_names(db: &DatabaseConnection) -> anyhow::Result<HashMap<String, String>> {
    use sync_pb::entity_specifics::SpecificsVariant;
    let rows = sync_entity::Entity::find()
        .filter(sync_entity::Column::DataTypeId.eq(DATA_TYPE_DEVICE_INFO))
        .filter(sync_entity::Column::Deleted.eq(false))
        .all(db)
        .await?;
    let mut names = HashMap::new();
    for row in rows {
        let Some(bytes) = row.specifics else { continue };
        let Ok(specs) = sync_pb::EntitySpecifics::decode(bytes.as_slice()) else { continue };
        if let Some(SpecificsVariant::DeviceInfo(info)) = specs.specifics_variant
            && let (Some(guid), Some(name)) = (info.cache_guid, info.client_name)
            && !name.is_empty()
        {
            names.insert(guid, name);
        }
    }
    Ok(names)
}

#[derive(Deserialize)]
struct ToggleForm {
    enabled: String,
}
async fn toggle_approval(
    Extension(db): Extension<DatabaseConnection>,
    Form(form): Form<ToggleForm>,
) -> Response {
    let on = form.enabled == "1";
    match device::set_approval_required(&db, on).await {
        Ok(()) => Redirect::to(if on { "/admin/?done=on" } else { "/admin/?done=off" }).into_response(),
        Err(e) => {
            worker::console_error!("toggle approval failed: {e:?}");
            (StatusCode::INTERNAL_SERVER_ERROR, "internal error").into_response()
        }
    }
}

#[derive(Deserialize)]
struct LimitForm {
    limit: String,
}
async fn update_limit(
    Extension(db): Extension<DatabaseConnection>,
    Form(form): Form<LimitForm>,
) -> Response {
    let Some(limit) = form.limit.trim().parse::<u64>().ok().filter(|n| device::DEVICE_LIMIT_RANGE.contains(n)) else {
        return (StatusCode::BAD_REQUEST, "device limit out of range").into_response();
    };
    match device::set_device_limit(&db, limit).await {
        Ok(()) => Redirect::to("/admin/?done=limit").into_response(),
        Err(e) => {
            worker::console_error!("set limit failed: {e:?}");
            (StatusCode::INTERNAL_SERVER_ERROR, "internal error").into_response()
        }
    }
}

async fn change_status(
    db: &DatabaseConnection,
    id: i32,
    status: device_entity::Status,
    done: &str,
) -> Response {
    match device::set_status(db, id, status).await {
        Ok(Some(_)) => Redirect::to(&format!("/admin/?done={done}&device={id}")).into_response(),
        Ok(None) => (StatusCode::NOT_FOUND, "no such device").into_response(),
        Err(e) => {
            worker::console_error!("status change failed: {e:?}");
            (StatusCode::INTERNAL_SERVER_ERROR, "internal error").into_response()
        }
    }
}
async fn approve(Extension(db): Extension<DatabaseConnection>, Path(id): Path<i32>) -> Response {
    change_status(&db, id, device_entity::Status::Approved, "approved").await
}
async fn reject(Extension(db): Extension<DatabaseConnection>, Path(id): Path<i32>) -> Response {
    change_status(&db, id, device_entity::Status::Rejected, "rejected").await
}
async fn delete_device(Extension(db): Extension<DatabaseConnection>, Path(id): Path<i32>) -> Response {
    match device::delete(&db, id).await {
        Ok(Some(_)) => Redirect::to(&format!("/admin/?done=deleted&device={id}")).into_response(),
        Ok(None) => (StatusCode::NOT_FOUND, "no such device").into_response(),
        Err(e) => {
            worker::console_error!("delete failed: {e:?}");
            (StatusCode::INTERNAL_SERVER_ERROR, "internal error").into_response()
        }
    }
}
async fn clear_pending_devices(Extension(db): Extension<DatabaseConnection>) -> Response {
    match device::clear_pending(&db).await {
        Ok(n) => Redirect::to(&format!("/admin/?done=cleared&n={n}")).into_response(),
        Err(e) => {
            worker::console_error!("clear pending failed: {e:?}");
            (StatusCode::INTERNAL_SERVER_ERROR, "internal error").into_response()
        }
    }
}

fn short_guid(guid: &str) -> String {
    let chars: Vec<char> = guid.chars().collect();
    if chars.len() <= 10 {
        return guid.to_string();
    }
    let head: String = chars[..4].iter().collect();
    let tail: String = chars[chars.len() - 4..].iter().collect();
    format!("{head}…{tail}")
}

/// YYYY-MM-DD in UTC for Unix milliseconds (Howard Hinnant's civil_from_days).
fn utc_date(ms: i64) -> String {
    let z = ms.div_euclid(86_400_000) + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}")
}

// ---------------------------------------------------------------- admin login

async fn login_page(Extension(d1): Extension<Arc<D1Database>>) -> Response {
    let bootstrap = crate::accounts::count_admins(&d1)
        .await
        .map(|n| n == 0)
        .unwrap_or(false);
    let (title, hint, btn, action) = if bootstrap {
        (
            "创建第一个管理员",
            "系统还没有管理员。设置后请妥善保存，之后只能从 admin 页面管理。",
            "创建并登录",
            "/admin/login",
        )
    } else {
        (
            "selfsync 管理后台",
            "用管理员账号登录（与 Gaia 同步账号是两套）",
            "登录",
            "/admin/login",
        )
    };
    let html = format!(
        r#"<!doctype html><html lang="zh"><head><meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1">
<title>{title}</title>
<style>body{{font-family:system-ui;max-width:380px;margin:80px auto;padding:0 16px}}
input,button{{width:100%;padding:11px;margin:7px 0;box-sizing:border-box;border:1px solid #ccc;border-radius:4px}}
button{{background:#1a73e8;color:#fff;border:0;cursor:pointer;font-size:15px}}
h2{{margin-bottom:4px}}p.hint{{color:#666;font-size:13px}}</style></head>
<body><h2>{title}</h2><p class="hint">{hint}</p>
<form method="post" action="{action}">
<input name="email" type="email" placeholder="管理员邮箱" required>
<input name="password" type="password" placeholder="密码" required>
<button type="submit">{btn}</button></form></body></html>"#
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

#[derive(Debug, Deserialize)]
struct AdminLoginForm {
    email: String,
    password: String,
}

async fn login_submit(
    Extension(d1): Extension<Arc<D1Database>>,
    Form(form): Form<AdminLoginForm>,
) -> Response {
    let email = form.email.trim().to_lowercase();
    if email.is_empty() || form.password.is_empty() {
        return (StatusCode::BAD_REQUEST, "邮箱和密码不能为空").into_response();
    }
    // First-run bootstrap: if no admins exist, create this one.
    let is_bootstrap = crate::accounts::count_admins(&d1)
        .await
        .map(|n| n == 0)
        .unwrap_or(false);
    if is_bootstrap {
        if let Err(e) = crate::accounts::upsert_admin(&d1, &email, &form.password).await {
            return (StatusCode::INTERNAL_SERVER_ERROR, e).into_response();
        }
    }
    let ok = match crate::accounts::authenticate_admin(&d1, &email, &form.password).await {
        Ok(v) => v,
        Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, e).into_response(),
    };
    if ok {
            let session = crate::accounts::make_session(&email, "admin");
            let cookie = format!(
                "{}={}; Path=/admin; Max-Age={}; SameSite=Lax; HttpOnly",
                crate::accounts::admin_cookie(),
                session,
                crate::accounts::cookie_max_age()
            );
            let mut resp = Response::new(Body::empty());
            *resp.status_mut() = StatusCode::FOUND;
            if let Ok(v) = HeaderValue::from_str(&cookie) {
                resp.headers_mut().insert(header::SET_COOKIE, v);
            }
            if let Ok(v) = HeaderValue::from_str("/admin") {
                resp.headers_mut().insert(header::LOCATION, v);
            }
        resp
    } else {
        (
            StatusCode::UNAUTHORIZED,
            "管理员邮箱或密码错误",
        )
            .into_response()
    }
}

// ---------------------------------------------------------------- Gaia account management

async fn accounts_page(Extension(d1): Extension<Arc<D1Database>>) -> Response {
    let accounts = match crate::accounts::list_gaia(&d1).await {
        Ok(a) => a,
        Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, e).into_response(),
    };
    let rows = accounts
        .iter()
        .map(|a| {
            format!(
                "<tr><td>{}</td><td>{}</td><td><form method='post' action='/admin/accounts/delete' \
                 style='display:inline'><input type='hidden' name='email' value='{}'/>\
                 <button type='submit'>删除</button></form></td></tr>",
                escape_html(&a.email),
                escape_html(&a.gaia_id),
                escape_html(&a.email)
            )
        })
        .collect::<Vec<_>>()
        .join("");
    let html = format!(
        r#"<!doctype html><html lang="zh"><head><meta charset="utf-8">
<title>selfsync 账户管理</title>
<style>body{{font-family:system-ui;max-width:760px;margin:40px auto;padding:0 16px}}
table{{border-collapse:collapse;width:100%}}td,th{{border:1px solid #ddd;padding:8px;text-align:left}}
input,button{{padding:8px;margin:4px 0}}nav a{{margin-right:14px}}</style></head>
<body><nav><a href="/admin">设备与用户</a><a href="/admin/accounts">Gaia 账户</a></nav>
<h2>Gaia 同步账户</h2>
<p>这些邮箱+密码用于 Chromium 登录 FakeGaia，各自同步到独立数据空间。</p>
<form method="post" action="/admin/accounts/add">
<input name="email" type="email" placeholder="邮箱" required>
<input name="password" type="password" placeholder="密码（留空则保留原密码）">
<button type="submit">添加 / 更新</button></form>
<table><tr><th>邮箱</th><th>Gaia ID</th><th>操作</th></tr>{rows}</table>
</body></html>"#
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

#[derive(Debug, Deserialize)]
struct AccountForm {
    email: String,
    #[serde(default)]
    password: String,
}

async fn account_add(
    Extension(d1): Extension<Arc<D1Database>>,
    Form(form): Form<AccountForm>,
) -> Response {
    let email = form.email.trim().to_lowercase();
    if email.is_empty() {
        return (StatusCode::BAD_REQUEST, "邮箱不能为空").into_response();
    }
    match crate::accounts::upsert_gaia(&d1, &email, &form.password).await {
        Ok(()) => axum::response::Redirect::to("/admin/accounts").into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e).into_response(),
    }
}

#[derive(Debug, Deserialize)]
struct AccountDeleteForm {
    email: String,
}

async fn account_delete(
    Extension(d1): Extension<Arc<D1Database>>,
    Form(form): Form<AccountDeleteForm>,
) -> Response {
    match crate::accounts::delete_gaia(&d1, &form.email).await {
        Ok(()) => axum::response::Redirect::to("/admin/accounts").into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e).into_response(),
    }
}

fn escape_html(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}
