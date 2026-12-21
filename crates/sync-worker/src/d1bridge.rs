//! Bridge a Cloudflare D1 binding into a SeaORM `DatabaseConnection`.
//!
//! Based on the official SeaORM `proxy_cloudflare_worker_example`, with one
//! important fix for selfsync: byte blobs (`EntitySpecifics`, `UniquePosition`)
//! are bound as BLOB parameters instead of being interpolated as `X'..'` SQL.
//!
//! KNOWN LIMITATION: SeaORM's proxy `begin/commit/rollback` are no-ops, so
//! transactions in `commit.rs` are NOT atomic. See README for the plan.

use std::{collections::BTreeMap, sync::Arc};

use async_trait::async_trait;
use sea_orm::{
    Database, DatabaseConnection, DbBackend, DbErr, ProxyDatabaseTrait, ProxyExecResult, ProxyRow,
    RuntimeErr, Statement, Value, Values,
};
use wasm_bindgen::JsValue;
use worker::D1Database;

pub async fn connect_d1(d1: Arc<D1Database>) -> Result<DatabaseConnection, DbErr> {
    Database::connect_proxy(DbBackend::Sqlite, Arc::new(Box::new(D1(d1)))).await
}

/// JS value helpers for D1 `batch()` statements. D1 batch is transactional,
/// which is how COMMIT gets atomicity that the SeaORM proxy cannot provide.
pub fn val_str(s: &str) -> JsValue {
    JsValue::from_str(s)
}
pub fn val_opt_str(v: &Option<String>) -> JsValue {
    v.as_deref().map(JsValue::from_str).unwrap_or(JsValue::NULL)
}
pub fn val_i64(v: i64) -> JsValue {
    JsValue::from_f64(v as f64)
}
pub fn val_opt_i64(v: &Option<i64>) -> JsValue {
    v.map(|n| JsValue::from_f64(n as f64)).unwrap_or(JsValue::NULL)
}
pub fn val_bool(v: bool) -> JsValue {
    JsValue::from_f64(if v { 1.0 } else { 0.0 })
}
pub fn val_opt_bytes(v: &Option<Vec<u8>>) -> JsValue {
    match v {
        Some(bytes) => {
            let arr = js_sys::Uint8Array::new_with_length(bytes.len() as u32);
            arr.copy_from(bytes.as_slice());
            JsValue::from(arr)
        }
        None => JsValue::NULL,
    }
}

struct D1(Arc<D1Database>);

impl std::fmt::Debug for D1 {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("D1")
    }
}

#[async_trait]
impl ProxyDatabaseTrait for D1 {
    async fn query(&self, statement: Statement) -> Result<Vec<ProxyRow>, DbErr> {
        let d1 = Arc::clone(&self.0);
        let sql = statement.sql.clone();
        let values = map_values(&statement);

        worker::send::SendFuture::new(async move {
            let res = d1.prepare(&sql).bind(&values)?.all().await?;
            if let Some(message) = res.error() {
                anyhow::bail!("{message}");
            }
            let rows = res.results::<serde_json::Value>()?;
            Ok(rows.into_iter().map(json_to_proxy_row).collect::<Vec<_>>())
        })
        .await
        .map_err(|e: anyhow::Error| DbErr::Exec(RuntimeErr::Internal(e.to_string())))
    }

    async fn execute(&self, statement: Statement) -> Result<ProxyExecResult, DbErr> {
        let d1 = Arc::clone(&self.0);
        let sql = statement.sql.clone();
        let values = map_values(&statement);

        worker::send::SendFuture::new(async move {
            let result = d1.prepare(&sql).bind(&values)?.run().await?;
            if let Some(message) = result.error() {
                anyhow::bail!("{message}");
            }
            // workers-rs 0.9's `meta()` and `first()` deserialize a
            // `num_items` field that miniflare returns as null, which fails
            // at runtime. `raw()` bypasses both wrappers: it returns rows as
            // arrays, avoiding the broken meta object entirely.
            let rows = d1
                .prepare("SELECT last_insert_rowid() AS id")
                .raw::<i64>()
                .await?;
            let last_insert_id = rows
                .first()
                .and_then(|r| r.first())
                .copied()
                .unwrap_or(0)
                .max(0) as u64;
            Ok(ProxyExecResult {
                last_insert_id,
                // SeaORM only relies on last_insert_id for model hydration;
                // rows_affected is informational here.
                rows_affected: 1,
            })
        })
        .await
        .map_err(|e: anyhow::Error| DbErr::Conn(RuntimeErr::Internal(e.to_string())))
    }
}

