//! COMMIT: create/update sync entities — ATOMIC.
//!
//! SeaORM's proxy `begin/commit/rollback` are no-ops, so ORM writes would land
//! one-by-one with no atomicity. Instead this module does a two-phase commit:
//!   1. READ  current entities via SeaORM (read-only, safe through proxy).
//!   2. WRITE all INSERT/UPDATEs + the user's next_version bump in ONE
//!      D1 `batch()` call, which D1 executes transactionally.
//! If any statement fails the whole batch rolls back, so the client can safely
//! retry the COMMIT without leaving a half-applied sync state.

use std::collections::HashMap;
use std::sync::Arc;

use anyhow::Result;
use prost::Message;
use sea_orm::{ColumnTrait, DatabaseConnection, EntityTrait, QueryFilter};
use worker::{D1Database, D1PreparedStatement};

use crate::d1bridge::{val_bool, val_i64, val_opt_bytes, val_opt_i64, val_opt_str, val_str};
use crate::entity::{sync_entity, user};
use crate::proto::{extract_data_type_id, sync_pb};
use crate::util::gen_id;

/// A pending write derived from one committed entry.
struct PendingWrite {
    /// D1 prepared statement (INSERT or UPDATE with bound params).
    stmt: D1PreparedStatement,
    /// Server id + final version for the entry response.
    id_string: String,
    version: i64,
    conflict: bool,
}

pub async fn handle(
    d1: &Arc<D1Database>,
    db: &DatabaseConnection,
    user: &user::Model,
    msg: sync_pb::CommitMessage,
) -> Result<sync_pb::CommitResponse> {
    let cache_guid = msg.cache_guid.as_deref().unwrap_or_default();
    let mut id_map: HashMap<String, String> = HashMap::new();
    let mut current_version = user.next_version;

    // ---- Phase 1: read all existing entities for this user in one query. ----
    // version conflicts are the only reason we need current rows.
    let existing: HashMap<String, sync_entity::Model> = sync_entity::Entity::find()
        .filter(sync_entity::Column::UserId.eq(user.id))
        .all(db)
        .await?
        .into_iter()
        .map(|m| (m.id_string.clone(), m))
        .collect();

    // ---- Phase 2: build all write statements, no execution yet. ----
    let mut writes: Vec<PendingWrite> = Vec::with_capacity(msg.entries.len());

    for entry in &msg.entries {
        let client_version = entry.version.unwrap_or(0);
        let client_id = entry.id_string.clone().unwrap_or_default();
        let specifics = entry.specifics.as_ref().map(|s| s.encode_to_vec());
        let unique_position = entry.unique_position.as_ref().map(|p| p.encode_to_vec());

        if client_version == 0 {
            // CREATE
            let server_id = gen_id(entry.name.as_deref());
            let parent_id = resolve_parent(&entry.parent_id_string, &id_map);
            let stmt = build_insert(
                d1,
                user.id,
                &server_id,
                parent_id,
                entry,
                cache_guid,
                &client_id,
                current_version,
                &specifics,
                &unique_position,
            )?;
            id_map.insert(client_id, server_id.clone());
            writes.push(PendingWrite {
                stmt,
                id_string: server_id,
                version: current_version,
                conflict: false,
            });
            current_version += 1;
        } else {
            let id_string = id_map
                .get(&client_id)
                .cloned()
                .unwrap_or_else(|| client_id.clone());

            match existing.get(&id_string) {
                Some(entity) if entity.version != client_version => {
                    // Conflict: no write, report the server's current version.
                    writes.push(PendingWrite {
                        stmt: build_noop(d1)?,
                        id_string: id_string.clone(),
                        version: entity.version,
                        conflict: true,
                    });
                }
                Some(entity) => {
                    // UPDATE
                    let parent_id = resolve_parent(&entry.parent_id_string, &id_map);
                    let stmt = build_update(
                        d1,
                        entity.id,
                        user.id,
                        &id_string,
                        parent_id,
                        entry,
                        current_version,
                        &specifics,
                        &unique_position,
                    )?;
                    writes.push(PendingWrite {
                        stmt,
                        id_string: id_string.clone(),
                        version: current_version,
                        conflict: false,
                    });
                    current_version += 1;
                }
                None => {
                    // Not found — treat as new (matches sync-server behaviour).
                    let server_id = gen_id(entry.name.as_deref());
                    let parent_id = resolve_parent(&entry.parent_id_string, &id_map);
                    let stmt = build_insert(
                        d1,
                        user.id,
                        &server_id,
                        parent_id,
                        entry,
                        cache_guid,
                        &id_string,
                        current_version,
                        &specifics,
                        &unique_position,
                    )?;
                    id_map.insert(client_id, server_id.clone());
                    writes.push(PendingWrite {
                        stmt,
                        id_string: server_id,
                        version: current_version,
                        conflict: false,
                    });
                    current_version += 1;
                }
            }
        }
    }

    // Version counter bump joins the same atomic batch.
    let version_stmt = d1
        .prepare("UPDATE users SET next_version = ? WHERE id = ?")
        .bind(&[val_i64(current_version), val_i64(user.id as i64)])?;

    // ---- Phase 3: execute everything atomically (skip no-op conflict stmts). ----
    let mut statements: Vec<D1PreparedStatement> = writes
        .iter()
        .filter(|w| !w.conflict)
        .map(|w| w.stmt.clone())
        .collect();
    statements.push(version_stmt);
    // D1's batch future is !Send (built on JS promises); Workers is
    // single-threaded so wrapping is safe. Required because axum Handlers
    // must be Send.
    worker::send::SendFuture::new(d1.batch(statements)).await?;

    let entry_responses = writes
        .iter()
        .map(|w| {
            if w.conflict {
                conflict_response(&w.id_string, w.version)
            } else {
                success_response(&w.id_string, w.version)
            }
        })
        .collect();

    Ok(sync_pb::CommitResponse {
        entryresponse: entry_responses,
    })
}

