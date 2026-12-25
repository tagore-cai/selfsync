mod admin;
mod auth;
mod db;
mod device;
mod gaia;
mod handler;
mod progress;
mod proto;
mod util;

use std::net::SocketAddr;

use axum::{
    Extension, Router, middleware,
    routing::{get, post},
};
use clap::Parser;
use sea_orm::DatabaseConnection;
use tower::Layer;
use tower_http::{
    decompression::RequestDecompressionLayer,
    normalize_path::{NormalizePath, NormalizePathLayer},
};

#[derive(Parser, Debug)]
#[command(
    name = "selfsync-server",
    version,
    about = "Self-hosted Chrome sync server"
)]
struct Cli {
    /// TCP address to bind (e.g. 0.0.0.0:8080)
    #[arg(long, env = "SELFSYNC_ADDR", default_value = "127.0.0.1:8080")]
    addr: String,

    /// TCP address for the admin page. Keep it on loopback unless a
    /// reverse proxy with authentication sits in front of it.
    #[arg(long, env = "SELFSYNC_ADMIN_ADDR", default_value = "127.0.0.1:8081")]
    admin_addr: String,

    /// SQLite database path.
    #[arg(long, env = "SELFSYNC_DB", default_value = "selfsync.db")]
    db: String,

    /// Device cap (1-1000). When set, overrides the admin page value on every start.
    #[arg(
        long,
        env = "SELFSYNC_ADMIN_DEVICE_LIMIT",
        value_parser = clap::value_parser!(u64).range(1..=1000)
    )]
    device_limit: Option<u64>,

    /// 1 requires approval for new devices, 0 disables it. When set, overrides the admin page value on every start.
    #[arg(
        long,
        env = "SELFSYNC_ADMIN_DEVICE_APPROVAL",
        value_parser = clap::value_parser!(u8).range(0..=1)
    )]
    device_approval: Option<u8>,

    /// Optional dedicated TCP address for Gaia sign-in/OAuth endpoints
    /// (e.g. on a separate auth host). Gaia is always also mounted on the
    /// sync listener so a single --sync-url/--gaia-url address works.
    #[arg(long, env = "SELFSYNC_GAIA_ADDR")]
    gaia_addr: Option<String>,

    /// Require a locally issued OAuth Bearer token on /command (HTTP 401
    /// otherwise). Off by default to keep Google-signed-in Chromium working.
    #[arg(
        long,
        env = "SELFSYNC_GAIA_REQUIRE_TOKEN",
        action = clap::ArgAction::Set,
        value_parser = clap::builder::BoolishValueParser::new(),
        num_args = 0..=1,
        default_missing_value = "true",
        default_value_t = false
    )]
    gaia_require_token: bool,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "selfsync_server=info,http=info".parse().unwrap()),
        )
        .init();

    tracing::info!(
        version = env!("CARGO_PKG_VERSION"),
        "selfsync server starting"
    );
    if gaia::crypto::is_default_secret() {
        tracing::warn!(
            "SESSION_SECRET is not set; using the development default. Set a random SESSION_SECRET before exposing Gaia or the admin page."
        );
    }

    let db = db::connect(&cli.db).await?;
    tracing::info!(db_path = %cli.db, "database connected");

    if let Some(limit) = cli.device_limit {
        device::set_device_limit(&db, limit).await?;
        tracing::info!(limit, "device limit set from environment");
    }
    if let Some(approval) = cli.device_approval {
        device::set_approval_required(&db, approval == 1).await?;
        tracing::info!(
            required = approval == 1,
            "device approval set from environment"
        );
    }

    let app = app_router(
        db.clone(),
        gaia::BearerPolicy {
            require_token: cli.gaia_require_token,
        },
    );

    let admin_listener = tokio::net::TcpListener::bind(&cli.admin_addr).await?;
    let admin_bound = admin_listener.local_addr()?;
    let admin_app = admin::router(
        db.clone(),
        admin::AdminConfig {
            addr: admin_bound.to_string(),
            loopback: admin_bound.ip().is_loopback(),
        },
    );
    if !admin_bound.ip().is_loopback() {
        tracing::warn!(
            bind_addr = %admin_bound,
            "admin page is not on loopback; protect it with an authenticating reverse proxy"
        );
    }
    tracing::info!(bind_addr = %admin_bound, "admin page listening");

    let listener = tokio::net::TcpListener::bind(&cli.addr).await?;
    tracing::info!(bind_addr = %cli.addr, "selfsync server listening");
    // Peer address is shown on the admin page next to each device.
    let sync = axum::serve(
        listener,
        axum::ServiceExt::<axum::extract::Request>::into_make_service_with_connect_info::<SocketAddr>(
            app,
        ),
    );
    let admin = axum::serve(admin_listener, admin_app);

    let gaia_listener_task = async {
        let Some(addr) = cli.gaia_addr.as_deref() else {
            return Ok::<(), std::io::Error>(());
        };
        let listener = tokio::net::TcpListener::bind(addr).await?;
        let bound = listener.local_addr()?;
        let gaia_app = Router::new()
            .merge(gaia::router())
            .layer(middleware::from_fn(handler::log_request))
            .layer(Extension(db.clone()));
        let gaia_app = NormalizePathLayer::trim_trailing_slash().layer(gaia_app);
        tracing::info!(bind_addr = %bound, "Gaia auth listener listening");
        axum::serve(
            listener,
            axum::ServiceExt::<axum::extract::Request>::into_make_service(gaia_app),
        )
        .await?;
        Ok(())
    };

    tokio::try_join!(
        async { sync.await },
        async { admin.await },
        gaia_listener_task,
    )?;

    Ok(())
}

/// Main sync + Gaia router. Shared with integration tests.
fn app_router(db: DatabaseConnection, policy: gaia::BearerPolicy) -> NormalizePath<Router> {
    let app = Router::new()
        .route("/healthz", get(|| async { "ok" }))
        .route("/command", post(handler::handle_command))
        .route("/chrome-sync/command", post(handler::handle_command))
        .route("/event", post(handler::handle_event))
        // Edge sync endpoint. Edge derives from Chromium, so when --sync-url is
        // set to ".../v1/feeds/me/syncEntities" the engine appends /command/.
        .route(
            "/v1/feeds/me/syncEntities/command",
            post(handler::handle_command),
        )
        .merge(gaia::router())
        .layer(middleware::from_fn(handler::log_request))
        .layer(RequestDecompressionLayer::new())
        .layer(Extension(db))
        .layer(Extension(policy));

    // Browsers append a trailing slash (`/command/`); normalize it away so the
    // route table only declares the slashless form.
    NormalizePathLayer::trim_trailing_slash().layer(app)
}

#[cfg(test)]
mod tests;
