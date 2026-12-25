use sea_orm::entity::prelude::*;

/// Single-use OAuth2 authorization code (also used by the Dice sign-in flow).
#[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
#[sea_orm(table_name = "oauth_codes")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub code: String,
    pub email: String,
    pub gaia_id: String,
    pub client_id: String,
    pub redirect_uri: String,
    pub scope: String,
    /// Milliseconds since Unix epoch.
    pub expires_at: i64,
    pub used: i32,
    pub created_at: i64,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
