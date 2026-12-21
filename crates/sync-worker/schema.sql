-- D1 bootstrap schema for selfsync-worker.
-- Equivalent to the *final* state of sync-server's SeaORM migrations
-- (initial + browser_kind + devices), collapsed into CREATE IF NOT EXISTS.
-- Workers cannot run Migrator::up at startup, so apply this once per D1 DB:
--   wrangler d1 execute selfsync-prod   --file=crates/sync-worker/schema.sql --remote
--   wrangler d1 execute selfsync-staging --file=crates/sync-worker/schema.sql --remote

CREATE TABLE IF NOT EXISTS users (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    email TEXT NOT NULL,
    browser_kind TEXT NOT NULL DEFAULT 'chromium',
    store_birthday TEXT NOT NULL,
    next_version INTEGER NOT NULL DEFAULT 1,
    encryption_key TEXT NOT NULL DEFAULT ''
);
CREATE UNIQUE INDEX IF NOT EXISTS idx_users_email_browser
    ON users (email, browser_kind);

CREATE TABLE IF NOT EXISTS sync_entities (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    user_id INTEGER NOT NULL,
    id_string TEXT NOT NULL,
    parent_id_string TEXT,
    data_type_id INTEGER NOT NULL,
    version INTEGER NOT NULL DEFAULT 0,
    ctime INTEGER,
    mtime INTEGER,
    name TEXT,
    client_tag TEXT,
    server_tag TEXT,
    specifics BLOB,
    unique_position BLOB,
    originator_cache_guid TEXT,
    originator_client_item_id TEXT,
    folder INTEGER NOT NULL DEFAULT 0,
    deleted INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS idx_sync_updates
    ON sync_entities (user_id, data_type_id, version);
CREATE UNIQUE INDEX IF NOT EXISTS idx_sync_user_id_string
    ON sync_entities (user_id, id_string);
CREATE INDEX IF NOT EXISTS idx_sync_client_tag
    ON sync_entities (user_id, client_tag) WHERE client_tag IS NOT NULL;

CREATE TABLE IF NOT EXISTS devices (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    cache_guid TEXT NOT NULL,
    email TEXT NOT NULL,
    browser_kind TEXT NOT NULL,
    status TEXT NOT NULL,
    user_agent TEXT,
    remote_addr TEXT,
    first_seen INTEGER NOT NULL,
    last_seen INTEGER NOT NULL
);
CREATE UNIQUE INDEX IF NOT EXISTS idx_devices_guid_user
    ON devices (cache_guid, email, browser_kind);

CREATE TABLE IF NOT EXISTS settings (
    key TEXT PRIMARY KEY,
    value TEXT NOT NULL
);

-- Gaia sync accounts (managed by admins). Each is a Chromium sign-in identity
-- via FakeGaia; its email becomes the selfsync user identity in /command.
-- password_hash format: pbkdf2-sha256$<iterations>$<salt_b64>$<hash_b64>
CREATE TABLE IF NOT EXISTS accounts (
    email TEXT PRIMARY KEY,
    password_hash TEXT NOT NULL,
    gaia_id TEXT NOT NULL,
    created_at INTEGER NOT NULL
);

-- Admin accounts are a SEPARATE set: admins manage the Gaia accounts above
-- but do not themselves sync. This keeps management credentials out of the
-- sync data path.
CREATE TABLE IF NOT EXISTS admins (
    email TEXT PRIMARY KEY,
    password_hash TEXT NOT NULL,
    created_at INTEGER NOT NULL
);
