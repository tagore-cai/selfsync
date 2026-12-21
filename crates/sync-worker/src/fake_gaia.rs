//! Minimal FakeGaia server for Chromium Dice sign-in without Google.
//!
//! Chromium supports overriding its Gaia/OAuth endpoints via command-line
//! flags (`--gaia-url`, `--google-apis-url`, `--lso-url`). This module serves
//! the handful of endpoints Chromium's Dice flow needs, returning the special
//! `X-Chrome-ID-Consistency-Response` header that tells Chromium "signed in"
//! with our own email/id. Sync traffic then goes to our `/command` endpoint.
//!
//! Based on the open-source jackyzy823/chromium-sync-server and Chromium's
//! own `google_apis/gaia/fake_gaia.cc`. EXPERIMENTAL: Dice internals vary by
//! Chromium version (esp. 142+); verify with chrome://sync-internals.

use axum::{
    Router,
    body::Body,
    http::{HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};

/// Email Chromium will report as the signed-in account. This becomes the
/// `share` field in sync requests, i.e. the selfsync user identity.
const GAIA_EMAIL: &str = "selfsync@example.com";
const GAIA_ID: &str = "12345";

/// Build the FakeGaia router. Mount at a path prefix, e.g. `/gaia`.
/// State-agnostic (uses no `State`) so it merges into any router.
pub fn router<S: Clone + Send + Sync + 'static>() -> Router<S> {
    Router::new()
        .route("/ListAccounts", post(list_accounts))
        .route("/signin/chrome/sync", get(signin_chrome_sync))
        .route("/enable_sync", get(enable_sync))
        .route("/oauth2/v4/token", post(oauth_token))
        .route("/oauth2/v2/tokeninfo", post(oauth_tokeninfo))
        .route("/oauth2/v1/userinfo", get(oauth_userinfo))
        .route("/GetUserInfo", get(get_user_info))
        .route("/ServiceLogin", get(service_login))
        .route("/blank.html", get(blank))
}

/// Authenticated account list (LSO). Empty array means "no local accounts yet".
async fn list_accounts() -> Response {
    (
        StatusCode::OK,
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        )],
        r#"["gaia.l.a.r", [""]]"#,
    )
        .into_response()
}

/// Dice sign-in entry point. Chromium sends `X-Chrome-ID-Consistency-Request`;
/// we answer with `X-Chrome-ID-Consistency-Response` carrying the identity and
/// an authorization code, then redirect to enable_sync.
async fn signin_chrome_sync() -> Response {
    let value = format!(
        "action=SIGNIN,authuser=1,id={GAIA_ID},email={GAIA_EMAIL},authorization_code=selfsync-auth-code"
    );
    let mut resp = Response::new(Body::empty());
    *resp.status_mut() = StatusCode::FOUND;
    if let Ok(v) = HeaderValue::from_str(&value) {
        resp.headers_mut().insert("x-chrome-id-consistency-response", v);
    }
    if let Ok(loc) = HeaderValue::from_str("/enable_sync") {
        resp.headers_mut().insert(header::LOCATION, loc);
    }
    resp
}

/// Second leg of Dice: confirm sync should be enabled.
async fn enable_sync() -> Response {
    let value = format!("action=ENABLE_SYNC,authuser=1,id={GAIA_ID},email={GAIA_EMAIL}");
    let mut resp = Response::new(Body::empty());
    if let Ok(v) = HeaderValue::from_str(&value) {
        resp.headers_mut().insert("x-chrome-id-consistency-response", v);
    }
    resp
}

/// OAuth2 token exchange — hand back stable fake tokens.
async fn oauth_token() -> Response {
    (
        StatusCode::OK,
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        )],
        r#"{"access_token":"selfsync_access_token","refresh_token":"selfsync_refresh_token","expires_in":10000,"token_type":"Bearer"}"#,
    )
        .into_response()
}

/// Token info lookup — Chromium validates the access token here.
async fn oauth_tokeninfo() -> Response {
    let body = format!(
        r#"{{"issued_to":"1234","audience":"1234","user_id":"{GAIA_ID}","scope":"https://www.googleapis.com/auth/chrome-sync","expires_in":10000,"email":"{GAIA_EMAIL}","verified_email":true}}"#
    );
    (
        StatusCode::OK,
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        )],
        body,
    )
        .into_response()
}

/// User info endpoint.
async fn oauth_userinfo() -> Response {
    let body = format!(r#"{{"id":"{GAIA_ID}","email":"{GAIA_EMAIL}","verified_email":true}}"#);
    (
        StatusCode::OK,
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        )],
        body,
    )
        .into_response()
}

/// Gaia GetUserInfo (JSON-ish mapping used by older flows).
async fn get_user_info() -> Response {
    let body = format!(
        r#"{{"email":"{GAIA_EMAIL}","gaia_id":"{GAIA_ID}","is_saml":false}}"#
    );
    (
        StatusCode::OK,
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        )],
        body,
    )
        .into_response()
}

/// Service login page — return a trivial HTML page; Dice flow uses the header
/// endpoints above, but some builds probe this first.
async fn service_login() -> Response {
    (StatusCode::OK, [(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/html"),
    )], "<html><body>selfsync gaia</body></html>").into_response()
}

/// Blank page used as a redirect target in the Dice flow.
async fn blank() -> Response {
    (StatusCode::OK, [(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/html"),
    )], "<html><body></body></html>").into_response()
}
