//! Per-device admission, ported from sync-server::device.
//!
//! Chromium appends `?client_id=<cache_guid>` to sync requests. When the admin
//! enables approval, unknown installs are recorded `pending` and refused until
//! approved; pending/rejected devices and devices past the cap are refused
//! without any write. Must run before user lookup/creation.

use axum::http::HeaderMap;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, DatabaseConnection, EntityTrait, PaginatorTrait, QueryFilter,
    Set, sea_query::OnConflict,
};

use crate::auth::ClientIdentity;
use crate::entity::{device, setting};
use crate::util::now_millis;

const SETTING_DEVICE_APPROVAL: &str = "device_approval";
const SETTING_DEVICE_LIMIT: &str = "device_limit";
const MAX_USER_AGENT_LEN: usize = 256;
const MAX_CACHE_GUID_LEN: usize = 64;
const MAX_EMAIL_LEN: usize = 254;

pub const DEFAULT_DEVICE_LIMIT: u64 = 20;
pub const DEVICE_LIMIT_RANGE: std::ops::RangeInclusive<u64> = 1..=1000;

#[derive(Debug, Clone, Default)]
pub struct DeviceRequest {
    pub cache_guid: Option<String>,
    pub user_agent: String,
    pub remote_addr: String,
}

impl DeviceRequest {
    pub fn new(client_id: Option<&str>, headers: &HeaderMap) -> Self {
        let cache_guid = client_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let user_agent: String = headers
            .get("user-agent")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .chars()
            .take(MAX_USER_AGENT_LEN)
            .collect();
        // Workers have no direct peer address; X-Forwarded-For is the only
        // source (informational only, client-controlled).
        let remote_addr = headers
            .get("x-forwarded-for")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.split(',').next())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("")
            .to_string();
        Self {
            cache_guid,
            user_agent,
            remote_addr,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Admission {
    Allow,
    Deny,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Action {
    Allow,
    Deny,
    Record(device::Status),
}

fn decide(existing: Option<device::Status>, approval_required: bool, at_limit: bool) -> Action {
    use device::Status::*;
    match existing {
        Some(Approved) => Action::Allow,
        Some(Pending | Rejected) => Action::Deny,
        None if at_limit => Action::Deny,
        None if approval_required => Action::Record(Pending),
        None => Action::Record(Approved),
    }
}

fn malformed(identity: &ClientIdentity, cache_guid: &str) -> bool {
    let guid_ok = cache_guid.len() <= MAX_CACHE_GUID_LEN
        && cache_guid
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"+/=-_".contains(&b));
    !guid_ok || identity.email.len() > MAX_EMAIL_LEN
}

pub async fn admit(
    db: &DatabaseConnection,
    identity: &ClientIdentity,
    req: &DeviceRequest,
) -> anyhow::Result<Admission> {
    let approval_required = approval_required(db).await?;

    let Some(cache_guid) = req.cache_guid.as_deref() else {
        // Old/non-standard client: nothing to key a device row on.
        return Ok(if approval_required {
            Admission::Deny
        } else {
            Admission::Allow
        });
    };
    if malformed(identity, cache_guid) {
        return Ok(Admission::Deny);
    }

    let now = now_millis();
    let existing = find(db, cache_guid, identity).await?;
    let at_limit = existing.is_none() && active_count(db).await? >= device_limit(db).await?;
    let action = decide(
        existing.as_ref().map(device::Model::status),
        approval_required,
        at_limit,
    );

    match (action, existing) {
        (Action::Allow, Some(row)) => {
            let mut active: device::ActiveModel = row.into();
            active.user_agent = Set(req.user_agent.clone());
            active.remote_addr = Set(req.remote_addr.clone());
            active.last_seen = Set(now);
            active.update(db).await?;
            Ok(Admission::Allow)
        }
        (Action::Record(status), None) => {
            let row = device::ActiveModel {
                cache_guid: Set(cache_guid.to_string()),
                email: Set(identity.email.clone()),
                browser_kind: Set(identity.browser.as_db_str().to_string()),
                status: Set(status.as_db_str().to_string()),
                user_agent: Set(req.user_agent.clone()),
                remote_addr: Set(req.remote_addr.clone()),
                first_seen: Set(now),
                last_seen: Set(now),
                ..Default::default()
            };
            device::Entity::insert(row)
                .on_conflict(
                    OnConflict::columns([
                        device::Column::CacheGuid,
                        device::Column::Email,
                        device::Column::BrowserKind,
                    ])
                    .do_nothing()
                    .to_owned(),
                )
                .exec_without_returning(db)
                .await?;
            Ok(if status == device::Status::Approved {
                Admission::Allow
            } else {
                Admission::Deny
            })
        }
        _ => Ok(Admission::Deny),
    }
}

async fn find(
    db: &DatabaseConnection,
    cache_guid: &str,
    identity: &ClientIdentity,
) -> anyhow::Result<Option<device::Model>> {
    Ok(device::Entity::find()
        .filter(device::Column::CacheGuid.eq(cache_guid))
        .filter(device::Column::Email.eq(&identity.email))
        .filter(device::Column::BrowserKind.eq(identity.browser.as_db_str()))
        .one(db)
        .await?)
}

pub async fn approval_required(db: &DatabaseConnection) -> anyhow::Result<bool> {
    Ok(setting::Entity::find_by_id(SETTING_DEVICE_APPROVAL)
        .one(db)
        .await?
        .is_some_and(|r| r.value == "1"))
}

pub async fn set_approval_required(db: &DatabaseConnection, on: bool) -> anyhow::Result<()> {
    let row = setting::ActiveModel {
        key: Set(SETTING_DEVICE_APPROVAL.to_string()),
        value: Set(if on { "1" } else { "0" }.to_string()),
    };
    setting::Entity::insert(row)
        .on_conflict(
            OnConflict::column(setting::Column::Key)
                .update_column(setting::Column::Value)
                .to_owned(),
        )
        .exec_without_returning(db)
        .await?;
    Ok(())
}

pub async fn set_status(
    db: &DatabaseConnection,
    id: i32,
    status: device::Status,
) -> anyhow::Result<Option<device::Model>> {
    let Some(row) = device::Entity::find_by_id(id).one(db).await? else {
        return Ok(None);
    };
    let mut active: device::ActiveModel = row.into();
    active.status = Set(status.as_db_str().to_string());
    Ok(Some(active.update(db).await?))
}

pub async fn device_limit(db: &DatabaseConnection) -> anyhow::Result<u64> {
    Ok(setting::Entity::find_by_id(SETTING_DEVICE_LIMIT)
        .one(db)
        .await?
        .and_then(|r| r.value.parse().ok())
        .unwrap_or(DEFAULT_DEVICE_LIMIT))
}

pub async fn set_device_limit(db: &DatabaseConnection, limit: u64) -> anyhow::Result<()> {
    let row = setting::ActiveModel {
        key: Set(SETTING_DEVICE_LIMIT.to_string()),
        value: Set(limit.to_string()),
    };
    setting::Entity::insert(row)
        .on_conflict(
            OnConflict::column(setting::Column::Key)
                .update_column(setting::Column::Value)
                .to_owned(),
        )
        .exec_without_returning(db)
        .await?;
    Ok(())
}

async fn active_count(db: &DatabaseConnection) -> anyhow::Result<u64> {
    Ok(device::Entity::find()
        .filter(device::Column::Status.ne(device::Status::Rejected.as_db_str()))
        .count(db)
        .await?)
}

pub async fn delete(db: &DatabaseConnection, id: i32) -> anyhow::Result<Option<device::Model>> {
    let Some(row) = device::Entity::find_by_id(id).one(db).await? else {
        return Ok(None);
    };
    device::Entity::delete_by_id(id).exec(db).await?;
    Ok(Some(row))
}

pub async fn clear_pending(db: &DatabaseConnection) -> anyhow::Result<u64> {
    let res = device::Entity::delete_many()
        .filter(device::Column::Status.eq(device::Status::Pending.as_db_str()))
        .exec(db)
        .await?;
    Ok(res.rows_affected)
}
