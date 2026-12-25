use sea_orm::entity::prelude::*;

/// OAuth2 access/refresh token bound to a Gaia account.
#[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
#[sea_orm(table_name = "oauth_tokens")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub access_token: String,
    pub refresh_token: String,
    pub email: String,
    pub gaia_id: String,
    pub client_id: String,
    pub scope: String,
    /// Access-token expiry, milliseconds since Unix epoch.
    pub expires_at: i64,
    pub created_at: i64,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
