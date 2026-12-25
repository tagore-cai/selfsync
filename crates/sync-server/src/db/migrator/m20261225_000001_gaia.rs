//! Gaia identity subsystem: separate admin and Gaia sync accounts, plus
//! OAuth2 authorization codes and access/refresh tokens.
//!
//! Schema is intentionally compatible with `crates/sync-worker/schema.sql`
//! (`admins`, `accounts`) so a D1 export can be imported into SQLite without
//! rewriting password hashes or gaia ids. `oauth_codes` and `oauth_tokens`
//! back the full OAuth2 authorization-code flow in `src/gaia/`.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .create_table(
                Table::create()
                    .table(Admins::Table)
                    .if_not_exists()
                    .col(ColumnDef::new(Admins::Email).text().primary_key())
                    .col(ColumnDef::new(Admins::PasswordHash).text().not_null())
                    .col(ColumnDef::new(Admins::CreatedAt).big_integer().not_null())
                    .to_owned(),
            )
            .await?;

        manager
            .create_table(
                Table::create()
                    .table(Accounts::Table)
                    .if_not_exists()
                    .col(ColumnDef::new(Accounts::Email).text().primary_key())
                    .col(ColumnDef::new(Accounts::PasswordHash).text().not_null())
                    .col(ColumnDef::new(Accounts::GaiaId).text().not_null())
                    .col(ColumnDef::new(Accounts::CreatedAt).big_integer().not_null())
                    .to_owned(),
            )
            .await?;

        manager
            .create_table(
                Table::create()
                    .table(OauthCodes::Table)
                    .if_not_exists()
                    .col(ColumnDef::new(OauthCodes::Code).text().primary_key())
                    .col(ColumnDef::new(OauthCodes::Email).text().not_null())
                    .col(ColumnDef::new(OauthCodes::GaiaId).text().not_null())
                    .col(
                        ColumnDef::new(OauthCodes::ClientId)
                            .text()
                            .not_null()
                            .default(""),
                    )
                    .col(
                        ColumnDef::new(OauthCodes::RedirectUri)
                            .text()
                            .not_null()
                            .default(""),
                    )
                    .col(
                        ColumnDef::new(OauthCodes::Scope)
                            .text()
                            .not_null()
                            .default(""),
                    )
                    .col(
                        ColumnDef::new(OauthCodes::ExpiresAt)
                            .big_integer()
                            .not_null(),
                    )
                    .col(
                        ColumnDef::new(OauthCodes::Used)
                            .integer()
                            .not_null()
                            .default(0),
                    )
                    .col(
                        ColumnDef::new(OauthCodes::CreatedAt)
                            .big_integer()
                            .not_null(),
                    )
                    .to_owned(),
            )
            .await?;

        manager
            .create_table(
                Table::create()
                    .table(OauthTokens::Table)
                    .if_not_exists()
                    .col(
                        ColumnDef::new(OauthTokens::AccessToken)
                            .text()
                            .primary_key(),
                    )
                    .col(ColumnDef::new(OauthTokens::RefreshToken).text().not_null())
                    .col(ColumnDef::new(OauthTokens::Email).text().not_null())
                    .col(ColumnDef::new(OauthTokens::GaiaId).text().not_null())
                    .col(
                        ColumnDef::new(OauthTokens::ClientId)
                            .text()
                            .not_null()
                            .default(""),
                    )
                    .col(
                        ColumnDef::new(OauthTokens::Scope)
                            .text()
                            .not_null()
                            .default(""),
                    )
                    .col(
                        ColumnDef::new(OauthTokens::ExpiresAt)
                            .big_integer()
                            .not_null(),
                    )
                    .col(
                        ColumnDef::new(OauthTokens::CreatedAt)
                            .big_integer()
                            .not_null(),
                    )
                    .to_owned(),
            )
            .await?;

        manager
            .create_index(
                Index::create()
                    .name("idx_oauth_tokens_refresh")
                    .table(OauthTokens::Table)
                    .col(OauthTokens::RefreshToken)
                    .to_owned(),
            )
            .await?;
        manager
            .create_index(
                Index::create()
                    .name("idx_oauth_codes_expires")
                    .table(OauthCodes::Table)
                    .col(OauthCodes::ExpiresAt)
                    .to_owned(),
            )
            .await?;
        manager
            .create_index(
                Index::create()
                    .name("idx_oauth_tokens_expires")
                    .table(OauthTokens::Table)
                    .col(OauthTokens::ExpiresAt)
                    .to_owned(),
            )
            .await?;

        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .drop_table(Table::drop().table(OauthTokens::Table).to_owned())
            .await?;
        manager
            .drop_table(Table::drop().table(OauthCodes::Table).to_owned())
            .await?;
        manager
            .drop_table(Table::drop().table(Accounts::Table).to_owned())
            .await?;
        manager
            .drop_table(Table::drop().table(Admins::Table).to_owned())
            .await?;
        Ok(())
    }
}

#[derive(DeriveIden)]
enum Admins {
    Table,
    Email,
    PasswordHash,
    CreatedAt,
}

#[derive(DeriveIden)]
enum Accounts {
    Table,
    Email,
    PasswordHash,
    GaiaId,
    CreatedAt,
}

#[derive(DeriveIden)]
enum OauthCodes {
    Table,
    Code,
    Email,
    GaiaId,
    ClientId,
    RedirectUri,
    Scope,
    ExpiresAt,
    Used,
    CreatedAt,
}

#[derive(DeriveIden)]
enum OauthTokens {
    Table,
    AccessToken,
    RefreshToken,
    Email,
    GaiaId,
    ClientId,
    Scope,
    ExpiresAt,
    CreatedAt,
}
