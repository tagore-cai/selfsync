use axum::{
    Extension,
    body::Bytes,
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::IntoResponse,
};
use prost::Message;
use sea_orm::DatabaseConnection;

use crate::gaia::store;
use crate::proto::sync_pb;

/// POST /event — Chromium reports sync lifecycle events (currently
/// `SyncDisabledEvent` with the client's cache GUID and store birthday when
/// the user turns sync off). The proto marks it idempotent and expects it to
/// work even for legacy clients, so there is no Bearer or device gating; we
/// just log and return an empty `EventResponse`.
pub async fn handle_event(
    Extension(db): Extension<DatabaseConnection>,
    headers: HeaderMap,
    body: Bytes,
) -> impl IntoResponse {
    let event = match sync_pb::EventRequest::decode(body.as_ref()) {
        Ok(e) => e,
        Err(e) => {
            tracing::warn!("failed to decode EventRequest: {e}");
            return (StatusCode::BAD_REQUEST, Vec::new()).into_response();
        }
    };
    let bearer = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| {
            v.strip_prefix("Bearer ")
                .or_else(|| v.strip_prefix("bearer "))
        })
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let email = match bearer {
        Some(tok) => store::authenticate_bearer(&db, tok)
            .await
            .ok()
            .flatten()
            .map(|a| a.email),
        None => None,
    };
    if let Some(disabled) = event.sync_disabled {
        tracing::info!(
            email = email.as_deref().unwrap_or("<unknown>"),
            cache_guid = disabled.cache_guid.as_deref().unwrap_or("<none>"),
            store_birthday = disabled.store_birthday.as_deref().unwrap_or("<none>"),
            "sync disabled event"
        );
    } else {
        tracing::info!(email = email.as_deref().unwrap_or("<unknown>"), "sync event");
    }
    (
        StatusCode::OK,
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/x-protobuf"),
        )],
        sync_pb::EventResponse {}.encode_to_vec(),
    )
        .into_response()
}
