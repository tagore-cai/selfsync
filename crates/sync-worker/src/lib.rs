//! selfsync on Cloudflare Workers.
//!
//! An axum Router is invoked directly from the `fetch` handler via the
//! `worker` crate's `axum` feature; D1 is bridged into SeaORM through the
//! `proxy` feature. The protobuf definitions are reused from sync-server's
//! proto/ directory at build time, so the wire format is identical.

mod accounts;
mod admin;
mod auth;
mod commit;
mod d1bridge;
mod device;
mod entity;
mod fake_gaia;
mod get_updates;
mod init;
mod progress;
mod proto;
mod route;
mod util;

use std::sync::Arc;

use tower_service::Service;
use worker::{Context, Env, HttpRequest, Result, console_error, event, D1Database};

/// Minimal percent-decoding for query values (client_id is normally base64).
fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(h), Some(l)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push(h * 16 + l);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

#[event(fetch)]
async fn fetch(req: HttpRequest, env: Env, _ctx: Context) -> Result<axum::http::Response<axum::body::Body>> {
    console_error_panic_hook::set_once();

    // D1 binding name: prefer the explicit production name used by real
    // deployments (selfsync_prod), fall back to `DB` for the public example
    // template and staging. This keeps both configs working without edits.
    let d1: Arc<D1Database> = Arc::new(
        env.d1("selfsync_prod")
            .or_else(|_| env.d1("DB"))?,
    );
    let db = d1bridge::connect_d1(Arc::clone(&d1))
        .await
        .map_err(|e| worker::Error::from(e.to_string()))?;

    // Chromium appends `?client_id=<cache_guid>` to every sync request. Parse
    // it here (before axum) and pass it as a plain Extension — axum's `Query`
    // extractor is !Send in the Workers runtime and cannot be used.
    let mut req = req;
    let query_string = req.uri().query().map(str::to_string);
    let client_id = query_string.as_deref().and_then(|q| {
        q.split('&').find_map(|kv| {
            let mut it = kv.splitn(2, '=');
            if it.next() == Some("client_id") {
                it.next().map(percent_decode)
            } else {
                None
            }
        })
    });
    req.extensions_mut().insert(route::ClientId(client_id));
    req.extensions_mut().insert(route::QueryString(query_string));
    // Shared D1 handle for FakeGaia / admin account handlers (axum Extension).
    req.extensions_mut().insert(Arc::clone(&d1));

    // Chromium appends `/command/` with a trailing slash. tower-http's
    // NormalizePathLayer did not take effect in this wasm+axum build, so
    // normalize the path here (same semantics as sync-server's layer).
    {
        let path = req.uri().path().to_string();
        if path.len() > 1 && path.ends_with('/') {
            let trimmed = path.trim_end_matches('/');
            let new_uri = match req.uri().query() {
                Some(q) => format!("{trimmed}?{q}"),
                None => trimmed.to_string(),
            };
            if let Ok(uri) = new_uri.parse() {
                *req.uri_mut() = uri;
            }
        }
    }

    route::router(db, d1).call(req).await.map_err(|e| {
        console_error!("router error: {e:?}");
        worker::Error::from(format!("{e:?}"))
    })
}