/// Map SeaORM values to JS values passed to D1's `.bind()`.
///
/// Blob values become `Uint8Array` bind parameters (D1 stores them as SQLite
/// BLOB). This is what lets protobuf bytes round-trip correctly — the upstream
/// example stringified them into SQL, which breaks on arbitrary binary data.
fn map_values(statement: &Statement) -> Vec<JsValue> {
    match &statement.values {
        Some(Values(values)) => values
            .iter()
            .map(|val| match val {
                Value::Bool(Some(v)) => JsValue::from(*v),
                Value::Char(Some(v)) => JsValue::from(v.to_string()),
                Value::Float(Some(v)) => JsValue::from_f64(*v as f64),
                Value::Double(Some(v)) => JsValue::from_f64(*v),
                Value::BigInt(Some(v)) => JsValue::from_f64(*v as f64),
                Value::Int(Some(v)) => JsValue::from_f64(*v as f64),
                Value::SmallInt(Some(v)) => JsValue::from_f64(*v as f64),
                Value::TinyInt(Some(v)) => JsValue::from_f64(*v as f64),
                Value::BigUnsigned(Some(v)) => JsValue::from_f64(*v as f64),
                Value::Unsigned(Some(v)) => JsValue::from_f64(*v as f64),
                Value::SmallUnsigned(Some(v)) => JsValue::from_f64(*v as f64),
                Value::TinyUnsigned(Some(v)) => JsValue::from_f64(*v as f64),
                Value::String(Some(v)) => JsValue::from(v.as_str()),
                Value::Bytes(Some(v)) => {
                    let arr = js_sys::Uint8Array::new_with_length(v.len() as u32);
                    arr.copy_from(v.as_slice());
                    JsValue::from(arr)
                }
                _ => JsValue::NULL,
            })
            .collect(),
        None => Vec::new(),
    }
}

/// Columns declared `i32` in the SeaORM entities. Everything else numeric is
/// `i64` (or a float), which must map to Value::BigInt for TryGetable.
fn is_i32_column(name: &str) -> bool {
    matches!(name, "id" | "user_id" | "data_type_id")
}

/// Columns declared `bool` in the SeaORM entities (stored as 0/1 in SQLite).
fn is_bool_column(name: &str) -> bool {
    matches!(name, "folder" | "deleted")
}

/// BLOB columns: D1 returns these as base64 strings in JSON results.
fn is_blob_column(name: &str) -> bool {
    matches!(name, "specifics" | "unique_position")
}

fn json_to_proxy_row(row: serde_json::Value) -> ProxyRow {
    let mut values = BTreeMap::new();
    let Some(obj) = row.as_object() else {
        return ProxyRow { values };
    };
    for (k, v) in obj {
        let sea_val = match v {
            serde_json::Value::Null => Value::String(None),
            serde_json::Value::Bool(v) => Value::Bool(Some(*v)),
            serde_json::Value::Number(v) => {
                // D1's JSON result loses SQLite types. SeaORM's TryGetable is
                // strict: bool columns need Value::Bool, i32 need Value::Int,
                // i64 (version, timestamps, num_items) need Value::BigInt.
                // Map by column name — complete for selfsync's entity set.
                if let Some(i) = v.as_i64() {
                    if is_bool_column(k) {
                        Value::Bool(Some(i != 0))
                    } else if is_i32_column(k) {
                        Value::Int(Some(i as i32))
                    } else {
                        Value::BigInt(Some(i))
                    }
                } else {
                    Value::Double(Some(v.as_f64().unwrap_or(0.0)))
                }
            }
            // D1 BLOB columns arrive either as base64 strings or as arrays of
            // byte numbers (serde_wasm_bindgen's representation of Uint8Array).
            // Restore them to bytes so SeaORM's `Value::Bytes` gets the original
            // protobuf payload (otherwise GET_UPDATES returns specifics=none).
            serde_json::Value::String(v) if is_blob_column(k) => {
                match base64::Engine::decode(&base64::engine::general_purpose::STANDARD, v.as_bytes()) {
                    Ok(bytes) => Value::Bytes(Some(bytes)),
                    Err(_) => Value::String(Some(v.clone())),
                }
            }
            serde_json::Value::Array(items) if is_blob_column(k) => {
                let bytes: Vec<u8> = items
                    .iter()
                    .filter_map(|n| n.as_u64().map(|v| v as u8))
                    .collect();
                Value::Bytes(Some(bytes))
            }
            serde_json::Value::String(v) => Value::String(Some(v.clone())),
            _ => Value::String(Some(v.to_string())),
        };
        values.insert(k.clone(), sea_val);
    }
    ProxyRow { values }
}
