//! SeaORM entities, structurally identical to sync-server's so they map onto
//! the same D1 tables created by the existing migrations.
//!
//! SeaORM 2.x requires the derived struct be named `Model`, so each entity
//! lives in its own module (same layout as sync-server::db::entity).

pub mod sync_entity {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    #[sea_orm(table_name = "sync_entities")]
    pub struct Model {
        #[sea_orm(primary_key)]
        pub id: i32,
        pub user_id: i32,
        pub id_string: String,
        pub parent_id_string: Option<String>,
        pub data_type_id: i32,
        pub version: i64,
        pub ctime: Option<i64>,
        pub mtime: Option<i64>,
        pub name: Option<String>,
        pub client_tag: Option<String>,
        pub server_tag: Option<String>,
        #[sea_orm(column_type = "Blob")]
        pub specifics: Option<Vec<u8>>,
        #[sea_orm(column_type = "Blob")]
        pub unique_position: Option<Vec<u8>>,
        pub originator_cache_guid: Option<String>,
        pub originator_client_item_id: Option<String>,
        pub folder: bool,
        pub deleted: bool,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

pub mod user {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    #[sea_orm(table_name = "users")]
    pub struct Model {
        #[sea_orm(primary_key)]
        pub id: i32,
        pub email: String,
        pub browser_kind: String,
        pub store_birthday: String,
        pub next_version: i64,
        pub encryption_key: String,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl Model {
        pub fn browser(&self) -> crate::auth::BrowserKind {
            crate::auth::BrowserKind::from_db(&self.browser_kind)
        }
    }

    impl ActiveModelBehavior for ActiveModel {}
}

pub mod device {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    #[sea_orm(table_name = "devices")]
    pub struct Model {
        #[sea_orm(primary_key)]
        pub id: i32,
        pub cache_guid: String,
        pub email: String,
        pub browser_kind: String,
        pub status: String,
        pub user_agent: String,
        pub remote_addr: String,
        pub first_seen: i64,
        pub last_seen: i64,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl Model {
        pub fn status(&self) -> Status {
            Status::from_db(&self.status)
        }
    }

    impl ActiveModelBehavior for ActiveModel {}

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Status {
        Approved,
        Pending,
        Rejected,
    }

    impl Status {
        pub const fn as_db_str(self) -> &'static str {
            match self {
                Status::Approved => "approved",
                Status::Pending => "pending",
                Status::Rejected => "rejected",
            }
        }
        /// Unknown values map to Rejected so an unreadable row can't sync.
        pub fn from_db(s: &str) -> Self {
            match s {
                "approved" => Status::Approved,
                "pending" => Status::Pending,
                _ => Status::Rejected,
            }
        }
    }
}

pub mod setting {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    #[sea_orm(table_name = "settings")]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub key: String,
        pub value: String,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}
