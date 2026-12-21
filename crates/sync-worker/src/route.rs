use std::sync::Arc;

use worker::D1Database;

use axum::{
    Router,
    body::Bytes,
    extract::{Extension, Request, State},
    http::{HeaderMap, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use tower_http::{
    decompression::RequestDecompressionLayer,
    normalize_path::NormalizePathLayer,
};
use prost::Message;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, ConnectionTrait, DatabaseConnection, EntityTrait, QueryFilter, Set,
};

use crate::auth::{BrowserKind, ClientIdentity, DEFAULT_EMAIL};
use crate::entity::{sync_entity, user};
use crate::proto::sync_pb;
use crate::util::{gen_encryption_key, gen_id};

const STORE_BIRTHDAY: &str = "ProductionEnvironmentDefinition";

/// client_id query param, injected by the fetch handler (Query extractor is
/// !Send in the Workers runtime).
#[derive(Clone, Debug)]
pub(crate) struct ClientId(pub Option<String>);

/// Full query string, injected by the fetch handler (Query extractor is !Send).
#[derive(Clone, Debug)]
pub(crate) struct QueryString(pub Option<String>);

struct AppState {
    db: DatabaseConnection,
    d1: Arc<D1Database>,
}

pub fn router(db: DatabaseConnection, d1: Arc<D1Database>) -> Router {
    // Admin page is a nested router under /admin so Cloudflare Access can
    // protect that prefix without touching the unauthenticated sync endpoints.
    let admin = crate::admin::router(db.clone());
    Router::new()
        .route("/healthz", get(healthz))
        .route("/command", post(handle_command))
        .route("/chrome-sync/command", post(handle_command))
        .route(
            "/v1/feeds/me/syncEntities/command",
            post(handle_command),
        )
        .merge(admin)
        .merge(crate::fake_gaia::router())
        .layer(RequestDecompressionLayer::new())
        .layer(middleware::from_fn(log_request))
        .layer(NormalizePathLayer::trim_trailing_slash())
        .with_state(Arc::new(AppState { db, d1 }))
}

/// Log every request (method, path, status) via Workers console, mirroring
/// sync-server's log_request middleware.
async fn log_request(req: Request, next: Next) -> Response {
    let method = req.method().clone();
    let path = req.uri().path().to_string();
    let query = req.uri().query().unwrap_or("").to_string();
    let response = next.run(req).await;
    let status = response.status().as_u16();
    worker::console_log!("{method} {path}?{query} -> {status}");
    response
}

async fn healthz(State(state): State<Arc<AppState>>) -> Response {
    match state
        .db
        .query_one_raw(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Sqlite,
            "SELECT 1".to_string(),
        ))
        .await
    {
        Ok(_) => (StatusCode::OK, "ok").into_response(),
        Err(e) => {
            worker::console_error!("D1 health check failed: {e:?}");
            (StatusCode::INTERNAL_SERVER_ERROR, "db error").into_response()
        }
    }
}

async fn handle_command(
    State(state): State<Arc<AppState>>,
    Extension(client_id): Extension<ClientId>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let msg = match sync_pb::ClientToServerMessage::decode(body.as_ref()) {
        Ok(m) => m,
        Err(e) => {
            worker::console_error!("protobuf decode failed: {e:?}");
            return (StatusCode::BAD_REQUEST, Vec::new()).into_response();
        }
    };

    let identity = ClientIdentity::from_request(&headers, &msg);
    let db = &state.db;

    // Device admission runs BEFORE user lookup/creation so an unapproved
    // device cannot make the server allocate a user row.
    let device_req = crate::device::DeviceRequest::new(client_id.0.as_deref(), &headers);
    match crate::device::admit(db, &identity, &device_req).await {
        Ok(crate::device::Admission::Allow) => {}
        Ok(crate::device::Admission::Deny) => {
            // TRANSIENT_ERROR makes the client back off and retry, so an
            // approved device resumes on its own.
            let resp = error_response(
                STORE_BIRTHDAY,
                sync_pb::sync_enums::ErrorType::TransientError,
            );
            return (StatusCode::OK, resp.encode_to_vec()).into_response();
        }
        Err(e) => {
            worker::console_error!("device admission failed: {e:?}");
            return (StatusCode::INTERNAL_SERVER_ERROR, Vec::new()).into_response();
        }
    }

    let user = match find_or_create_user(db, &identity).await {
        Ok(u) => u,
        Err(e) => {
            worker::console_error!("user lookup failed: {e:?}");
            return (StatusCode::INTERNAL_SERVER_ERROR, Vec::new()).into_response();
        }
    };

    if birthday_mismatch(&msg, &user) {
        let resp = error_response(&user.store_birthday, sync_pb::sync_enums::ErrorType::NotMyBirthday);
        return (StatusCode::OK, resp.encode_to_vec()).into_response();
    }

    let mut resp = sync_pb::ClientToServerResponse {
        error_code: Some(sync_pb::sync_enums::ErrorType::Success as i32),
        store_birthday: Some(user.store_birthday.clone()),
        client_command: Some(default_client_command()),
        new_bag_of_chips: Some(default_chip_bag()),
        ..Default::default()
    };

    dispatch(&state.d1, db, &user, msg, &mut resp).await;
    (StatusCode::OK, resp.encode_to_vec()).into_response()
}

