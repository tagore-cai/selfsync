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

use askama::Template;
use axum::{
    Extension, Form, Router,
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
    Router::new()
        .route("/admin", get(index))
        .route("/admin/", get(index))
        .route("/admin/settings/device-approval", post(toggle_approval))
        .route("/admin/settings/device-limit", post(update_limit))
        .route("/admin/devices/clear-pending", post(clear_pending_devices))
        .route("/admin/devices/{id}/approve", post(approve))
        .route("/admin/devices/{id}/reject", post(reject))
        .route("/admin/devices/{id}/delete", post(delete_device))
        .layer(middleware::from_fn(check_request))
        .layer(Extension(db))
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
