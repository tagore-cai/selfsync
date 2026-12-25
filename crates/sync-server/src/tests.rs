//! End-to-end HTTP tests for the Gaia/Dice/OAuth flow, Bearer identity on
//! `/command`, and admin login + Gaia account management.

use axum::{
    body::Body,
    extract::Request,
    http::{HeaderMap, Method, StatusCode, header},
    response::Response,
};
use prost::Message;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, DatabaseConnection, EntityTrait, PaginatorTrait, QueryFilter,
    Set,
};
use std::convert::Infallible;
use tower::{Service, ServiceExt};

use crate::app_router;
use crate::gaia::{BearerPolicy, crypto, store};
use crate::proto::sync_pb;

async fn test_db() -> DatabaseConnection {
    let path = std::env::temp_dir().join(format!("selfsync-http-test-{}.db", uuid::Uuid::new_v4()));
    crate::db::connect(path.to_str().unwrap()).await.unwrap()
}

fn req(method: Method, uri: &str) -> Request {
    Request::builder()
        .method(method)
        .uri(uri)
        .header(header::HOST, "127.0.0.1:8080")
        .body(Body::empty())
        .unwrap()
}

fn form_req(uri: &str, pairs: &[(&str, &str)]) -> Request {
    let body = pairs
        .iter()
        .map(|(k, v)| format!("{}={}", k, urlencode(v)))
        .collect::<Vec<_>>()
        .join("&");
    Request::builder()
        .method(Method::POST)
        .uri(uri)
        .header(header::HOST, "127.0.0.1:8080")
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(body))
        .unwrap()
}

fn urlencode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

async fn call_bytes<S>(app: &S, request: Request) -> (StatusCode, HeaderMap, Vec<u8>)
where
    S: Service<Request, Response = Response, Error = Infallible> + Clone + Send + 'static,
    S::Future: Send,
{
    let resp = app.clone().oneshot(request).await.unwrap();
    let status = resp.status();
    let headers = resp.headers().clone();
    let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
        .await
        .unwrap()
        .to_vec();
    (status, headers, bytes)
}

async fn call<S>(app: &S, request: Request) -> (StatusCode, HeaderMap, String)
where
    S: Service<Request, Response = Response, Error = Infallible> + Clone + Send + 'static,
    S::Future: Send,
{
    let (status, headers, bytes) = call_bytes(app, request).await;
    (
        status,
        headers,
        String::from_utf8_lossy(&bytes).into_owned(),
    )
}

fn cookie_from(headers: &HeaderMap, name: &str) -> String {
    let raw = headers
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .find_map(|c| c.strip_prefix(&format!("{name}=")))
        .expect("cookie missing");
    format!("{name}={}", raw.split(';').next().unwrap())
}

