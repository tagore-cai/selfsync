//! OAuth2 authorization-code flow bound to real Gaia accounts.

use axum::{
    Extension,
    body::Bytes,
    extract::{Query, Request},
    http::{HeaderValue, StatusCode, header},
    response::Response,
};
use sea_orm::DatabaseConnection;
use serde::Deserialize;

use crate::gaia::signin::login_page;
use crate::gaia::{
    SYNC_SCOPE, json_response, parse_form, percent_encode, redirect_uri_allowed, session_account,
    store, token_from_request,
};
use crate::util::now_millis;

#[derive(Debug, Deserialize)]
pub struct AuthorizeParams {
    #[serde(default)]
    pub client_id: String,
    #[serde(default)]
    pub redirect_uri: String,
    #[serde(default)]
    pub response_type: String,
    #[serde(default)]
    pub state: String,
    #[serde(default)]
    pub scope: String,
}

/// OAuth2 authorization endpoint. With a Gaia session, issue a single-use
/// code and redirect to `redirect_uri`; otherwise show the login form and
/// return here after submit.
pub async fn authorize(
    Extension(db): Extension<DatabaseConnection>,
    Query(params): Query<AuthorizeParams>,
    req: Request,
) -> Response {
    if params.response_type != "code" && !params.response_type.is_empty() {
        return json_response(
            StatusCode::BAD_REQUEST,
            serde_json::json!({"error": "unsupported_response_type"}),
        );
    }
    if !params.redirect_uri.is_empty() && !redirect_uri_allowed(&params.redirect_uri, req.headers())
    {
        return json_response(
            StatusCode::BAD_REQUEST,
            serde_json::json!({"error": "invalid_request", "error_description": "redirect_uri not allowed"}),
        );
    }
    let path = req.uri().path().to_string();
    let query = req.uri().query().unwrap_or("");
    let next = if query.is_empty() {
        path
    } else {
        format!("{path}?{query}")
    };

    let Some(account) = session_account(&db, req.headers()).await else {
        return login_page("", &next);
    };
    if params.redirect_uri.is_empty() {
        return json_response(
            StatusCode::BAD_REQUEST,
            serde_json::json!({"error": "invalid_request", "error_description": "redirect_uri required"}),
        );
    }
    let scope = if params.scope.is_empty() {
        SYNC_SCOPE
    } else {
        params.scope.as_str()
    };
    let code = match store::create_code(
        &db,
        &account,
        &params.client_id,
        &params.redirect_uri,
        scope,
        store::CODE_TTL_MS,
    )
    .await
    {
        Ok(c) => c,
        Err(e) => {
            tracing::error!("gaia authorization code failed: {e}");
            return json_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                serde_json::json!({"error": "server_error"}),
            );
        }
    };
    let sep = if params.redirect_uri.contains('?') {
        '&'
    } else {
        '?'
    };
    let mut location = format!(
        "{}{sep}code={}",
        params.redirect_uri,
        percent_encode(&code)
    );
    if !params.state.is_empty() {
        location.push_str("&state=");
        location.push_str(&percent_encode(&params.state));
    }
    let mut resp = Response::new(axum::body::Body::empty());
    *resp.status_mut() = StatusCode::FOUND;
    if let Ok(v) = HeaderValue::from_str(&location) {
        resp.headers_mut().insert(header::LOCATION, v);
    }
    resp
}

/// Exchange an authorization code or refresh token for a database-backed
/// access/refresh token pair.
pub async fn token(Extension(db): Extension<DatabaseConnection>, body: Bytes) -> Response {
    let form = parse_form(&body);
    let field = |k: &str| form.get(k).map(String::as_str).filter(|s| !s.is_empty());

    let result = match field("grant_type").unwrap_or("") {
        "authorization_code" => match field("code") {
            None => Err("invalid_request"),
            Some(code) => {
                match store::consume_code(&db, code, field("client_id"), field("redirect_uri"))
                    .await
                {
                    Ok(Some(rec)) => match store::get_gaia(&db, &rec.email).await {
                        Ok(Some(account)) => {
                            // Dice-issued codes carry no client binding; pick
                            // up the client_id Chromium sends on token requests.
                            let client_id = if rec.client_id.is_empty() {
                                field("client_id").unwrap_or("")
                            } else {
                                rec.client_id.as_str()
                            };
                            store::issue_tokens(&db, &account, client_id, &rec.scope)
                                .await
                                .map_err(|_| "server_error")
                        }
                        _ => Err("invalid_grant"),
                    },
                    _ => Err("invalid_grant"),
                }
            }
        },
        "refresh_token" => match field("refresh_token") {
            None => Err("invalid_request"),
            Some(rt) => match store::refresh_tokens(&db, rt, field("client_id")).await {
                Ok(Some(rec)) => Ok(rec),
                _ => Err("invalid_grant"),
            },
        },
        _ => Err("unsupported_grant_type"),
    };

    match result {
        Ok(rec) => json_response(
            StatusCode::OK,
            serde_json::json!({
                "access_token": rec.access_token,
                "refresh_token": rec.refresh_token,
                "expires_in": store::ACCESS_TOKEN_TTL_MS / 1000,
                "token_type": "Bearer",
                "scope": rec.scope,
            }),
        ),
        Err(error) => json_response(StatusCode::BAD_REQUEST, serde_json::json!({"error": error})),
    }
}