async fn dispatch(
    d1: &Arc<D1Database>,
    db: &DatabaseConnection,
    user: &user::Model,
    msg: sync_pb::ClientToServerMessage,
    resp: &mut sync_pb::ClientToServerResponse,
) {
    use sync_pb::client_to_server_message::Contents;

    match msg.message_contents {
        x if x == Contents::Commit as i32 => {
            let Some(commit_msg) = msg.commit else { return };
            match crate::commit::handle(d1, db, user, commit_msg).await {
                Ok(c) => resp.commit = Some(c),
                Err(e) => {
                    worker::console_error!("commit failed: {e:?}");
                    resp.error_code = Some(sync_pb::sync_enums::ErrorType::TransientError as i32);
                }
            }
        }
        x if x == Contents::GetUpdates as i32 => {
            let Some(gu_msg) = msg.get_updates else { return };
            match crate::get_updates::handle(db, user, gu_msg).await {
                Ok(g) => resp.get_updates = Some(g),
                Err(e) => {
                    worker::console_error!("get_updates failed: {e:?}");
                    resp.error_code = Some(sync_pb::sync_enums::ErrorType::TransientError as i32);
                }
            }
        }
        other => worker::console_error!("unhandled message type: {other}"),
    }
}

async fn find_or_create_user(
    db: &DatabaseConnection,
    identity: &ClientIdentity,
) -> anyhow::Result<user::Model> {
    if let Some(u) = user::Entity::find()
        .filter(user::Column::Email.eq(&identity.email))
        .filter(user::Column::BrowserKind.eq(identity.browser.as_db_str()))
        .one(db)
        .await?
    {
        return Ok(u);
    }

    let enc_key = gen_encryption_key();
    let mut next_version = 1i64;
    let new_user = user::ActiveModel {
        email: Set(identity.email.clone()),
        browser_kind: Set(identity.browser.as_db_str().to_string()),
        store_birthday: Set(STORE_BIRTHDAY.to_string()),
        encryption_key: Set(enc_key.clone()),
        next_version: Set(next_version),
        ..Default::default()
    }
    .insert(db)
    .await?;

    // Seed Nigori + permanent folders so clients don't stall at "Initializing".
    crate::init::initialize_user_data(db, &new_user, &enc_key, &mut next_version).await?;

    let mut active: user::ActiveModel = new_user.into();
    active.next_version = Set(next_version);
    Ok(active.update(db).await?)
}

fn default_client_command() -> sync_pb::ClientCommand {
    #[allow(deprecated)]
    sync_pb::ClientCommand {
        set_sync_poll_interval: Some(14400),
        set_sync_long_poll_interval: Some(21600),
        max_commit_batch_size: Some(100),
        ..Default::default()
    }
}

fn default_chip_bag() -> sync_pb::ChipBag {
    sync_pb::ChipBag {
        server_chips: Some(b"selfsync".to_vec()),
    }
}

fn birthday_mismatch(msg: &sync_pb::ClientToServerMessage, user: &user::Model) -> bool {
    msg.store_birthday
        .as_ref()
        .is_some_and(|b| !b.is_empty() && b != &user.store_birthday)
}

fn error_response(
    birthday: &str,
    code: sync_pb::sync_enums::ErrorType,
) -> sync_pb::ClientToServerResponse {
    sync_pb::ClientToServerResponse {
        error_code: Some(code as i32),
        store_birthday: Some(birthday.to_string()),
        ..Default::default()
    }
}

// Keep these in scope for the next slice (device admission / id resolution).
#[allow(dead_code)]
fn _markers(_: BrowserKind, _: &str, _: &str) {
    let _ = DEFAULT_EMAIL;
    let _ = gen_id(None);
    let _ = sync_entity::Column::IdString;
}