#[tokio::test]
async fn full_dice_and_oauth_lifecycle() {
    let db = test_db().await;
    store::upsert_gaia(&db, "alice@example.com", "pw")
        .await
        .unwrap();
    let app = app_router(db.clone(), BearerPolicy::default());
    let gaia_id = crypto::gaia_id_for_email("alice@example.com");

    // No session -> login form.
    let (status, _, body) = call(&app, req(Method::GET, "/signin/chrome/sync")).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("selfsync 登录"));

    // Wrong password -> rejected.
    let (status, _, body) = call(
        &app,
        form_req(
            "/signin/submit",
            &[
                ("email", "alice@example.com"),
                ("password", "bad"),
                ("next", "/signin/chrome/sync"),
            ],
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("邮箱或密码错误"));

    // Correct password -> session cookie + redirect.
    let (status, headers, _) = call(
        &app,
        form_req(
            "/signin/submit",
            &[
                ("email", "alice@example.com"),
                ("password", "pw"),
                ("next", "/signin/chrome/sync"),
            ],
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FOUND);
    let session = cookie_from(&headers, crypto::gaia_cookie());

    // Dice SIGNIN -> consistency header with real single-use code.
    let mut r = req(Method::GET, "/signin/chrome/sync");
    r.headers_mut()
        .insert(header::COOKIE, session.parse().unwrap());
    let (status, headers, _) = call(&app, r).await;
    assert_eq!(status, StatusCode::FOUND);
    let dice = headers
        .get("x-chrome-id-consistency-response")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    assert!(dice.contains("action=SIGNIN"));
    assert!(dice.contains(&format!("id={gaia_id}")));
    assert!(dice.contains("email=alice@example.com"));
    let code = dice
        .split(',')
        .find_map(|p| p.strip_prefix("authorization_code="))
        .unwrap();
    assert!(!code.is_empty());

    // Dice ENABLE_SYNC.
    let mut r = req(Method::GET, "/enable_sync");
    r.headers_mut()
        .insert(header::COOKIE, session.parse().unwrap());
    let (status, headers, _) = call(&app, r).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        headers
            .get("x-chrome-id-consistency-response")
            .unwrap()
            .to_str()
            .unwrap()
            .contains("action=ENABLE_SYNC")
    );

    // Exchange code -> access + refresh tokens; the Dice code carries no
    // client binding, so the token picks up client_id from the request.
    let (status, _, body) = call(
        &app,
        form_req(
            "/oauth2/v4/token",
            &[
                ("grant_type", "authorization_code"),
                ("code", code),
                ("client_id", "test-client"),
            ],
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let json: serde_json::Value = serde_json::from_str(&body).unwrap();
    let access = json["access_token"].as_str().unwrap().to_string();
    let refresh = json["refresh_token"].as_str().unwrap().to_string();
    assert_eq!(json["expires_in"], 3600);

    // Code is single-use.
    let (status, _, _) = call(
        &app,
        form_req(
            "/oauth2/v4/token",
            &[
                ("grant_type", "authorization_code"),
                ("code", code),
                ("client_id", "test-client"),
            ],
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // Tokeninfo, userinfo, GetUserInfo all resolve the real account.
    let (status, _, body) = call(
        &app,
        form_req("/oauth2/v2/tokeninfo", &[("access_token", &access)]),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let info: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(info["email"], "alice@example.com");
    assert_eq!(info["user_id"], gaia_id);
    assert_eq!(info["issued_to"], "test-client");
    assert_eq!(info["audience"], "test-client");

    let (status, _, body) = call(
        &app,
        req(
            Method::GET,
            &format!("/oauth2/v1/userinfo?access_token={access}"),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let info: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(info["email"], "alice@example.com");
    assert_eq!(info["id"], gaia_id);

    let mut r = req(Method::GET, "/GetUserInfo");
    r.headers_mut().insert(
        header::AUTHORIZATION,
        format!("Bearer {access}").parse().unwrap(),
    );
    let (status, _, body) = call(&app, r).await;
    assert_eq!(status, StatusCode::OK);
    let info: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(info["email"], "alice@example.com");
    assert_eq!(info["gaia_id"], gaia_id);

    // Refresh rotates the token; old token becomes invalid.
    let (status, _, body) = call(
        &app,
        form_req(
            "/oauth2/v4/token",
            &[
                ("grant_type", "refresh_token"),
                ("refresh_token", &refresh),
                ("client_id", "test-client"),
            ],
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let rotated: serde_json::Value = serde_json::from_str(&body).unwrap();
    let new_access = rotated["access_token"].as_str().unwrap().to_string();
    assert_ne!(new_access, access);
    let (status, _, _) = call(
        &app,
        form_req("/oauth2/v2/tokeninfo", &[("access_token", &access)]),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // Revoke invalidates the current token.
    let (status, _, _) = call(
        &app,
        form_req("/o/oauth2/revoke", &[("token", &new_access)]),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _, _) = call(
        &app,
        form_req("/oauth2/v2/tokeninfo", &[("access_token", &new_access)]),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn oauth_authorize_endpoint_and_redirect_safety() {
    let db = test_db().await;
    store::upsert_gaia(&db, "alice@example.com", "pw")
        .await
        .unwrap();
    let app = app_router(db, BearerPolicy::default());

    let (status, headers, _) = call(
        &app,
        form_req(
            "/signin/submit",
            &[("email", "alice@example.com"), ("password", "pw")],
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FOUND);
    let session = cookie_from(&headers, crypto::gaia_cookie());

    let mut r = req(
        Method::GET,
        "/o/oauth2/auth?client_id=cid&redirect_uri=%2Fcb&response_type=code&state=xyz",
    );
    r.headers_mut()
        .insert(header::COOKIE, session.parse().unwrap());
    let (status, headers, _) = call(&app, r).await;
    assert_eq!(status, StatusCode::FOUND);
    let loc = headers.get(header::LOCATION).unwrap().to_str().unwrap();
    assert!(loc.starts_with("/cb?code="));
    assert!(loc.ends_with("&state=xyz"));
    let code = loc
        .split("code=")
        .nth(1)
        .unwrap()
        .split('&')
        .next()
        .unwrap();

    // Wrong client_id is refused; correct one succeeds.
    let (status, _, _) = call(
        &app,
        form_req(
            "/oauth2/v4/token",
            &[
                ("grant_type", "authorization_code"),
                ("code", code),
                ("client_id", "other"),
                ("redirect_uri", "/cb"),
            ],
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _, _) = call(
        &app,
        form_req(
            "/oauth2/v4/token",
            &[
                ("grant_type", "authorization_code"),
                ("code", code),
                ("client_id", "cid"),
                ("redirect_uri", "/cb"),
            ],
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let mut r = req(
        Method::GET,
        "/o/oauth2/auth?client_id=cid&redirect_uri=https%3A%2F%2Fevil.example%2Fcb",
    );
    r.headers_mut()
        .insert(header::COOKIE, session.parse().unwrap());
    let (status, _, _) = call(&app, r).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn command_bearer_mixed_and_strict_modes() {
    let db = test_db().await;
    store::upsert_gaia(&db, "alice@example.com", "pw")
        .await
        .unwrap();
    let account = store::get_gaia(&db, "alice@example.com")
        .await
        .unwrap()
        .unwrap();
    let tokens = store::issue_tokens(&db, &account, "cid", crate::gaia::SYNC_SCOPE)
        .await
        .unwrap();

    let msg = sync_pb::ClientToServerMessage {
        message_contents: sync_pb::client_to_server_message::Contents::GetUpdates as i32,
        share: "alice@example.com".into(),
        ..Default::default()
    }
    .encode_to_vec();

    // Mixed mode: local token authenticates as its bound account.
    let app = app_router(db.clone(), BearerPolicy::default());
    let mut r = Request::builder()
        .method(Method::POST)
        .uri("/command")
        .body(Body::from(msg.clone()))
        .unwrap();
    r.headers_mut().insert(
        header::AUTHORIZATION,
        format!("Bearer {}", tokens.access_token).parse().unwrap(),
    );
    let (status, _, _) = call(&app, r).await;
    assert_eq!(status, StatusCode::OK);

    // A conflicting `share` with a local token is refused.
    let spoof = sync_pb::ClientToServerMessage {
        message_contents: sync_pb::client_to_server_message::Contents::GetUpdates as i32,
        share: "bob@example.com".into(),
        ..Default::default()
    }
    .encode_to_vec();
    let mut r = Request::builder()
        .method(Method::POST)
        .uri("/command")
        .body(Body::from(spoof))
        .unwrap();
    r.headers_mut().insert(
        header::AUTHORIZATION,
        format!("Bearer {}", tokens.access_token).parse().unwrap(),
    );
    let (status, _, _) = call(&app, r).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let users = crate::db::entity::user::Entity::find()
        .all(&db)
        .await
        .unwrap();
    assert_eq!(users.len(), 1);
    assert_eq!(users[0].email, "alice@example.com");

    // Mixed mode: legacy client without local token falls back to `share`.
    let msg2 = sync_pb::ClientToServerMessage {
        message_contents: sync_pb::client_to_server_message::Contents::GetUpdates as i32,
        share: "charlie@example.com".into(),
        ..Default::default()
    }
    .encode_to_vec();
    let (status, _, _) = call(
        &app,
        Request::builder()
            .method(Method::POST)
            .uri("/command")
            .body(Body::from(msg2.clone()))
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        crate::db::entity::user::Entity::find()
            .all(&db)
            .await
            .unwrap()
            .len(),
        2
    );

    // Strict mode: unauthenticated request gets 401.
    let strict = app_router(
        db.clone(),
        BearerPolicy {
            require_token: true,
        },
    );
    let (status, _, _) = call(
        &strict,
        Request::builder()
            .method(Method::POST)
            .uri("/command")
            .body(Body::from(msg2))
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn admin_login_and_gaia_account_management() {
    let db = test_db().await;
    let app = crate::admin::router(
        db.clone(),
        crate::admin::AdminConfig {
            addr: "127.0.0.1:8081".into(),
            loopback: true,
        },
    );

    // Protected page redirects to login.
    let (status, headers, _) = call(&app, req(Method::GET, "/")).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(
        headers.get(header::LOCATION).unwrap().to_str().unwrap(),
        "/admin/login?next=/"
    );

    // First-run bootstrap.
    let (status, _, body) = call(&app, req(Method::GET, "/admin/login")).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("创建第一个管理员"));

    let (status, headers, _) = call(
        &app,
        form_req(
            "/admin/login",
            &[("email", "admin@example.com"), ("password", "secret")],
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FOUND);
    let admin_session = cookie_from(&headers, crypto::admin_cookie());

    let mut r = req(Method::GET, "/");
    r.headers_mut()
        .insert(header::COOKIE, admin_session.parse().unwrap());
    let (status, _, _) = call(&app, r).await;
    assert_eq!(status, StatusCode::OK);

    let mut r = form_req(
        "/accounts/add",
        &[("email", "alice@example.com"), ("password", "pw")],
    );
    r.headers_mut()
        .insert(header::COOKIE, admin_session.parse().unwrap());
    r.headers_mut()
        .insert("sec-fetch-site", "same-origin".parse().unwrap());
    let (status, _, _) = call(&app, r).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert!(
        store::authenticate_gaia(&db, "alice@example.com", "pw")
            .await
            .unwrap()
            .is_some()
    );

    let mut r = req(Method::GET, "/accounts");
    r.headers_mut()
        .insert(header::COOKIE, admin_session.parse().unwrap());
    let (status, _, body) = call(&app, r).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("alice@example.com"));

    // Cross-site POST refused.
    let mut r = form_req("/accounts/delete", &[("email", "alice@example.com")]);
    r.headers_mut()
        .insert(header::COOKIE, admin_session.parse().unwrap());
    r.headers_mut()
        .insert("sec-fetch-site", "cross-site".parse().unwrap());
    let (status, _, _) = call(&app, r).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn event_endpoint_accepts_sync_disabled() {
    let db = test_db().await;
    let app = app_router(db, BearerPolicy::default());

    let event = sync_pb::EventRequest {
        sync_disabled: Some(sync_pb::SyncDisabledEvent {
            cache_guid: Some("dev-a".into()),
            store_birthday: Some("ProductionEnvironmentDefinition".into()),
        }),
    }
    .encode_to_vec();
    let (status, headers, body) = call_bytes(
        &app,
        Request::builder()
            .method(Method::POST)
            .uri("/event")
            .body(Body::from(event))
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers.get(header::CONTENT_TYPE).unwrap().to_str().unwrap(),
        "application/x-protobuf"
    );
    assert!(sync_pb::EventResponse::decode(body.as_slice()).is_ok());

    // Malformed protobuf is rejected.
    let (status, _, _) = call_bytes(
        &app,
        Request::builder()
            .method(Method::POST)
            .uri("/event")
            .body(Body::from(vec![0xff, 0xff, 0xff]))
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn clear_server_data_resets_sync_profile() {
    use crate::db::entity::{sync_entity, user};

    let db = test_db().await;
    store::upsert_gaia(&db, "alice@example.com", "pw")
        .await
        .unwrap();
    let app = app_router(db.clone(), BearerPolicy::default());

    // First request creates the profile and seeds permanent entities.
    let get_updates = sync_pb::ClientToServerMessage {
        message_contents: sync_pb::client_to_server_message::Contents::GetUpdates as i32,
        share: "alice@example.com".into(),
        ..Default::default()
    }
    .encode_to_vec();
    let (status, _, body) = call_bytes(
        &app,
        Request::builder()
            .method(Method::POST)
            .uri("/command")
            .body(Body::from(get_updates))
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let resp = sync_pb::ClientToServerResponse::decode(body.as_slice()).unwrap();
    assert_eq!(
        resp.error_code,
        Some(sync_pb::sync_enums::ErrorType::Success as i32)
    );
    let old_birthday = resp.store_birthday.unwrap();

    let profile = user::Entity::find().one(&db).await.unwrap().unwrap();
    async fn entity_count(db: &DatabaseConnection, user_id: i32) -> u64 {
        sync_entity::Entity::find()
            .filter(sync_entity::Column::UserId.eq(user_id))
            .count(db)
            .await
            .unwrap()
    }
    assert_eq!(entity_count(&db, profile.id).await, 5);

    // A user-created entity that must disappear on clear.
    sync_entity::ActiveModel {
        user_id: Set(profile.id),
        id_string: Set("custom-entity".into()),
        parent_id_string: Set(None),
        data_type_id: Set(1234),
        version: Set(99),
        name: Set(Some("extra".into())),
        folder: Set(false),
        deleted: Set(false),
        ..Default::default()
    }
    .insert(&db)
    .await
    .unwrap();

    // Clear succeeds even when the client's cached birthday is stale.
    let clear = sync_pb::ClientToServerMessage {
        message_contents: sync_pb::client_to_server_message::Contents::ClearServerData as i32,
        share: "alice@example.com".into(),
        store_birthday: Some(old_birthday.clone()),
        ..Default::default()
    }
    .encode_to_vec();
    let (status, _, body) = call_bytes(
        &app,
        Request::builder()
            .method(Method::POST)
            .uri("/command")
            .body(Body::from(clear))
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let resp = sync_pb::ClientToServerResponse::decode(body.as_slice()).unwrap();
    assert_eq!(
        resp.error_code,
        Some(sync_pb::sync_enums::ErrorType::Success as i32)
    );
    assert!(resp.clear_server_data.is_some());
    let new_birthday = resp.store_birthday.unwrap();
    assert_ne!(new_birthday, old_birthday);

    let profile = user::Entity::find_by_id(profile.id)
        .one(&db)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(profile.store_birthday, new_birthday);
    assert_eq!(profile.next_version, 6);
    let entities = sync_entity::Entity::find()
        .filter(sync_entity::Column::UserId.eq(profile.id))
        .all(&db)
        .await
        .unwrap();
    assert_eq!(entities.len(), 5);
    assert!(entities.iter().all(|e| e.id_string != "custom-entity"));
    assert!(entities.iter().any(|e| e.data_type_id == 47745));

    // A normal request with the stale birthday now gets NOT_MY_BIRTHDAY.
    let stale = sync_pb::ClientToServerMessage {
        message_contents: sync_pb::client_to_server_message::Contents::GetUpdates as i32,
        share: "alice@example.com".into(),
        store_birthday: Some(old_birthday),
        ..Default::default()
    }
    .encode_to_vec();
    let (status, _, body) = call_bytes(
        &app,
        Request::builder()
            .method(Method::POST)
            .uri("/command")
            .body(Body::from(stale))
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let resp = sync_pb::ClientToServerResponse::decode(body.as_slice()).unwrap();
    assert_eq!(
        resp.error_code,
        Some(sync_pb::sync_enums::ErrorType::NotMyBirthday as i32)
    );
    assert_eq!(resp.store_birthday.as_deref(), Some(new_birthday.as_str()));
}

#[tokio::test]
async fn admin_clears_and_deletes_user_data() {
    use crate::db::entity::{device, oauth_code, oauth_token, sync_entity, user};

    let db = test_db().await;
    let sync_app = app_router(db.clone(), BearerPolicy::default());
    for (email, guid) in [
        ("alice@example.com", "dev-alice"),
        ("bob@example.com", "dev-bob"),
    ] {
        let msg = sync_pb::ClientToServerMessage {
            message_contents: sync_pb::client_to_server_message::Contents::GetUpdates as i32,
            share: email.into(),
            ..Default::default()
        }
        .encode_to_vec();
        let (status, _, _) = call_bytes(
            &sync_app,
            Request::builder()
                .method(Method::POST)
                .uri(format!("/command?client_id={guid}"))
                .body(Body::from(msg))
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
    }

    // Gaia identity + OAuth credentials for alice.
    store::upsert_gaia(&db, "alice@example.com", "pw")
        .await
        .unwrap();
    let account = store::get_gaia(&db, "alice@example.com")
        .await
        .unwrap()
        .unwrap();
    store::issue_tokens(&db, &account, "cid", crate::gaia::SYNC_SCOPE)
        .await
        .unwrap();
    store::create_code(
        &db,
        &account,
        "cid",
        "/cb",
        crate::gaia::SYNC_SCOPE,
        store::CODE_TTL_MS,
    )
    .await
    .unwrap();

    let app = crate::admin::router(
        db.clone(),
        crate::admin::AdminConfig {
            addr: "127.0.0.1:8081".into(),
            loopback: true,
        },
    );
    let (status, headers, _) = call(
        &app,
        form_req(
            "/admin/login",
            &[("email", "admin@example.com"), ("password", "secret")],
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FOUND);
    let session = cookie_from(&headers, crypto::admin_cookie());
    let authed = |mut r: Request| {
        r.headers_mut()
            .insert(header::COOKIE, session.parse().unwrap());
        r.headers_mut()
            .insert("sec-fetch-site", "same-origin".parse().unwrap());
        r
    };

    let bob = user::Entity::find()
        .filter(user::Column::Email.eq("bob@example.com"))
        .one(&db)
        .await
        .unwrap()
        .unwrap();
    sync_entity::ActiveModel {
        user_id: Set(bob.id),
        id_string: Set("bob-extra".into()),
        parent_id_string: Set(None),
        data_type_id: Set(1234),
        version: Set(99),
        name: Set(Some("extra".into())),
        folder: Set(false),
        deleted: Set(false),
        ..Default::default()
    }
    .insert(&db)
    .await
    .unwrap();

    // Clear bob's data: profile stays, entities are re-seeded, birthday changes.
    let (status, headers, _) = call(
        &app,
        authed(form_req(&format!("/users/{}/clear", bob.id), &[])),
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert!(headers
        .get(header::LOCATION)
        .unwrap()
        .to_str()
        .unwrap()
        .contains("done=user-cleared"));
    let bob_after = user::Entity::find_by_id(bob.id)
        .one(&db)
        .await
        .unwrap()
        .unwrap();
    assert_ne!(bob_after.store_birthday, bob.store_birthday);
    let bob_entities = sync_entity::Entity::find()
        .filter(sync_entity::Column::UserId.eq(bob.id))
        .all(&db)
        .await
        .unwrap();
    assert_eq!(bob_entities.len(), 5);
    assert!(bob_entities.iter().all(|e| e.id_string != "bob-extra"));

    // Delete bob's profile entirely, including its device row.
    let (status, _, _) =
        call(&app, authed(form_req(&format!("/users/{}/delete", bob.id), &[]))).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert!(user::Entity::find_by_id(bob.id).one(&db).await.unwrap().is_none());
    assert!(
        sync_entity::Entity::find()
            .filter(sync_entity::Column::UserId.eq(bob.id))
            .all(&db)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        device::Entity::find()
            .filter(device::Column::Email.eq("bob@example.com"))
            .all(&db)
            .await
            .unwrap()
            .is_empty()
    );

    // Deleting the Gaia account cascades to tokens, codes, profile, entities and devices.
    let (status, headers, _) = call(
        &app,
        authed(form_req(
            "/accounts/delete",
            &[("email", "alice@example.com")],
        )),
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(
        headers.get(header::LOCATION).unwrap().to_str().unwrap(),
        "/accounts"
    );
    assert!(store::get_gaia(&db, "alice@example.com").await.unwrap().is_none());
    assert!(oauth_token::Entity::find().all(&db).await.unwrap().is_empty());
    assert!(oauth_code::Entity::find().all(&db).await.unwrap().is_empty());
    assert!(
        user::Entity::find()
            .filter(user::Column::Email.eq("alice@example.com"))
            .all(&db)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        device::Entity::find()
            .filter(device::Column::Email.eq("alice@example.com"))
            .all(&db)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(sync_entity::Entity::find().all(&db).await.unwrap().is_empty());
}