/// Read a bounded request body. `Request` consumes the body, so endpoints that
/// accept a token via query, bearer header, or form body read it themselves.
async fn take_body(req: Request) -> Bytes {
    axum::body::to_bytes(req.into_body(), 64 * 1024)
        .await
        .unwrap_or_default()
}

/// Validate an access token and return its bound account (Chromium calls this
/// right after exchanging the Dice authorization code).
pub async fn tokeninfo(Extension(db): Extension<DatabaseConnection>, req: Request) -> Response {
    let query = req.uri().query().map(str::to_string);
    let headers = req.headers().clone();
    let body = take_body(req).await;
    let Some(tok) = token_from_request(&headers, query.as_deref(), &body) else {
        return json_response(
            StatusCode::UNAUTHORIZED,
            serde_json::json!({"error": "invalid_token"}),
        );
    };
    match store::find_token(&db, &tok).await {
        Ok(Some(rec)) => {
            let expires_in = ((rec.expires_at - now_millis()) / 1000).max(0);
            json_response(
                StatusCode::OK,
                serde_json::json!({
                    "issued_to": rec.client_id,
                    "audience": rec.client_id,
                    "user_id": rec.gaia_id,
                    "scope": rec.scope,
                    "expires_in": expires_in,
                    "email": rec.email,
                    "verified_email": true,
                }),
            )
        }
        _ => json_response(
            StatusCode::UNAUTHORIZED,
            serde_json::json!({"error": "invalid_token"}),
        ),
    }
}

pub async fn userinfo(Extension(db): Extension<DatabaseConnection>, req: Request) -> Response {
    let query = req.uri().query().map(str::to_string);
    let headers = req.headers().clone();
    let body = take_body(req).await;
    let Some(tok) = token_from_request(&headers, query.as_deref(), &body) else {
        return json_response(
            StatusCode::UNAUTHORIZED,
            serde_json::json!({"error": "invalid_token"}),
        );
    };
    match store::find_token(&db, &tok).await {
        Ok(Some(rec)) => json_response(
            StatusCode::OK,
            serde_json::json!({
                "id": rec.gaia_id,
                "email": rec.email,
                "verified_email": true,
            }),
        ),
        _ => json_response(
            StatusCode::UNAUTHORIZED,
            serde_json::json!({"error": "invalid_token"}),
        ),
    }
}

/// Legacy Gaia `GetUserInfo`: accepts an OAuth token or a Gaia session cookie.
pub async fn get_user_info(Extension(db): Extension<DatabaseConnection>, req: Request) -> Response {
    let query = req.uri().query().map(str::to_string);
    let headers = req.headers().clone();
    let body = take_body(req).await;
    let account = if let Some(tok) = token_from_request(&headers, query.as_deref(), &body) {
        store::find_token(&db, &tok)
            .await
            .ok()
            .flatten()
            .map(|r| store::Account {
                email: r.email,
                gaia_id: r.gaia_id,
            })
    } else {
        session_account(&db, &headers).await
    };
    match account {
        Some(a) => json_response(
            StatusCode::OK,
            serde_json::json!({
                "email": a.email,
                "gaia_id": a.gaia_id,
                "is_saml": false,
            }),
        ),
        None => json_response(
            StatusCode::UNAUTHORIZED,
            serde_json::json!({"error": "invalid_token"}),
        ),
    }
}

/// OAuth2 token revocation (`--lso-url/o/oauth2/revoke`).
pub async fn revoke(Extension(db): Extension<DatabaseConnection>, req: Request) -> Response {
    let query = req.uri().query().map(str::to_string);
    let headers = req.headers().clone();
    let body = take_body(req).await;
    let form = parse_form(&body);
    let tok = token_from_request(&headers, query.as_deref(), &body)
        .or_else(|| form.get("token").cloned().filter(|s| !s.is_empty()));
    if let Some(tok) = tok
        && let Err(e) = store::revoke_token(&db, &tok).await
    {
        tracing::error!("gaia token revoke failed: {e}");
        return json_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            serde_json::json!({"error": "server_error"}),
        );
    }
    json_response(StatusCode::OK, serde_json::json!({}))
}
