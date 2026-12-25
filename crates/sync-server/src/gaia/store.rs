//! SQLite storage for Gaia accounts, admins, and OAuth2 credentials.

use sea_orm::{
    ActiveModelTrait, ColumnTrait, ConnectionTrait, DatabaseConnection, EntityTrait, QueryFilter,
    Set,
    sea_query::{Expr, OnConflict},
};

use crate::db::entity::{gaia_account, gaia_admin, oauth_code, oauth_token};
use crate::gaia::crypto::{gaia_id_for_email, hash_password, random_token, verify_password};
use crate::util::now_millis;

/// Access tokens live for 1 hour; Chromium refreshes them via grant_type=refresh_token.
pub const ACCESS_TOKEN_TTL_MS: i64 = 60 * 60 * 1000;
/// Authorization codes are short-lived and single-use.
pub const CODE_TTL_MS: i64 = 5 * 60 * 1000;
/// Idle refresh-token lifetime (rotated on every refresh).
pub const REFRESH_TOKEN_TTL_MS: i64 = 30 * 24 * 60 * 60 * 1000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Account {
    pub email: String,
    pub gaia_id: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CodeRecord {
    pub email: String,
    pub client_id: String,
    pub scope: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TokenRecord {
    pub access_token: String,
    pub refresh_token: String,
    pub email: String,
    pub gaia_id: String,
    pub client_id: String,
    pub scope: String,
    pub expires_at: i64,
}

// ---------------------------------------------------------------- admins

pub async fn count_admins(db: &DatabaseConnection) -> Result<u64, sea_orm::DbErr> {
    use sea_orm::PaginatorTrait;
    gaia_admin::Entity::find().count(db).await
}

pub async fn authenticate_admin(
    db: &DatabaseConnection,
    email: &str,
    password: &str,
) -> Result<bool, sea_orm::DbErr> {
    let Some(row) = gaia_admin::Entity::find_by_id(email).one(db).await? else {
        // Avoid a timing oracle for unknown accounts.
        let _ = hash_password(password);
        return Ok(false);
    };
    Ok(verify_password(password, &row.password_hash))
}

pub async fn upsert_admin(
    db: &DatabaseConnection,
    email: &str,
    password: &str,
) -> anyhow::Result<()> {
    if password.is_empty() {
        gaia_admin::Entity::insert(gaia_admin::ActiveModel {
            email: Set(email.to_string()),
            password_hash: Set(String::new()),
            created_at: Set(now_millis()),
        })
        .on_conflict(
            OnConflict::column(gaia_admin::Column::Email)
                .do_nothing()
                .to_owned(),
        )
        .exec_without_returning(db)
        .await?;
    } else {
        let hash = hash_password(password).map_err(anyhow::Error::msg)?;
        gaia_admin::Entity::insert(gaia_admin::ActiveModel {
            email: Set(email.to_string()),
            password_hash: Set(hash),
            created_at: Set(now_millis()),
        })
        .on_conflict(
            OnConflict::column(gaia_admin::Column::Email)
                .update_column(gaia_admin::Column::PasswordHash)
                .to_owned(),
        )
        .exec_without_returning(db)
        .await?;
    }
    Ok(())
}

// ---------------------------------------------------------------- Gaia accounts

pub async fn get_gaia(
    db: &DatabaseConnection,
    email: &str,
) -> Result<Option<Account>, sea_orm::DbErr> {
    Ok(gaia_account::Entity::find_by_id(email)
        .one(db)
        .await?
        .map(|r| Account {
            email: r.email,
            gaia_id: r.gaia_id,
        }))
}

pub async fn list_gaia(db: &DatabaseConnection) -> Result<Vec<Account>, sea_orm::DbErr> {
    Ok(gaia_account::Entity::find()
        .all(db)
        .await?
        .into_iter()
        .map(|r| Account {
            email: r.email,
            gaia_id: r.gaia_id,
        })
        .collect())
}

pub async fn authenticate_gaia(
    db: &DatabaseConnection,
    email: &str,
    password: &str,
) -> Result<Option<Account>, sea_orm::DbErr> {
    let Some(row) = gaia_account::Entity::find_by_id(email).one(db).await? else {
        let _ = hash_password(password);
        return Ok(None);
    };
    if !verify_password(password, &row.password_hash) {
        return Ok(None);
    }
    Ok(Some(Account {
        email: row.email,
        gaia_id: row.gaia_id,
    }))
}

/// Empty password creates the account without overwriting an existing one;
/// a non-empty password inserts or updates the password hash.
pub async fn upsert_gaia(
    db: &DatabaseConnection,
    email: &str,
    password: &str,
) -> anyhow::Result<()> {
    let gaia_id = gaia_id_for_email(email);
    let hash = if password.is_empty() {
        String::new()
    } else {
        hash_password(password).map_err(anyhow::Error::msg)?
    };
    gaia_account::Entity::insert(gaia_account::ActiveModel {
        email: Set(email.to_string()),
        password_hash: Set(hash.clone()),
        gaia_id: Set(gaia_id),
        created_at: Set(now_millis()),
    })
    .on_conflict(
        OnConflict::column(gaia_account::Column::Email)
            .do_nothing()
            .to_owned(),
    )
    .exec_without_returning(db)
    .await?;
    if !password.is_empty() {
        // Update the existing password hash without touching gaia_id.
        gaia_account::Entity::update_many()
            .col_expr(gaia_account::Column::PasswordHash, Expr::value(hash))
            .filter(gaia_account::Column::Email.eq(email))
            .exec(db)
            .await?;
    }
    Ok(())
}

/// Delete a Gaia account together with its OAuth tokens and codes inside an
/// existing transaction.
pub(crate) async fn delete_gaia_in<C: ConnectionTrait>(
    db: &C,
    email: &str,
) -> Result<(), sea_orm::DbErr> {
    oauth_token::Entity::delete_many()
        .filter(oauth_token::Column::Email.eq(email))
        .exec(db)
        .await?;
    oauth_code::Entity::delete_many()
        .filter(oauth_code::Column::Email.eq(email))
        .exec(db)
        .await?;
    gaia_account::Entity::delete_by_id(email).exec(db).await?;
    Ok(())
}

// ---------------------------------------------------------------- OAuth2 codes

pub async fn create_code(
    db: &DatabaseConnection,
    account: &Account,
    client_id: &str,
    redirect_uri: &str,
    scope: &str,
    ttl_ms: i64,
) -> Result<String, sea_orm::DbErr> {
    let now = now_millis();
    purge_expired(db, now).await?;
    let code = random_token();
    oauth_code::ActiveModel {
        code: Set(code.clone()),
        email: Set(account.email.clone()),
        gaia_id: Set(account.gaia_id.clone()),
        client_id: Set(client_id.to_string()),
        redirect_uri: Set(redirect_uri.to_string()),
        scope: Set(scope.to_string()),
        expires_at: Set(now + ttl_ms),
        used: Set(0),
        created_at: Set(now),
    }
    .insert(db)
    .await?;
    Ok(code)
}

/// Atomically mark an unexpired, unused code as used and return its record.
/// Dice-issued codes have an empty `client_id` and skip client/redirect checks
/// (Chromium exchanges them without OAuth client parameters).
pub async fn consume_code(
    db: &DatabaseConnection,
    code: &str,
    client_id: Option<&str>,
    redirect_uri: Option<&str>,
) -> Result<Option<CodeRecord>, sea_orm::DbErr> {
    let Some(row) = oauth_code::Entity::find_by_id(code).one(db).await? else {
        return Ok(None);
    };
    if row.used != 0 || row.expires_at <= now_millis() {
        return Ok(None);
    }
    // A bound code requires the matching request parameters; omitting them
    // must not skip the check.
    if !row.client_id.is_empty() && client_id != Some(row.client_id.as_str()) {
        return Ok(None);
    }
    if !row.redirect_uri.is_empty() && redirect_uri != Some(row.redirect_uri.as_str()) {
        return Ok(None);
    }
    let res = oauth_code::Entity::update_many()
        .col_expr(oauth_code::Column::Used, Expr::value(1))
        .filter(oauth_code::Column::Code.eq(code))
        .filter(oauth_code::Column::Used.eq(0))
        .exec(db)
        .await?;
    if res.rows_affected != 1 {
        return Ok(None);
    }
    Ok(Some(CodeRecord {
        email: row.email,
        client_id: row.client_id,
        scope: row.scope,
    }))
}

// ---------------------------------------------------------------- OAuth2 tokens

pub async fn issue_tokens(
    db: &DatabaseConnection,
    account: &Account,
    client_id: &str,
    scope: &str,
) -> Result<TokenRecord, sea_orm::DbErr> {
    let now = now_millis();
    let rec = TokenRecord {
        access_token: random_token(),
        refresh_token: random_token(),
        email: account.email.clone(),
        gaia_id: account.gaia_id.clone(),
        client_id: client_id.to_string(),
        scope: scope.to_string(),
        expires_at: now + ACCESS_TOKEN_TTL_MS,
    };
    oauth_token::ActiveModel {
        access_token: Set(rec.access_token.clone()),
        refresh_token: Set(rec.refresh_token.clone()),
        email: Set(rec.email.clone()),
        gaia_id: Set(rec.gaia_id.clone()),
        client_id: Set(rec.client_id.clone()),
        scope: Set(rec.scope.clone()),
        expires_at: Set(rec.expires_at),
        created_at: Set(now),
    }
    .insert(db)
    .await?;
    Ok(rec)
}

pub async fn find_token(
    db: &DatabaseConnection,
    access_token: &str,
) -> Result<Option<TokenRecord>, sea_orm::DbErr> {
    Ok(oauth_token::Entity::find_by_id(access_token)
        .one(db)
        .await?
        .filter(|r| r.expires_at > now_millis())
        .map(|r| TokenRecord {
            access_token: r.access_token,
            refresh_token: r.refresh_token,
            email: r.email,
            gaia_id: r.gaia_id,
            client_id: r.client_id,
            scope: r.scope,
            expires_at: r.expires_at,
        }))
}

/// Resolve a Bearer access token to its Gaia account. Used by `/command` as
/// an authoritative identity check when the token was issued by this server.
pub async fn authenticate_bearer(
    db: &DatabaseConnection,
    token: &str,
) -> Result<Option<Account>, sea_orm::DbErr> {
    let Some(rec) = find_token(db, token).await? else {
        return Ok(None);
    };
    // The account may have been deleted since the token was issued.
    get_gaia(db, &rec.email).await
}

/// Rotate a refresh token: validates expiry and client binding, deletes the
/// old token pair, and issues a fresh one.
pub async fn refresh_tokens(
    db: &DatabaseConnection,
    refresh_token: &str,
    client_id: Option<&str>,
) -> Result<Option<TokenRecord>, sea_orm::DbErr> {
    let row = oauth_token::Entity::find()
        .filter(oauth_token::Column::RefreshToken.eq(refresh_token))
        .one(db)
        .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let now = now_millis();
    if row.created_at + REFRESH_TOKEN_TTL_MS <= now {
        return Ok(None);
    }
    if !row.client_id.is_empty() && client_id != Some(row.client_id.as_str()) {
        return Ok(None);
    }
    let Some(account) = get_gaia(db, &row.email).await? else {
        return Ok(None);
    };
    oauth_token::Entity::delete_by_id(row.access_token)
        .exec(db)
        .await?;
    Ok(Some(
        issue_tokens(db, &account, &row.client_id, &row.scope).await?,
    ))
}

pub async fn revoke_token(db: &DatabaseConnection, token: &str) -> Result<(), sea_orm::DbErr> {
    oauth_token::Entity::delete_many()
        .filter(
            oauth_token::Column::AccessToken
                .eq(token)
                .or(oauth_token::Column::RefreshToken.eq(token)),
        )
        .exec(db)
        .await?;
    Ok(())
}

async fn purge_expired(db: &DatabaseConnection, now: i64) -> Result<(), sea_orm::DbErr> {
    let cutoff = now - REFRESH_TOKEN_TTL_MS;
    oauth_code::Entity::delete_many()
        .filter(oauth_code::Column::ExpiresAt.lt(cutoff))
        .exec(db)
        .await?;
    oauth_token::Entity::delete_many()
        .filter(oauth_token::Column::ExpiresAt.lt(cutoff))
        .exec(db)
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::TransactionTrait;

    async fn test_db() -> DatabaseConnection {
        let path =
            std::env::temp_dir().join(format!("selfsync-gaia-test-{}.db", uuid::Uuid::new_v4()));
        crate::db::connect(path.to_str().unwrap()).await.unwrap()
    }

    #[tokio::test]
    async fn account_crud_and_auth() {
        let db = test_db().await;
        assert_eq!(count_admins(&db).await.unwrap(), 0);
        assert!(
            !authenticate_admin(&db, "admin@example.com", "p")
                .await
                .unwrap()
        );

        upsert_gaia(&db, "alice@example.com", "secret")
            .await
            .unwrap();
        let account = authenticate_gaia(&db, "alice@example.com", "secret")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(account.gaia_id, gaia_id_for_email("alice@example.com"));
        assert_eq!(
            authenticate_gaia(&db, "alice@example.com", "wrong")
                .await
                .unwrap(),
            None
        );

        // Empty password must not overwrite an existing one.
        upsert_gaia(&db, "alice@example.com", "").await.unwrap();
        assert!(
            authenticate_gaia(&db, "alice@example.com", "secret")
                .await
                .unwrap()
                .is_some()
        );

        // New password updates the hash.
        upsert_gaia(&db, "alice@example.com", "new-secret")
            .await
            .unwrap();
        assert!(
            authenticate_gaia(&db, "alice@example.com", "new-secret")
                .await
                .unwrap()
                .is_some()
        );
        assert_eq!(list_gaia(&db).await.unwrap().len(), 1);

        let code = create_code(&db, &account, "cid", "/cb", "sync", CODE_TTL_MS)
            .await
            .unwrap();
        let tokens = issue_tokens(&db, &account, "cid", "sync").await.unwrap();
        let txn = db.begin().await.unwrap();
        delete_gaia_in(&txn, "alice@example.com").await.unwrap();
        txn.commit().await.unwrap();
        assert_eq!(get_gaia(&db, "alice@example.com").await.unwrap(), None);
        assert!(
            oauth_token::Entity::find()
                .all(&db)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            oauth_code::Entity::find()
                .all(&db)
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            authenticate_bearer(&db, &tokens.access_token)
                .await
                .unwrap(),
            None
        );
        assert!(
            consume_code(&db, &code, Some("cid"), Some("/cb"))
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn oauth_code_and_token_lifecycle() {
        let db = test_db().await;
        upsert_gaia(&db, "alice@example.com", "pw").await.unwrap();
        let account = get_gaia(&db, "alice@example.com").await.unwrap().unwrap();

        let code = create_code(&db, &account, "cid", "/cb", "sync", CODE_TTL_MS)
            .await
            .unwrap();
        // Wrong client or redirect refused, code remains usable.
        assert!(
            consume_code(&db, &code, Some("other"), None)
                .await
                .unwrap()
                .is_none()
        );
        // Omitting bound parameters must not skip the check.
        assert!(
            consume_code(&db, &code, None, None)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            consume_code(&db, &code, Some("cid"), Some("/other"))
                .await
                .unwrap()
                .is_none()
        );
        let rec = consume_code(&db, &code, Some("cid"), Some("/cb"))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(rec.email, account.email);
        // Single-use.
        assert!(
            consume_code(&db, &code, None, None)
                .await
                .unwrap()
                .is_none()
        );

        let tokens = issue_tokens(&db, &account, "cid", "sync").await.unwrap();
        assert_eq!(
            authenticate_bearer(&db, &tokens.access_token)
                .await
                .unwrap()
                .unwrap()
                .email,
            account.email
        );
        let refreshed = refresh_tokens(&db, &tokens.refresh_token, Some("cid"))
            .await
            .unwrap()
            .unwrap();
        assert_ne!(refreshed.access_token, tokens.access_token);
        assert_eq!(
            authenticate_bearer(&db, &tokens.access_token)
                .await
                .unwrap(),
            None
        );
        assert!(
            authenticate_bearer(&db, &refreshed.access_token)
                .await
                .unwrap()
                .is_some()
        );

        revoke_token(&db, &refreshed.refresh_token).await.unwrap();
        assert_eq!(
            refresh_tokens(&db, &refreshed.refresh_token, None)
                .await
                .unwrap(),
            None
        );
    }
}