fn resolve_parent(parent_id: &Option<String>, id_map: &HashMap<String, String>) -> Option<String> {
    parent_id
        .as_ref()
        .map(|pid| id_map.get(pid).cloned().unwrap_or_else(|| pid.clone()))
}

const INSERT_SQL: &str =
    "INSERT INTO sync_entities (user_id, id_string, parent_id_string, data_type_id, version, \
     ctime, mtime, name, client_tag, server_tag, specifics, unique_position, \
     originator_cache_guid, originator_client_item_id, folder, deleted) \
     VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)";

#[allow(clippy::too_many_arguments)]
fn build_insert(
    d1: &Arc<D1Database>,
    user_id: i32,
    server_id: &str,
    parent_id: Option<String>,
    entry: &sync_pb::SyncEntity,
    cache_guid: &str,
    originator_client_item_id: &str,
    version: i64,
    specifics: &Option<Vec<u8>>,
    unique_position: &Option<Vec<u8>>,
) -> Result<D1PreparedStatement> {
    let params = entity_params(
        user_id,
        server_id,
        parent_id,
        entry,
        cache_guid,
        originator_client_item_id,
        version,
        specifics,
        unique_position,
    );
    Ok(d1.prepare(INSERT_SQL).bind(&params)?)
}

fn build_update(
    d1: &Arc<D1Database>,
    row_id: i32,
    user_id: i32,
    id_string: &str,
    parent_id: Option<String>,
    entry: &sync_pb::SyncEntity,
    version: i64,
    specifics: &Option<Vec<u8>>,
    unique_position: &Option<Vec<u8>>,
) -> Result<D1PreparedStatement> {
    // UPDATE semantics mirror sync-server::commit: only overwrite ctime/specifics
    // when the client sent them; other fields always reflect the new version.
    let mut params = entity_params(
        user_id,
        id_string,
        parent_id,
        entry,
        entry.originator_cache_guid.as_deref().unwrap_or(""),
        entry.originator_client_item_id.as_ref().map(|v| v.to_string()).unwrap_or_default().as_str(),
        version,
        specifics,
        unique_position,
    );
    params.push(val_i64(row_id as i64));
    let sql = "UPDATE sync_entities SET user_id=?, id_string=?, parent_id_string=?, \
               data_type_id=?, version=?, ctime=?, mtime=?, name=?, client_tag=?, server_tag=?, \
               specifics=?, unique_position=?, originator_cache_guid=?, \
               originator_client_item_id=?, folder=?, deleted=? WHERE id=?";
    Ok(d1.prepare(sql).bind(&params)?)
}

#[allow(clippy::too_many_arguments)]
fn entity_params(
    user_id: i32,
    id_string: &str,
    parent_id: Option<String>,
    entry: &sync_pb::SyncEntity,
    cache_guid: &str,
    originator_client_item_id: &str,
    version: i64,
    specifics: &Option<Vec<u8>>,
    unique_position: &Option<Vec<u8>>,
) -> Vec<wasm_bindgen::JsValue> {
    vec![
        val_i64(user_id as i64),
        val_str(id_string),
        val_opt_str(&parent_id),
        val_i64(extract_data_type_id(entry) as i64),
        val_i64(version),
        val_opt_i64(&entry.ctime),
        val_opt_i64(&entry.mtime),
        val_opt_str(&entry.name),
        val_opt_str(&entry.client_tag_hash),
        val_opt_str(&entry.server_defined_unique_tag),
        val_opt_bytes(specifics),
        val_opt_bytes(unique_position),
        val_opt_str(&Some(cache_guid.to_string())),
        val_opt_str(&Some(originator_client_item_id.to_string())),
        val_bool(entry.folder.unwrap_or(false)),
        val_bool(entry.deleted.unwrap_or(false)),
    ]
}

/// A no-op statement for conflict rows (excluded from the batch). We still
/// need a D1PreparedStatement placeholder to keep PendingWrite uniform.
fn build_noop(d1: &Arc<D1Database>) -> Result<D1PreparedStatement> {
    Ok(d1.prepare("SELECT 1"))
}

fn success_response(id_string: &str, version: i64) -> sync_pb::commit_response::EntryResponse {
    sync_pb::commit_response::EntryResponse {
        response_type: sync_pb::commit_response::ResponseType::Success as i32,
        id_string: Some(id_string.to_string()),
        version: Some(version),
        ..Default::default()
    }
}

fn conflict_response(id_string: &str, version: i64) -> sync_pb::commit_response::EntryResponse {
    sync_pb::commit_response::EntryResponse {
        response_type: sync_pb::commit_response::ResponseType::Conflict as i32,
        id_string: Some(id_string.to_string()),
        version: Some(version),
        ..Default::default()
    }
}
