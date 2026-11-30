//! SQLite store for user indicators and registered OAuth clients (ADR-0025).
//!
//! One file, `CHARTGEN_DB` (default `~/.chartgen/chartgen.db`), migrated on
//! open. OAuth clients are stored so a client keeps its `client_id` (the
//! script owner's identity) across server restarts, with `CHARTGEN_SCRIPTING`
//! or without (ADR-0036). With sign-in on, users, their browser sessions and
//! the clients they approved live here too (ADR-0044).

use rusqlite::{params, Connection, OptionalExtension};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

/// Schema migrations; `PRAGMA user_version` is the number applied.
pub(super) const MIGRATIONS: &[&str] = &[
    "
    CREATE TABLE user_indicators (
        user_id      TEXT    NOT NULL,
        name         TEXT    NOT NULL,
        source       TEXT    NOT NULL,
        meta_json    TEXT    NOT NULL,
        source_hash  TEXT    NOT NULL,
        created_at   INTEGER NOT NULL,
        updated_at   INTEGER NOT NULL,
        PRIMARY KEY (user_id, name)
    );
    CREATE TABLE oauth_clients (
        client_id      TEXT    PRIMARY KEY,
        redirect_uris  TEXT    NOT NULL,
        created_at     INTEGER NOT NULL
    );
",
    "
    ALTER TABLE oauth_clients ADD COLUMN last_token_at INTEGER;
",
    "
    CREATE TABLE server_alerts (
        id           TEXT PRIMARY KEY,
        owner        TEXT NOT NULL,
        record_json  TEXT NOT NULL
    );
    CREATE INDEX server_alerts_owner ON server_alerts (owner);
    CREATE TABLE server_alert_events (
        id          TEXT    PRIMARY KEY,
        alert_id    TEXT    NOT NULL,
        body        TEXT    NOT NULL,
        created_at  INTEGER NOT NULL
    );
",
    "
    ALTER TABLE server_alert_events ADD COLUMN device TEXT;
    CREATE TABLE push_devices (
        id          TEXT    PRIMARY KEY,
        owner       TEXT    NOT NULL,
        endpoint    TEXT    NOT NULL,
        p256dh      TEXT    NOT NULL,
        auth        TEXT    NOT NULL,
        created_at  INTEGER NOT NULL,
        UNIQUE (owner, endpoint)
    );
    CREATE TABLE server_settings (
        name   TEXT PRIMARY KEY,
        value  TEXT NOT NULL
    );
",
    "
    ALTER TABLE oauth_clients ADD COLUMN client_name TEXT;
    CREATE TABLE users (
        id             TEXT    PRIMARY KEY,
        name           TEXT    NOT NULL,
        created_at     INTEGER NOT NULL,
        last_login_at  INTEGER NOT NULL,
        last_token_at  INTEGER
    );
    CREATE TABLE sessions (
        token_hash  TEXT    PRIMARY KEY,
        user_id     TEXT    NOT NULL,
        created_at  INTEGER NOT NULL,
        expires_at  INTEGER NOT NULL
    );
    CREATE TABLE client_grants (
        user_id     TEXT    NOT NULL,
        client_id   TEXT    NOT NULL,
        created_at  INTEGER NOT NULL,
        PRIMARY KEY (user_id, client_id)
    );
",
    "
    CREATE TABLE workspace_docs (
        user_id     TEXT    NOT NULL,
        key         TEXT    NOT NULL,
        value       TEXT,
        version     INTEGER NOT NULL,
        updated_at  INTEGER NOT NULL,
        PRIMARY KEY (user_id, key)
    );
    CREATE INDEX workspace_docs_version ON workspace_docs (user_id, version);
    CREATE TABLE workspace_users (
        user_id  TEXT    PRIMARY KEY,
        seq      INTEGER NOT NULL,
        bytes    INTEGER NOT NULL
    );
",
    "
    CREATE TABLE refresh_tokens (
        token_hash  TEXT    PRIMARY KEY,
        family      TEXT    NOT NULL,
        seq         INTEGER NOT NULL,
        client_id   TEXT    NOT NULL,
        user_id     TEXT,
        created_at  INTEGER NOT NULL,
        spent_at    INTEGER
    );
    CREATE INDEX refresh_tokens_family ON refresh_tokens (family);
",
    "
    ALTER TABLE refresh_tokens ADD COLUMN access_hash TEXT;
",
    "
    CREATE TABLE setups (
        id      TEXT PRIMARY KEY,
        owner   TEXT NOT NULL,
        record  TEXT NOT NULL
    );
    CREATE INDEX setups_owner ON setups (owner);
    CREATE TABLE setup_revisions (
        setup_id  TEXT    NOT NULL,
        seq       INTEGER NOT NULL,
        body      TEXT    NOT NULL,
        PRIMARY KEY (setup_id, seq)
    );
    CREATE TRIGGER setup_revisions_no_update BEFORE UPDATE ON setup_revisions
    BEGIN
        SELECT RAISE(ABORT, 'a setup''s log is append-only');
    END;
    CREATE TRIGGER setup_revisions_no_delete BEFORE DELETE ON setup_revisions
    BEGIN
        SELECT RAISE(ABORT, 'a setup''s log is append-only');
    END;
    CREATE TRIGGER setup_revisions_no_replace BEFORE INSERT ON setup_revisions
    WHEN EXISTS (SELECT 1 FROM setup_revisions
                 WHERE setup_id = NEW.setup_id AND seq = NEW.seq)
    BEGIN
        SELECT RAISE(ABORT, 'a setup''s log is append-only');
    END;
",
    // What happened that could wake an owner's agent (ADR-0061): a log the agent reads
    // back, and the queue of its wake-ups. `seq` comes from `event_counters`, which
    // outlives the rows, so a number is never given twice to one owner.
    "
    CREATE TABLE events (
        owner            TEXT    NOT NULL,
        seq              INTEGER NOT NULL,
        id               TEXT    NOT NULL UNIQUE,
        kind             TEXT    NOT NULL,
        at               INTEGER NOT NULL,
        created_at       INTEGER NOT NULL,
        alert_id         TEXT,
        setup_id         TEXT,
        body             TEXT    NOT NULL,
        delivery         TEXT    NOT NULL,
        attempts         INTEGER NOT NULL DEFAULT 0,
        next_attempt_at  INTEGER,
        PRIMARY KEY (owner, seq)
    );
    CREATE INDEX events_due ON events (next_attempt_at) WHERE delivery = 'waiting';
    CREATE TABLE event_counters (
        owner     TEXT PRIMARY KEY,
        last_seq  INTEGER NOT NULL
    );
",
    // Futures series kept beyond what Binance keeps (ADR-0082): open interest at 5m.
    "
    CREATE TABLE futures_series (
        kind    TEXT    NOT NULL,
        symbol  TEXT    NOT NULL,
        period  TEXT    NOT NULL,
        ts      INTEGER NOT NULL,
        value   REAL    NOT NULL,
        PRIMARY KEY (kind, symbol, period, ts)
    ) WITHOUT ROWID;
",
    // Headlines of the news sources, each once, and each source's last read (ADR-0088).
    "
    CREATE TABLE news_items (
        url           TEXT    PRIMARY KEY,
        source        TEXT    NOT NULL,
        outlet        TEXT    NOT NULL,
        kind          TEXT    NOT NULL,
        language      TEXT    NOT NULL,
        title         TEXT    NOT NULL,
        published     INTEGER NOT NULL,
        from_updated  INTEGER NOT NULL,
        first_seen    INTEGER NOT NULL,
        categories    TEXT    NOT NULL,
        coins         TEXT    NOT NULL,
        author        TEXT
    ) WITHOUT ROWID;
    CREATE INDEX news_items_published ON news_items (published);
    CREATE TABLE news_item_sources (
        url         TEXT    NOT NULL,
        source      TEXT    NOT NULL,
        first_seen  INTEGER NOT NULL,
        language    TEXT    NOT NULL,
        categories  TEXT    NOT NULL,
        PRIMARY KEY (url, source)
    ) WITHOUT ROWID;
    CREATE TABLE news_feeds (
        id             TEXT    PRIMARY KEY,
        url            TEXT    NOT NULL,
        name           TEXT    NOT NULL,
        etag           TEXT,
        last_modified  TEXT,
        last_success   INTEGER,
        last_error     TEXT,
        failing_since  INTEGER,
        failures       INTEGER NOT NULL DEFAULT 0,
        next_attempt   INTEGER NOT NULL DEFAULT 0,
        kept_days      INTEGER NOT NULL DEFAULT 0
    );
",
];

/// Whether an owner is a signed-in account (ADR-0044).
pub fn is_account(owner: &str) -> bool {
    owner.starts_with("github:") || owner.starts_with("google:")
}

/// Whether an owner has the shape `/register` gives a client id, a hyphenated UUID, and
/// so is what `CHARTGEN_CLAIM_OWNER` collects. A positive test: an owner of any other
/// kind, now or later, is not swept into someone's account (ADR-0044).
pub fn is_client_id(owner: &str) -> bool {
    owner.len() == 36 && uuid::Uuid::try_parse(owner).is_ok()
}

/// A setup to write: its JSON and the log entries it gained, as `(seq, JSON)`.
pub struct StoredSetup {
    pub id: String,
    pub owner: String,
    pub record: String,
    pub revisions: Vec<(u32, String)>,
}

/// Events kept per owner, and for how long: the log an agent reads back.
pub const EVENTS_PER_OWNER: i64 = 1000;
pub const EVENT_TTL_SECS: i64 = 7 * 86_400;
/// Wake-ups of one owner that may wait for delivery. One more is still logged, and
/// its entry says that its delivery was dropped.
pub const EVENTS_WAITING_PER_OWNER: i64 = 50;
/// How long an event is news: a wake-up that did not get through in this time is given
/// up. It is the time a Standard Webhooks receiver remembers an id for.
pub const EVENT_NEWS_SECS: i64 = 3_600;

/// How an event's wake-up stands. `None`: nobody was to be woken for it.
pub const DELIVERY_NONE: &str = "none";
pub const DELIVERY_WAITING: &str = "waiting";
pub const DELIVERY_DELIVERED: &str = "delivered";
pub const DELIVERY_FAILED: &str = "failed";
pub const DELIVERY_DROPPED: &str = "dropped";

/// An event to log. `at` is when it happened, in ms: for a setup's status the bar's
/// time, not the time of the write.
#[derive(Clone, Debug, PartialEq)]
pub struct NewEvent {
    pub id: String,
    pub owner: String,
    pub kind: String,
    pub at: i64,
    pub alert_id: Option<String>,
    pub setup_id: Option<String>,
    pub body: String,
    /// Wake the owner's agent for it.
    pub deliver: bool,
}

/// A logged event. `seq` rises by one per owner and is never reused.
#[derive(Clone, Debug, PartialEq)]
pub struct LoggedEvent {
    pub owner: String,
    pub seq: i64,
    pub id: String,
    pub kind: String,
    pub at: i64,
    /// Unix seconds of the write: what its age is counted from.
    pub created_at: i64,
    pub alert_id: Option<String>,
    pub setup_id: Option<String>,
    pub body: String,
    pub delivery: String,
    /// Rounds of delivery tried so far.
    pub attempts: i64,
    pub next_attempt_at: Option<i64>,
}

/// Log `e` inside `tx`, and return how its delivery stands. The owner's oldest
/// events beyond `EVENTS_PER_OWNER` and those past `EVENT_TTL_SECS` go in the same
/// step; the counter stays.
fn insert_event(tx: &rusqlite::Transaction, e: &NewEvent, now: i64) -> rusqlite::Result<String> {
    let seq: i64 = tx.query_row(
        "INSERT INTO event_counters (owner, last_seq) VALUES (?1, 1)
         ON CONFLICT (owner) DO UPDATE SET last_seq = last_seq + 1
         RETURNING last_seq",
        params![e.owner],
        |r| r.get(0),
    )?;
    let waiting: i64 = tx.query_row(
        "SELECT COUNT(*) FROM events WHERE owner = ?1 AND delivery = ?2",
        params![e.owner, DELIVERY_WAITING],
        |r| r.get(0),
    )?;
    let delivery = match (e.deliver, waiting < EVENTS_WAITING_PER_OWNER) {
        (false, _) => DELIVERY_NONE,
        (true, true) => DELIVERY_WAITING,
        (true, false) => DELIVERY_DROPPED,
    };
    let due = (delivery == DELIVERY_WAITING).then_some(now);
    tx.execute(
        "INSERT INTO events (owner, seq, id, kind, at, created_at, alert_id, setup_id, body,
                             delivery, attempts, next_attempt_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, 0, ?11)",
        params![
            e.owner, seq, e.id, e.kind, e.at, now, e.alert_id, e.setup_id, e.body, delivery, due
        ],
    )?;
    // Not one whose wake-up still waits: it is given up or delivered within the hour,
    // and goes at a later write.
    tx.execute(
        "DELETE FROM events WHERE owner = ?1 AND (seq <= ?2 OR created_at < ?3)
         AND delivery <> ?4",
        params![
            e.owner,
            seq - EVENTS_PER_OWNER,
            now - EVENT_TTL_SECS,
            DELIVERY_WAITING
        ],
    )?;
    Ok(delivery.to_string())
}

fn logged_event(r: &rusqlite::Row) -> rusqlite::Result<LoggedEvent> {
    Ok(LoggedEvent {
        owner: r.get(0)?,
        seq: r.get(1)?,
        id: r.get(2)?,
        kind: r.get(3)?,
        at: r.get(4)?,
        created_at: r.get(5)?,
        alert_id: r.get(6)?,
        setup_id: r.get(7)?,
        body: r.get(8)?,
        delivery: r.get(9)?,
        attempts: r.get(10)?,
        next_attempt_at: r.get(11)?,
    })
}

const EVENT_COLUMNS: &str = "owner, seq, id, kind, at, created_at, alert_id, setup_id, body, delivery, attempts, next_attempt_at";

/// What `Store::waiting_rows` counts.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WaitingRows {
    pub scripts: usize,
    pub alerts: usize,
    pub devices: usize,
    /// Of `scripts`, those whose name the named owner already has, so they cannot move.
    pub name_collisions: usize,
}

/// What one account may keep in its workspace (ADR-0050).
#[derive(Clone, Copy, Debug)]
pub struct WorkspaceLimits {
    pub doc_bytes: usize,
    pub user_bytes: i64,
    pub user_docs: i64,
    /// Deleted documents remembered per user, the newest. They are outside `user_docs`.
    pub user_tombstones: i64,
    pub total_bytes: i64,
}

/// A write to one document: `value` `None` deletes it, leaving a tombstone so that
/// other devices learn of it. `base_version` is the version it was made against.
#[derive(Clone, Debug, PartialEq)]
pub struct WorkspaceWrite {
    pub key: String,
    pub value: Option<String>,
    pub base_version: i64,
}

/// What became of one write.
#[derive(Clone, Debug, PartialEq)]
pub enum WorkspaceOutcome {
    Stored {
        version: i64,
    },
    /// The document moved on: here is what it holds now, to merge with.
    Conflict {
        version: i64,
        value: Option<String>,
    },
    TooLarge,
    OverQuota,
}

/// A document as it stands.
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct WorkspaceDoc {
    pub key: String,
    pub value: Option<String>,
    pub version: i64,
}

/// The answer to a sync.
#[derive(Clone, Debug, PartialEq)]
pub struct WorkspaceSynced {
    pub outcomes: Vec<WorkspaceOutcome>,
    pub changes: Vec<WorkspaceDoc>,
    pub cursor: i64,
    /// The caller's cursor is past this account's versions: the file was restored or the
    /// account emptied. `changes` then holds all there is, deletions included.
    pub restored: bool,
}

/// How long a deletion is remembered. A device away for longer can bring it back.
const WORKSPACE_TOMBSTONE_SECS: i64 = 90 * 86_400;

/// A stored script. `meta` is the `ScriptInfo` snapshot taken at register.
#[derive(Clone, Debug, PartialEq)]
pub struct StoredScript {
    pub name: String,
    pub source: String,
    pub meta: Value,
    pub source_hash: String,
    pub created_at: i64,
    pub updated_at: i64,
}

/// A stored OAuth client registration.
#[derive(Clone, Debug, PartialEq)]
pub struct StoredClient {
    pub client_id: String,
    pub redirect_uris: Vec<String>,
    pub created_at: i64,
    /// When it last received a token; `None` if it never did.
    pub last_token_at: Option<i64>,
    /// As it registered: chosen by the client, so never trusted.
    pub client_name: Option<String>,
}

/// A signed-in user (ADR-0044). `id` is `<provider>:<the provider's immutable
/// user id>`; `name` is for display only.
#[derive(Clone, Debug, PartialEq)]
pub struct StoredUser {
    pub id: String,
    pub name: String,
}

/// An account as the operator page shows it (ADR-0063).
#[derive(Clone, Debug, PartialEq)]
pub struct UserSummary {
    pub id: String,
    pub name: String,
    pub created_at: i64,
    pub last_login_at: i64,
    pub last_token_at: Option<i64>,
    pub workspace_docs: i64,
    pub workspace_bytes: i64,
    pub setups: i64,
    pub server_alerts: i64,
    /// Refresh token families: applications that keep working without the browser.
    pub authorisations: i64,
    pub push_devices: i64,
}

/// A registered client as the operator page shows it (ADR-0063).
#[derive(Clone, Debug, PartialEq)]
pub struct ClientSummary {
    pub id: String,
    pub name: Option<String>,
    pub created_at: i64,
    pub last_token_at: Option<i64>,
    pub has_family: bool,
    pub owns_setups: bool,
}

/// The store as the operator page shows it (ADR-0063).
#[derive(Clone, Debug, PartialEq)]
pub struct StoreSummary {
    pub users_total: i64,
    pub users: Vec<UserSummary>,
    pub clients_total: i64,
    pub clients: Vec<ClientSummary>,
    pub setups_total: i64,
    pub pending_deliveries: i64,
    pub schema_version: i64,
}

/// A browser session; only the hash of its cookie value is stored.
#[derive(Clone, Debug, PartialEq)]
pub struct StoredSession {
    pub token_hash: String,
    pub user_id: String,
    pub created_at: i64,
    pub expires_at: i64,
}

/// A refresh token (ADR-0058); only the hash of its value is stored. A family is one
/// authorization: its tokens follow each other by `seq`, and at most one is unspent.
#[derive(Clone, Debug, PartialEq)]
pub struct StoredRefreshToken {
    pub token_hash: String,
    pub family: String,
    pub seq: i64,
    pub client_id: String,
    /// `None` when issued with sign-in off.
    pub user_id: Option<String>,
    pub created_at: i64,
    /// When it was exchanged, or 0 if a retry replaced it before it was exchanged;
    /// kept so that using it again is recognised.
    pub spent_at: Option<i64>,
    /// The hash of the access token issued with it, while it is unspent: what lets
    /// that access token outlive a restart.
    pub access_hash: Option<String>,
}

/// A delivery not finished yet: written with the fire it reports, so a restart
/// resumes it and never fires again to get it.
#[derive(Clone, Debug, PartialEq)]
pub struct StoredEvent {
    pub id: String,
    pub alert_id: String,
    pub body: String,
    pub created_at: i64,
    /// The push device it goes to (`StoredDevice::id`); `None` is the alert's webhook.
    pub device: Option<String>,
}

/// A browser's push subscription (ADR-0045). Not `Debug`: the endpoint and keys are
/// what it takes to notify that device.
#[derive(Clone, PartialEq)]
pub struct StoredDevice {
    pub id: String,
    pub owner: String,
    pub endpoint: String,
    pub p256dh: String,
    pub auth: String,
    /// Unix milliseconds.
    pub created_at: i64,
}

pub struct Store {
    conn: Mutex<Connection>,
}

fn row_to_script(r: &rusqlite::Row) -> rusqlite::Result<StoredScript> {
    let meta: String = r.get(2)?;
    Ok(StoredScript {
        name: r.get(0)?,
        source: r.get(1)?,
        meta: serde_json::from_str(&meta).unwrap_or(Value::Null),
        source_hash: r.get(3)?,
        created_at: r.get(4)?,
        updated_at: r.get(5)?,
    })
}

const COLUMNS: &str = "name, source, meta_json, source_hash, created_at, updated_at";

impl Store {
    /// Open (creating the file and its directory) and migrate. A missing
    /// directory is created owner-only (0700) and the file is 0600: it holds
    /// users' scripts and the OAuth client ids that own them.
    pub fn open(path: &Path) -> rusqlite::Result<Self> {
        restrict(path);
        let conn = Connection::open(path)?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        Self::migrated(conn)
    }

    /// A store that lives in memory and is gone with the process: a replay's setups
    /// (ADR-0059). No file is touched.
    pub fn in_memory() -> rusqlite::Result<Self> {
        Self::migrated(Connection::open_in_memory()?)
    }

    fn migrated(mut conn: Connection) -> rusqlite::Result<Self> {
        let version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        for (i, sql) in MIGRATIONS.iter().enumerate().skip(version as usize) {
            let tx = conn.transaction()?;
            tx.execute_batch(sql)?;
            tx.pragma_update(None, "user_version", i as i64 + 1)?;
            tx.commit()?;
        }
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    fn conn(&self) -> std::sync::MutexGuard<'_, Connection> {
        self.conn.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Insert or replace `(user, name)`; keeps the original `created_at`.
    pub fn upsert(
        &self,
        user: &str,
        name: &str,
        source: &str,
        meta: &Value,
        source_hash: &str,
    ) -> rusqlite::Result<()> {
        let now = chrono::Utc::now().timestamp();
        self.conn().execute(
            "INSERT INTO user_indicators
                 (user_id, name, source, meta_json, source_hash, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6)
             ON CONFLICT (user_id, name) DO UPDATE SET
                 source = excluded.source, meta_json = excluded.meta_json,
                 source_hash = excluded.source_hash, updated_at = excluded.updated_at",
            params![user, name, source, meta.to_string(), source_hash, now],
        )?;
        Ok(())
    }

    /// Insert `(user, name)` only if it does not exist; false when it does.
    /// The check and the write are one statement, so two creators cannot both win.
    pub fn insert_new(
        &self,
        user: &str,
        name: &str,
        source: &str,
        meta: &Value,
        source_hash: &str,
    ) -> rusqlite::Result<bool> {
        let now = chrono::Utc::now().timestamp();
        let inserted = self.conn().execute(
            "INSERT INTO user_indicators
                 (user_id, name, source, meta_json, source_hash, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6)
             ON CONFLICT (user_id, name) DO NOTHING",
            params![user, name, source, meta.to_string(), source_hash, now],
        )?;
        Ok(inserted == 1)
    }

    pub fn get(&self, user: &str, name: &str) -> rusqlite::Result<Option<StoredScript>> {
        self.conn()
            .query_row(
                &format!("SELECT {COLUMNS} FROM user_indicators WHERE user_id = ?1 AND name = ?2"),
                params![user, name],
                row_to_script,
            )
            .optional()
    }

    /// The user's scripts, by name.
    pub fn list(&self, user: &str) -> rusqlite::Result<Vec<StoredScript>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(&format!(
            "SELECT {COLUMNS} FROM user_indicators WHERE user_id = ?1 ORDER BY name"
        ))?;
        let rows = stmt.query_map(params![user], row_to_script)?;
        rows.collect()
    }

    /// True when a row was removed.
    pub fn delete(&self, user: &str, name: &str) -> rusqlite::Result<bool> {
        let n = self.conn().execute(
            "DELETE FROM user_indicators WHERE user_id = ?1 AND name = ?2",
            params![user, name],
        )?;
        Ok(n > 0)
    }

    pub fn count(&self, user: &str) -> rusqlite::Result<usize> {
        let n: i64 = self.conn().query_row(
            "SELECT COUNT(*) FROM user_indicators WHERE user_id = ?1",
            params![user],
            |r| r.get(0),
        )?;
        Ok(n as usize)
    }

    pub fn save_oauth_client(
        &self,
        client_id: &str,
        redirect_uris: &[String],
    ) -> rusqlite::Result<()> {
        self.conn().execute(
            "INSERT OR REPLACE INTO oauth_clients (client_id, redirect_uris, created_at)
             VALUES (?1, ?2, ?3)",
            params![
                client_id,
                serde_json::to_string(redirect_uris).unwrap_or_default(),
                chrono::Utc::now().timestamp()
            ],
        )?;
        Ok(())
    }

    pub fn set_oauth_client_name(&self, client_id: &str, name: &str) -> rusqlite::Result<()> {
        self.conn().execute(
            "UPDATE oauth_clients SET client_name = ?2 WHERE client_id = ?1",
            params![client_id, name],
        )?;
        Ok(())
    }

    /// Every stored OAuth client.
    pub fn oauth_clients(&self) -> rusqlite::Result<Vec<StoredClient>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT client_id, redirect_uris, created_at, last_token_at, client_name
             FROM oauth_clients",
        )?;
        let rows = stmt.query_map([], |r| {
            let uris: String = r.get(1)?;
            Ok(StoredClient {
                client_id: r.get(0)?,
                redirect_uris: serde_json::from_str(&uris).unwrap_or_default(),
                created_at: r.get(2)?,
                last_token_at: r.get(3)?,
                client_name: r.get(4)?,
            })
        })?;
        rows.collect()
    }

    /// Record that `client_id` received a token now.
    pub fn mark_oauth_client_used(&self, client_id: &str) -> rusqlite::Result<()> {
        self.conn().execute(
            "UPDATE oauth_clients SET last_token_at = ?2 WHERE client_id = ?1",
            params![client_id, chrono::Utc::now().timestamp()],
        )?;
        Ok(())
    }

    /// Delete a client, and its refresh tokens with it (ADR-0058).
    pub fn delete_oauth_client(&self, client_id: &str) -> rusqlite::Result<()> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        tx.execute(
            "DELETE FROM refresh_tokens WHERE client_id = ?1",
            params![client_id],
        )?;
        // With sign-in off a client is an owner: its events go with it (ADR-0061).
        tx.execute("DELETE FROM events WHERE owner = ?1", params![client_id])?;
        tx.execute(
            "DELETE FROM event_counters WHERE owner = ?1",
            params![client_id],
        )?;
        tx.execute(
            "DELETE FROM oauth_clients WHERE client_id = ?1",
            params![client_id],
        )?;
        tx.commit()
    }

    /// Store `new` and mark `spent` as used at `spent_at`, in one transaction: a
    /// rotation is on disk whole or not at all. `spent_at` is the time of the exchange,
    /// or 0 for a token that was replaced before it was ever exchanged. Spent tokens of
    /// the family below `forget_below_seq` are dropped, and with `spent_at` 0 the ones
    /// replaced earlier. An error if a token of `spent`
    /// is not a usable one here: the server spends only what it holds as usable, so
    /// the file was changed from outside, and a successor would revive what was
    /// deleted.
    pub fn save_refresh_token(
        &self,
        new: &StoredRefreshToken,
        spent: &[String],
        spent_at: i64,
        forget_below_seq: i64,
    ) -> rusqlite::Result<()> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        // A retry replaces a successor, and only the newest replaced one is kept:
        // before this one is marked, so that the count below is of this one alone.
        if spent_at == 0 {
            tx.execute(
                "DELETE FROM refresh_tokens WHERE family = ?1 AND spent_at = 0",
                params![new.family],
            )?;
        }
        for hash in spent {
            let usable = tx.execute(
                "UPDATE refresh_tokens SET spent_at = ?2, access_hash = NULL
                 WHERE token_hash = ?1 AND spent_at IS NULL",
                params![hash, spent_at],
            )?;
            if usable != 1 {
                return Err(rusqlite::Error::QueryReturnedNoRows);
            }
        }
        tx.execute(
            "DELETE FROM refresh_tokens WHERE family = ?1 AND spent_at IS NOT NULL AND seq < ?2",
            params![new.family, forget_below_seq],
        )?;
        tx.execute(
            "INSERT INTO refresh_tokens
                 (token_hash, family, seq, client_id, user_id, created_at, spent_at, access_hash)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                new.token_hash,
                new.family,
                new.seq,
                new.client_id,
                new.user_id,
                new.created_at,
                new.spent_at,
                new.access_hash
            ],
        )?;
        tx.commit()
    }

    pub fn delete_refresh_families(&self, families: &[String]) -> rusqlite::Result<()> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        for family in families {
            tx.execute(
                "DELETE FROM refresh_tokens WHERE family = ?1",
                params![family],
            )?;
        }
        tx.commit()
    }

    /// Every stored refresh token, in the order they were stored; families whose
    /// newest token is older than `cutoff` are deleted first, and of several unspent
    /// tokens in one family all but the one stored last are marked replaced.
    pub fn refresh_tokens(&self, cutoff: i64) -> rusqlite::Result<Vec<StoredRefreshToken>> {
        let conn = self.conn();
        conn.execute(
            "DELETE FROM refresh_tokens WHERE family IN
                 (SELECT family FROM refresh_tokens GROUP BY family HAVING MAX(created_at) < ?1)",
            params![cutoff],
        )?;
        // A family has one unspent token. A build before the one that finishes a
        // request whose client hung up could store a successor twice. The client
        // holds the one stored last, so the others are marked replaced, here in the
        // file: left as they are, every start would have to tell them apart again.
        conn.execute(
            "UPDATE refresh_tokens SET spent_at = 0, access_hash = NULL
             WHERE spent_at IS NULL AND rowid <
                 (SELECT MAX(rowid) FROM refresh_tokens AS newer
                  WHERE newer.family = refresh_tokens.family AND newer.spent_at IS NULL)",
            [],
        )?;
        let mut stmt = conn.prepare(
            "SELECT token_hash, family, seq, client_id, user_id, created_at, spent_at, access_hash
             FROM refresh_tokens ORDER BY rowid",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(StoredRefreshToken {
                token_hash: r.get(0)?,
                family: r.get(1)?,
                seq: r.get(2)?,
                client_id: r.get(3)?,
                user_id: r.get(4)?,
                created_at: r.get(5)?,
                spent_at: r.get(6)?,
                access_hash: r.get(7)?,
            })
        })?;
        rows.collect()
    }

    /// The client ids that own at least one stored script.
    pub fn script_owners(&self) -> rusqlite::Result<HashSet<String>> {
        let conn = self.conn();
        let mut stmt = conn.prepare("SELECT DISTINCT user_id FROM user_indicators")?;
        let rows = stmt.query_map([], |r| r.get(0))?;
        rows.collect()
    }

    /// The client ids that own at least one server alert.
    pub fn server_alert_owners(&self) -> rusqlite::Result<HashSet<String>> {
        let conn = self.conn();
        let mut stmt = conn.prepare("SELECT DISTINCT owner FROM server_alerts")?;
        let rows = stmt.query_map([], |r| r.get(0))?;
        rows.collect()
    }

    /// The owners of at least one setup, closed ones included (ADR-0059).
    pub fn setup_owners(&self) -> rusqlite::Result<HashSet<String>> {
        let conn = self.conn();
        let mut stmt = conn.prepare("SELECT DISTINCT owner FROM setups")?;
        let rows = stmt.query_map([], |r| r.get(0))?;
        rows.collect()
    }

    /// Delete clients registered over `max_age_secs` ago that never received
    /// a token and own no scripts; returns how many. An owner of a server alert
    /// has received one.
    pub fn gc_oauth_clients(&self, max_age_secs: i64) -> rusqlite::Result<usize> {
        self.conn().execute(
            "DELETE FROM oauth_clients WHERE last_token_at IS NULL AND created_at < ?1
                 AND client_id NOT IN (SELECT user_id FROM user_indicators)",
            params![chrono::Utc::now().timestamp() - max_age_secs],
        )
    }

    /// Insert or replace a server alert; `record` is its JSON.
    pub fn save_server_alert(&self, id: &str, owner: &str, record: &str) -> rusqlite::Result<()> {
        self.conn().execute(
            "INSERT OR REPLACE INTO server_alerts (id, owner, record_json) VALUES (?1, ?2, ?3)",
            params![id, owner, record],
        )?;
        Ok(())
    }

    /// The JSON of every server alert.
    pub fn server_alerts(&self) -> rusqlite::Result<Vec<String>> {
        let conn = self.conn();
        let mut stmt = conn.prepare("SELECT record_json FROM server_alerts")?;
        let rows = stmt.query_map([], |r| r.get(0))?;
        rows.collect()
    }

    /// Delete a server alert and whatever it still had to deliver.
    pub fn delete_server_alert(&self, id: &str) -> rusqlite::Result<()> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        tx.execute("DELETE FROM server_alerts WHERE id = ?1", params![id])?;
        tx.execute(
            "DELETE FROM server_alert_events WHERE alert_id = ?1",
            params![id],
        )?;
        tx.commit()
    }

    /// Write a fired alert's new state and, in one transaction, its deliveries.
    pub fn record_server_alert_fire(
        &self,
        id: &str,
        owner: &str,
        record: &str,
        events: &[StoredEvent],
    ) -> rusqlite::Result<()> {
        self.record_logged_fire(id, owner, record, events, None)
            .map(|_| ())
    }

    /// `record_server_alert_fire`, with the fire also logged as an event the owner's
    /// agent can read back and be woken for (ADR-0061), in the same transaction. How
    /// the event's delivery stands is returned.
    pub fn record_logged_fire(
        &self,
        id: &str,
        owner: &str,
        record: &str,
        events: &[StoredEvent],
        logged: Option<&NewEvent>,
    ) -> rusqlite::Result<Option<String>> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        tx.execute(
            "INSERT OR REPLACE INTO server_alerts (id, owner, record_json) VALUES (?1, ?2, ?3)",
            params![id, owner, record],
        )?;
        for e in events {
            tx.execute(
                "INSERT INTO server_alert_events (id, alert_id, body, created_at, device)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![e.id, e.alert_id, e.body, e.created_at, e.device],
            )?;
        }
        let delivery = match logged {
            Some(e) => Some(insert_event(&tx, e, chrono::Utc::now().timestamp())?),
            None => None,
        };
        tx.commit()?;
        Ok(delivery)
    }

    /// The events of `owner` after `after`, oldest first, at most `limit`; and the
    /// lowest number still kept, if any is.
    pub fn events_after(
        &self,
        owner: &str,
        after: i64,
        limit: i64,
    ) -> rusqlite::Result<(Vec<LoggedEvent>, Option<i64>)> {
        let conn = self.conn();
        let oldest: Option<i64> = conn.query_row(
            "SELECT MIN(seq) FROM events WHERE owner = ?1",
            params![owner],
            |r| r.get(0),
        )?;
        let mut stmt = conn.prepare(&format!(
            "SELECT {EVENT_COLUMNS} FROM events WHERE owner = ?1 AND seq > ?2 ORDER BY seq LIMIT ?3"
        ))?;
        let rows = stmt.query_map(params![owner, after, limit], logged_event)?;
        Ok((rows.collect::<rusqlite::Result<_>>()?, oldest))
    }

    /// One page of `owner`'s log for a reader at `after`: the events, how many are kept
    /// after its place, and the highest number given. Fewer kept than were numbered
    /// after it means that some are gone. Read as one, in one transaction:
    /// an event written between three separate reads would make the count and the
    /// number disagree, and the reader would be told that events are gone when none is.
    pub fn events_page(
        &self,
        owner: &str,
        after: i64,
        limit: i64,
    ) -> rusqlite::Result<(Vec<LoggedEvent>, i64, i64)> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let last: Option<i64> = tx
            .query_row(
                "SELECT last_seq FROM event_counters WHERE owner = ?1",
                params![owner],
                |r| r.get(0),
            )
            .optional()?;
        let kept: i64 = tx.query_row(
            "SELECT COUNT(*) FROM events WHERE owner = ?1 AND seq > ?2",
            params![owner, after],
            |r| r.get(0),
        )?;
        let events = {
            let mut stmt = tx.prepare(&format!(
                "SELECT {EVENT_COLUMNS} FROM events WHERE owner = ?1 AND seq > ?2 ORDER BY seq LIMIT ?3"
            ))?;
            let rows = stmt.query_map(params![owner, after, limit], logged_event)?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };
        tx.commit()?;
        Ok((events, kept, last.unwrap_or(0)))
    }

    /// The highest number `owner` was ever given, kept or not.
    pub fn last_event_seq(&self, owner: &str) -> rusqlite::Result<i64> {
        let last: Option<i64> = self
            .conn()
            .query_row(
                "SELECT last_seq FROM event_counters WHERE owner = ?1",
                params![owner],
                |r| r.get(0),
            )
            .optional()?;
        Ok(last.unwrap_or(0))
    }

    /// Wake-ups whose next attempt is due at `now`, the longest due first.
    pub fn due_events(&self, now: i64, limit: i64) -> rusqlite::Result<Vec<LoggedEvent>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(&format!(
            "SELECT {EVENT_COLUMNS} FROM events
             WHERE delivery = ?1 AND next_attempt_at <= ?2
             ORDER BY next_attempt_at, created_at, seq LIMIT ?3"
        ))?;
        let rows = stmt.query_map(params![DELIVERY_WAITING, now, limit], logged_event)?;
        rows.collect()
    }

    /// Record how a wake-up went: its state, the rounds tried, and when the next is due.
    pub fn set_event_delivery(
        &self,
        owner: &str,
        seq: i64,
        delivery: &str,
        attempts: i64,
        next_attempt_at: Option<i64>,
    ) -> rusqlite::Result<()> {
        self.conn().execute(
            "UPDATE events SET delivery = ?3, attempts = ?4, next_attempt_at = ?5
             WHERE owner = ?1 AND seq = ?2",
            params![owner, seq, delivery, attempts, next_attempt_at],
        )?;
        Ok(())
    }

    /// Give up the wake-ups of events made before `cutoff` (unix seconds): what they
    /// tell is no longer news. The events stay in the log, marked failed.
    pub fn fail_waiting_events_before(&self, cutoff: i64) -> rusqlite::Result<usize> {
        self.conn().execute(
            "UPDATE events SET delivery = ?1, next_attempt_at = NULL
             WHERE delivery = ?2 AND created_at < ?3",
            params![DELIVERY_FAILED, DELIVERY_WAITING, cutoff],
        )
    }

    /// Give up every waiting wake-up of owners other than `keep`: nobody is there to
    /// receive them. `None` gives up all.
    pub fn fail_waiting_events_except(&self, keep: Option<&str>) -> rusqlite::Result<usize> {
        self.conn().execute(
            "UPDATE events SET delivery = ?1, next_attempt_at = NULL
             WHERE delivery = ?2 AND (?3 IS NULL OR owner <> ?3)",
            params![DELIVERY_FAILED, DELIVERY_WAITING, keep],
        )
    }

    /// What the log needs done now and then, whoever writes to it: give up the wake-ups
    /// that are no longer news, and drop the events past their keep.
    pub fn tidy_events(&self, now: i64) -> rusqlite::Result<()> {
        self.fail_waiting_events_before(now - EVENT_NEWS_SECS)?;
        self.sweep_events(now)?;
        Ok(())
    }

    /// Drop events past `EVENT_TTL_SECS`, for owners who log nothing new. Not one whose
    /// wake-up still waits; `tidy_events` gives those up first.
    pub fn sweep_events(&self, now: i64) -> rusqlite::Result<usize> {
        self.conn().execute(
            "DELETE FROM events WHERE created_at < ?1 AND delivery <> ?2",
            params![now - EVENT_TTL_SECS, DELIVERY_WAITING],
        )
    }

    /// Write setups and the entries their logs gained, in one transaction (ADR-0059).
    /// A log entry is only ever inserted: one that exists already fails the write.
    pub fn save_setups(&self, setups: &[StoredSetup]) -> rusqlite::Result<()> {
        self.save_setups_logging(setups, &[])
    }

    /// `save_setups`, with what the server just decided logged as events (ADR-0061)
    /// in the same transaction as the entries that say it.
    pub fn save_setups_logging(
        &self,
        setups: &[StoredSetup],
        events: &[NewEvent],
    ) -> rusqlite::Result<()> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        for s in setups {
            tx.execute(
                "INSERT OR REPLACE INTO setups (id, owner, record) VALUES (?1, ?2, ?3)",
                params![s.id, s.owner, s.record],
            )?;
            for (seq, body) in &s.revisions {
                tx.execute(
                    "INSERT INTO setup_revisions (setup_id, seq, body) VALUES (?1, ?2, ?3)",
                    params![s.id, seq, body],
                )?;
            }
        }
        for e in events {
            insert_event(&tx, e, chrono::Utc::now().timestamp())?;
        }
        tx.commit()
    }

    /// Every setup's JSON, with the bytes of its log.
    pub fn setups(&self) -> rusqlite::Result<Vec<(String, usize)>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT record, (SELECT COALESCE(SUM(LENGTH(CAST(body AS BLOB))), 0)
                             FROM setup_revisions WHERE setup_id = setups.id)
             FROM setups ORDER BY id",
        )?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get::<_, i64>(1)? as usize)))?;
        rows.collect()
    }

    /// The first entry of every setup's log, by the setup's id: what it was made with.
    pub fn first_setup_revisions(&self) -> rusqlite::Result<HashMap<String, String>> {
        let conn = self.conn();
        let mut stmt = conn.prepare("SELECT setup_id, body FROM setup_revisions WHERE seq = 1")?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
        rows.collect()
    }

    /// The log of one setup, oldest first.
    pub fn setup_revisions(&self, id: &str) -> rusqlite::Result<Vec<String>> {
        let conn = self.conn();
        let mut stmt =
            conn.prepare("SELECT body FROM setup_revisions WHERE setup_id = ?1 ORDER BY seq")?;
        let rows = stmt.query_map(params![id], |r| r.get(0))?;
        rows.collect()
    }

    /// The symbols named by a setup or a server alert, upper case, each once.
    pub fn watched_symbols(&self) -> rusqlite::Result<Vec<String>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT DISTINCT UPPER(symbol) FROM (
                 SELECT json_extract(record, '$.symbol') AS symbol FROM setups
                 UNION SELECT json_extract(record_json, '$.symbol') FROM server_alerts)
             WHERE symbol IS NOT NULL ORDER BY 1",
        )?;
        let rows = stmt.query_map([], |r| r.get(0))?;
        rows.collect()
    }

    /// Write rows of a futures series (ADR-0082); a row already there is replaced.
    pub fn save_futures_rows(
        &self,
        kind: &str,
        symbol: &str,
        period: &str,
        rows: &[(i64, f64)],
    ) -> rusqlite::Result<()> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        {
            let mut stmt = tx.prepare(
                "INSERT OR REPLACE INTO futures_series (kind, symbol, period, ts, value)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
            )?;
            for (ts, value) in rows {
                stmt.execute(params![kind, symbol, period, ts, value])?;
            }
        }
        tx.commit()
    }

    /// The rows of a futures series from `from` to `to`, both inclusive, oldest first,
    /// on a grid of `every` ms: those whose time is a multiple of it.
    pub fn futures_rows(
        &self,
        kind: &str,
        symbol: &str,
        period: &str,
        (from, to): (i64, i64),
        every: i64,
    ) -> rusqlite::Result<Vec<(i64, f64)>> {
        let conn = self.conn();
        let mut stmt = conn.prepare_cached(
            "SELECT ts, value FROM futures_series
             WHERE kind = ?1 AND symbol = ?2 AND period = ?3 AND ts BETWEEN ?4 AND ?5
               AND ts % ?6 = 0
             ORDER BY ts",
        )?;
        let rows = stmt.query_map(params![kind, symbol, period, from, to, every], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })?;
        rows.collect()
    }

    /// The time of the newest row of a futures series.
    pub fn last_futures_row(
        &self,
        kind: &str,
        symbol: &str,
        period: &str,
    ) -> rusqlite::Result<Option<i64>> {
        self.conn().query_row(
            "SELECT MAX(ts) FROM futures_series WHERE kind = ?1 AND symbol = ?2 AND period = ?3",
            params![kind, symbol, period],
            |r| r.get(0),
        )
    }

    /// Delete the rows of a futures series older than `before`, for every symbol; how
    /// many went. A symbol and period at a time, along the key: one delete over the
    /// whole table would scan it under the store's lock.
    pub fn forget_futures_rows(&self, kind: &str, before: i64) -> rusqlite::Result<usize> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let series: Vec<(String, String)> = tx
            .prepare("SELECT DISTINCT symbol, period FROM futures_series WHERE kind = ?1")?
            .query_map(params![kind], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        let mut gone = 0;
        for (symbol, period) in series {
            gone += tx.execute(
                "DELETE FROM futures_series
                 WHERE kind = ?1 AND symbol = ?2 AND period = ?3 AND ts < ?4",
                params![kind, symbol, period, before],
            )?;
        }
        tx.commit()?;
        Ok(gone)
    }

    /// Deliveries not finished, oldest first.
    pub fn server_alert_events(&self) -> rusqlite::Result<Vec<StoredEvent>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT id, alert_id, body, created_at, device FROM server_alert_events
             ORDER BY created_at",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(StoredEvent {
                id: r.get(0)?,
                alert_id: r.get(1)?,
                body: r.get(2)?,
                created_at: r.get(3)?,
                device: r.get(4)?,
            })
        })?;
        rows.collect()
    }

    /// Move a wake-up an older build left waiting, row `old_id` of the deliveries, into
    /// the event log as `event`, in one transaction. `created_at` is the old row's, so
    /// that the hour a wake-up is tried counts from its fire.
    pub fn carry_over_wake_up(
        &self,
        old_id: &str,
        event: &NewEvent,
        created_at: i64,
    ) -> rusqlite::Result<()> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        insert_event(&tx, event, created_at)?;
        tx.execute(
            "DELETE FROM server_alert_events WHERE id = ?1",
            params![old_id],
        )?;
        tx.commit()
    }

    pub fn delete_server_alert_event(&self, id: &str) -> rusqlite::Result<()> {
        self.conn()
            .execute("DELETE FROM server_alert_events WHERE id = ?1", params![id])?;
        Ok(())
    }

    /// Insert or replace a push device.
    pub fn save_push_device(&self, d: &StoredDevice) -> rusqlite::Result<()> {
        self.conn().execute(
            "INSERT OR REPLACE INTO push_devices (id, owner, endpoint, p256dh, auth, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![d.id, d.owner, d.endpoint, d.p256dh, d.auth, d.created_at],
        )?;
        Ok(())
    }

    pub fn push_devices(&self) -> rusqlite::Result<Vec<StoredDevice>> {
        let conn = self.conn();
        let mut stmt =
            conn.prepare("SELECT id, owner, endpoint, p256dh, auth, created_at FROM push_devices")?;
        let rows = stmt.query_map([], |r| {
            Ok(StoredDevice {
                id: r.get(0)?,
                owner: r.get(1)?,
                endpoint: r.get(2)?,
                p256dh: r.get(3)?,
                auth: r.get(4)?,
                created_at: r.get(5)?,
            })
        })?;
        rows.collect()
    }

    /// Delete a push device and whatever it still had to receive.
    pub fn delete_push_device(&self, id: &str) -> rusqlite::Result<()> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        tx.execute("DELETE FROM push_devices WHERE id = ?1", params![id])?;
        tx.execute(
            "DELETE FROM server_alert_events WHERE device = ?1",
            params![id],
        )?;
        tx.commit()
    }

    /// The setting `name`, set to `value` first if it has none. One statement decides,
    /// so two starts cannot each keep a different key.
    pub fn setting_or_insert(&self, name: &str, value: &str) -> rusqlite::Result<String> {
        let conn = self.conn();
        conn.execute(
            "INSERT OR IGNORE INTO server_settings (name, value) VALUES (?1, ?2)",
            params![name, value],
        )?;
        conn.query_row(
            "SELECT value FROM server_settings WHERE name = ?1",
            params![name],
            |r| r.get(0),
        )
    }

    /// Insert the user, or refresh the display name and login time of a known one.
    pub fn save_user(&self, id: &str, name: &str) -> rusqlite::Result<()> {
        self.conn().execute(
            "INSERT INTO users (id, name, created_at, last_login_at) VALUES (?1, ?2, ?3, ?3)
             ON CONFLICT (id) DO UPDATE SET
                 name = excluded.name, last_login_at = excluded.last_login_at",
            params![id, name, chrono::Utc::now().timestamp()],
        )?;
        Ok(())
    }

    /// Record that `id` received a token now: what keeps their server alerts alive,
    /// as `last_token_at` does for a client's (ADR-0044).
    pub fn mark_user_used(&self, id: &str) -> rusqlite::Result<()> {
        self.conn().execute(
            "UPDATE users SET last_token_at = ?2 WHERE id = ?1",
            params![id, chrono::Utc::now().timestamp()],
        )?;
        Ok(())
    }

    /// When each user last signed in or received a token, in unix seconds.
    pub fn user_activity(&self) -> rusqlite::Result<Vec<(String, i64)>> {
        let conn = self.conn();
        let mut stmt =
            conn.prepare("SELECT id, max(last_login_at, COALESCE(last_token_at, 0)) FROM users")?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
        rows.collect()
    }

    /// What the operator page shows of the store (ADR-0063): the `users` accounts that
    /// signed in last and the `clients` registered last, with counts of what each has,
    /// and totals. A fixed number of statements whatever the store holds, none per row
    /// of another table that is not found by an index. **Counts and times only:** no
    /// token, hash, record, document, endpoint or redirect is read.
    pub fn operator_summary(&self, users: usize, clients: usize) -> rusqlite::Result<StoreSummary> {
        let conn = self.conn();
        let count = |sql: &str| conn.query_row(sql, [], |r| r.get::<_, i64>(0));
        let mut families: HashMap<String, i64> = HashMap::new();
        let mut with_family: HashSet<String> = HashSet::new();
        {
            let mut stmt = conn.prepare(
                "SELECT user_id, client_id, COUNT(DISTINCT family) FROM refresh_tokens
                 GROUP BY user_id, client_id",
            )?;
            let rows = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, Option<String>>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)?,
                ))
            })?;
            for row in rows {
                let (user, client, n) = row?;
                if let Some(user) = user {
                    *families.entry(user).or_default() += n;
                }
                with_family.insert(client);
            }
        }
        let mut stmt = conn.prepare(
            "SELECT u.id, u.name, u.created_at, u.last_login_at, u.last_token_at,
                (SELECT COUNT(*) FROM workspace_docs d
                  WHERE d.user_id = u.id AND d.value IS NOT NULL),
                COALESCE((SELECT bytes FROM workspace_users w WHERE w.user_id = u.id), 0),
                (SELECT COUNT(*) FROM setups s WHERE s.owner = u.id),
                (SELECT COUNT(*) FROM server_alerts a WHERE a.owner = u.id),
                (SELECT COUNT(*) FROM push_devices p WHERE p.owner = u.id)
             FROM users u ORDER BY u.last_login_at DESC, u.id LIMIT ?1",
        )?;
        let shown_users = stmt
            .query_map([users as i64], |r| {
                let id: String = r.get(0)?;
                Ok(UserSummary {
                    authorisations: families.get(&id).copied().unwrap_or(0),
                    id,
                    name: r.get(1)?,
                    created_at: r.get(2)?,
                    last_login_at: r.get(3)?,
                    last_token_at: r.get(4)?,
                    workspace_docs: r.get(5)?,
                    workspace_bytes: r.get(6)?,
                    setups: r.get(7)?,
                    server_alerts: r.get(8)?,
                    push_devices: r.get(9)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut stmt = conn.prepare(
            "SELECT c.client_id, c.client_name, c.created_at, c.last_token_at,
                EXISTS (SELECT 1 FROM setups s WHERE s.owner = c.client_id)
             FROM oauth_clients c ORDER BY c.created_at DESC, c.client_id LIMIT ?1",
        )?;
        let shown_clients = stmt
            .query_map([clients as i64], |r| {
                let id: String = r.get(0)?;
                Ok(ClientSummary {
                    has_family: with_family.contains(&id),
                    id,
                    name: r.get(1)?,
                    created_at: r.get(2)?,
                    last_token_at: r.get(3)?,
                    owns_setups: r.get(4)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(StoreSummary {
            users_total: count("SELECT COUNT(*) FROM users")?,
            users: shown_users,
            clients_total: count("SELECT COUNT(*) FROM oauth_clients")?,
            clients: shown_clients,
            setups_total: count("SELECT COUNT(*) FROM setups")?,
            pending_deliveries: count("SELECT COUNT(*) FROM server_alert_events")?,
            schema_version: count("PRAGMA user_version")?,
        })
    }

    pub fn users(&self) -> rusqlite::Result<Vec<StoredUser>> {
        let conn = self.conn();
        let mut stmt = conn.prepare("SELECT id, name FROM users")?;
        let rows = stmt.query_map([], |r| {
            Ok(StoredUser {
                id: r.get(0)?,
                name: r.get(1)?,
            })
        })?;
        rows.collect()
    }

    pub fn save_session(&self, session: &StoredSession) -> rusqlite::Result<()> {
        self.conn().execute(
            "INSERT OR REPLACE INTO sessions (token_hash, user_id, created_at, expires_at)
             VALUES (?1, ?2, ?3, ?4)",
            params![
                session.token_hash,
                session.user_id,
                session.created_at,
                session.expires_at
            ],
        )?;
        Ok(())
    }

    pub fn delete_session(&self, token_hash: &str) -> rusqlite::Result<()> {
        self.conn().execute(
            "DELETE FROM sessions WHERE token_hash = ?1",
            params![token_hash],
        )?;
        Ok(())
    }

    /// The sessions still valid at `now`; expired ones are deleted.
    pub fn live_sessions(&self, now: i64) -> rusqlite::Result<Vec<StoredSession>> {
        let conn = self.conn();
        conn.execute("DELETE FROM sessions WHERE expires_at <= ?1", params![now])?;
        let mut stmt =
            conn.prepare("SELECT token_hash, user_id, created_at, expires_at FROM sessions")?;
        let rows = stmt.query_map([], |r| {
            Ok(StoredSession {
                token_hash: r.get(0)?,
                user_id: r.get(1)?,
                created_at: r.get(2)?,
                expires_at: r.get(3)?,
            })
        })?;
        rows.collect()
    }

    pub fn save_grant(&self, user_id: &str, client_id: &str) -> rusqlite::Result<()> {
        self.conn().execute(
            "INSERT OR REPLACE INTO client_grants (user_id, client_id, created_at)
             VALUES (?1, ?2, ?3)",
            params![user_id, client_id, chrono::Utc::now().timestamp()],
        )?;
        Ok(())
    }

    pub fn delete_grant(&self, user_id: &str, client_id: &str) -> rusqlite::Result<()> {
        self.conn().execute(
            "DELETE FROM client_grants WHERE user_id = ?1 AND client_id = ?2",
            params![user_id, client_id],
        )?;
        Ok(())
    }

    /// `(user, client)` approvals, oldest first. Those of clients no longer
    /// registered are deleted: a client id is never issued twice.
    pub fn grants(&self) -> rusqlite::Result<Vec<(String, String)>> {
        let conn = self.conn();
        conn.execute(
            "DELETE FROM client_grants WHERE client_id NOT IN (SELECT client_id FROM oauth_clients)",
            [],
        )?;
        let mut stmt = conn.prepare(
            "SELECT user_id, client_id FROM client_grants ORDER BY created_at, client_id",
        )?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
        rows.collect()
    }

    /// Move every script owned by an OAuth client to `user_id`; returns how many moved.
    /// A name the user already has stays with its client, as does the second of two
    /// clients' scripts with one name, so nothing is overwritten or deleted (ADR-0044).
    pub fn claim_waiting_scripts(&self, user_id: &str) -> rusqlite::Result<usize> {
        let conn = self.conn();
        let mut stmt = conn.prepare("SELECT DISTINCT user_id FROM user_indicators")?;
        let owners: Vec<String> = stmt
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        let mut moved = 0;
        for owner in owners.iter().filter(|o| is_client_id(o)) {
            moved += conn.execute(
                "UPDATE OR IGNORE user_indicators SET user_id = ?1 WHERE user_id = ?2",
                params![user_id, owner],
            )?;
        }
        Ok(moved)
    }

    /// What OAuth clients still own: from before sign-in, and out of everyone's reach
    /// until `CHARTGEN_CLAIM_OWNER` collects it. `owner` is that account, if one is named.
    pub fn waiting_rows(&self, owner: Option<&str>) -> rusqlite::Result<WaitingRows> {
        let conn = self.conn();
        let mut stmt = conn.prepare("SELECT user_id, name FROM user_indicators")?;
        let scripts: Vec<(String, String)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        let taken: HashSet<&str> = scripts
            .iter()
            .filter(|(o, _)| Some(o.as_str()) == owner)
            .map(|(_, name)| name.as_str())
            .collect();
        let waiting = || scripts.iter().filter(|(o, _)| is_client_id(o));
        let clients_in = |table: &str| -> rusqlite::Result<usize> {
            let mut stmt = conn.prepare(&format!("SELECT owner FROM {table}"))?;
            let owners: Vec<String> = stmt
                .query_map([], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            Ok(owners.iter().filter(|o| is_client_id(o)).count())
        };
        Ok(WaitingRows {
            scripts: waiting().count(),
            alerts: clients_in("server_alerts")?,
            devices: clients_in("push_devices")?,
            name_collisions: waiting()
                .filter(|(_, name)| taken.contains(name.as_str()))
                .count(),
        })
    }

    /// Apply `writes` for `user` and answer with what became of each, the documents
    /// changed since `since` other than those just stored, and the new cursor. Every
    /// statement names the user: this is the isolation between accounts (ADR-0050). One
    /// transaction, so a failure leaves nothing half done.
    pub fn workspace_sync(
        &self,
        user: &str,
        since: i64,
        writes: &[WorkspaceWrite],
        limits: &WorkspaceLimits,
    ) -> rusqlite::Result<WorkspaceSynced> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let now = chrono::Utc::now().timestamp();
        let (mut seq, mut bytes): (i64, i64) = tx
            .query_row(
                "SELECT seq, bytes FROM workspace_users WHERE user_id = ?1",
                params![user],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?
            .unwrap_or((0, 0));
        // A cursor from before this file was restored or the account emptied.
        let restored = since > seq;
        // A device with no cursor has nothing to delete, so it is told of no deletions.
        let with_tombstones = since > 0;
        let since = if restored { 0 } else { since };
        if !writes.is_empty() {
            tx.execute(
                "DELETE FROM workspace_docs
                 WHERE user_id = ?1 AND value IS NULL AND updated_at < ?2",
                params![user, now - WORKSPACE_TOMBSTONE_SECS],
            )?;
        }
        let mut docs: i64 = tx.query_row(
            "SELECT COUNT(*) FROM workspace_docs WHERE user_id = ?1 AND value IS NOT NULL",
            params![user],
            |r| r.get(0),
        )?;
        let mut total: i64 = tx.query_row(
            "SELECT COALESCE(SUM(bytes), 0) FROM workspace_users",
            [],
            |r| r.get(0),
        )?;
        let mut outcomes = Vec::with_capacity(writes.len());
        let mut stored = HashSet::new();
        for write in writes {
            let current: Option<(Option<String>, i64)> = tx
                .query_row(
                    "SELECT value, version FROM workspace_docs WHERE user_id = ?1 AND key = ?2",
                    params![user, write.key],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            let (value, version) = current.unwrap_or((None, 0));
            // Already so, as a retry after a lost answer or another tab's same write is.
            if value == write.value {
                stored.insert(write.key.as_str());
                outcomes.push(WorkspaceOutcome::Stored { version });
                continue;
            }
            if write.base_version != version {
                outcomes.push(WorkspaceOutcome::Conflict { version, value });
                continue;
            }
            let new_len = write.value.as_ref().map_or(0, String::len);
            if new_len > limits.doc_bytes {
                outcomes.push(WorkspaceOutcome::TooLarge);
                continue;
            }
            let delta = new_len as i64 - value.as_ref().map_or(0, String::len) as i64;
            let docs_delta = i64::from(write.value.is_some()) - i64::from(value.is_some());
            // The last tenth of the total is for accounts already here, so that a file
            // filling up with new accounts leaves those working for a while yet.
            let room = if docs == 0 {
                limits.total_bytes - limits.total_bytes / 10
            } else {
                limits.total_bytes
            };
            if (delta > 0 && (bytes + delta > limits.user_bytes || total + delta > room))
                || (docs_delta > 0 && docs >= limits.user_docs)
            {
                outcomes.push(WorkspaceOutcome::OverQuota);
                continue;
            }
            seq += 1;
            bytes += delta;
            total += delta;
            docs += docs_delta;
            tx.execute(
                "INSERT INTO workspace_docs (user_id, key, value, version, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT (user_id, key) DO UPDATE SET
                     value = excluded.value, version = excluded.version,
                     updated_at = excluded.updated_at",
                params![user, write.key, write.value, seq, now],
            )?;
            stored.insert(write.key.as_str());
            outcomes.push(WorkspaceOutcome::Stored { version: seq });
        }
        tx.execute(
            "INSERT INTO workspace_users (user_id, seq, bytes) VALUES (?1, ?2, ?3)
             ON CONFLICT (user_id) DO UPDATE SET seq = excluded.seq, bytes = excluded.bytes",
            params![user, seq, bytes],
        )?;
        if !writes.is_empty() {
            tx.execute(
                "DELETE FROM workspace_docs
                 WHERE user_id = ?1 AND value IS NULL AND version NOT IN (
                     SELECT version FROM workspace_docs
                     WHERE user_id = ?1 AND value IS NULL
                     ORDER BY version DESC LIMIT ?2)",
                params![user, limits.user_tombstones],
            )?;
        }
        let changes = {
            let mut stmt = tx.prepare(
                "SELECT key, value, version FROM workspace_docs
                 WHERE user_id = ?1 AND version > ?2 AND (?3 OR value IS NOT NULL)
                 ORDER BY version",
            )?;
            let rows = stmt.query_map(params![user, since, with_tombstones], |r| {
                Ok(WorkspaceDoc {
                    key: r.get(0)?,
                    value: r.get(1)?,
                    version: r.get(2)?,
                })
            })?;
            rows.filter(|d| {
                d.as_ref()
                    .map_or(true, |d| !stored.contains(d.key.as_str()))
            })
            .collect::<rusqlite::Result<Vec<_>>>()?
        };
        tx.commit()?;
        Ok(WorkspaceSynced {
            outcomes,
            changes,
            cursor: seq,
            restored,
        })
    }
}

/// Create `path`'s directory if missing (0700) and the file (0600) before
/// SQLite opens it, and tighten the file if it already exists. An existing
/// directory is not ours to change: `CHARTGEN_DB` may sit directly in `/tmp`.
fn restrict(path: &Path) {
    let dir = path.parent().filter(|d| !d.as_os_str().is_empty());
    #[cfg(not(unix))]
    if let Some(dir) = dir {
        let _ = std::fs::create_dir_all(dir);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
        if let Some(dir) = dir {
            let _ = std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(dir);
        }
        let _ = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(path);
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
}

/// `CHARTGEN_DB`, else `~/.chartgen/chartgen.db`.
pub fn db_path() -> PathBuf {
    // `var_os`, as the debug guard in `global()` reads it: a path that is not Unicode is
    // still the one asked for, never a reason to fall back to the default.
    if let Some(p) = std::env::var_os("CHARTGEN_DB") {
        return PathBuf::from(p);
    }
    let home = std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .unwrap_or_else(|_| ".".to_string());
    PathBuf::from(home).join(".chartgen").join("chartgen.db")
}

/// The headlines published from ?1 to ?2 that one of the sources ?3 (a JSON list of ids;
/// NULL: any) carried, each with its carriers. `news_item_sources` is asked by its primary
/// key, for each headline in the window: never read whole.
#[cfg(feature = "news")]
const NEWS_ITEMS_SQL: &str =
    "SELECT url, source, outlet, kind, language, title, published, from_updated,
            first_seen, categories, coins, author,
            (SELECT json_group_array(json_object('source', source,
                        'language', language, 'categories', json(categories),
                        'first_seen', first_seen))
             FROM (SELECT * FROM news_item_sources s WHERE s.url = news_items.url
                   ORDER BY first_seen, source))
     FROM news_items WHERE published BETWEEN ?1 AND ?2
       AND (?3 IS NULL OR EXISTS (SELECT 1 FROM news_item_sources s
            WHERE s.url = news_items.url
              AND s.source IN (SELECT value FROM json_each(?3))))
     ORDER BY published DESC";

/// The record of the news (ADR-0088), in the store's `news_items` and `news_feeds`.
#[cfg(feature = "news")]
impl chartgen_news::Store for Store {
    fn save_items(&self, items: &[chartgen_news::Recorded]) -> Result<usize, String> {
        let mut conn = self.conn();
        let saved = (|| {
            let tx = conn.transaction()?;
            let mut new = 0;
            {
                let mut stmt = tx.prepare(
                    "INSERT OR IGNORE INTO news_items
                         (url, source, outlet, kind, language, title, published, from_updated,
                          first_seen, categories, coins, author)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
                )?;
                for i in items {
                    let categories = serde_json::to_string(&i.categories).unwrap_or_default();
                    tx.execute(
                        "INSERT OR IGNORE INTO news_item_sources
                             (url, source, first_seen, language, categories)
                         VALUES (?1, ?2, ?3, ?4, ?5)",
                        params![i.url, i.source, i.first_seen, i.language, categories],
                    )?;
                    new += stmt.execute(params![
                        i.url,
                        i.source,
                        i.outlet,
                        i.kind,
                        i.language,
                        i.title,
                        i.published,
                        i.from_updated,
                        i.first_seen,
                        serde_json::to_string(&i.categories).unwrap_or_default(),
                        serde_json::to_string(&i.coins).unwrap_or_default(),
                        i.author,
                    ])?;
                }
            }
            tx.commit()?;
            Ok::<_, rusqlite::Error>(new)
        })();
        saved.map_err(|e| e.to_string())
    }

    fn items(
        &self,
        from: i64,
        to: i64,
        sources: Option<&[String]>,
    ) -> Result<Vec<chartgen_news::Recorded>, String> {
        // The ids as one JSON parameter; none, every source.
        let sources = sources.map(|s| serde_json::to_string(s).unwrap_or_default());
        let conn = self.conn();
        let read = (|| {
            let mut stmt = conn.prepare_cached(NEWS_ITEMS_SQL)?;
            let list = |text: String| serde_json::from_str(&text).unwrap_or_default();
            let rows = stmt.query_map(params![from, to, sources], |r| {
                Ok(chartgen_news::Recorded {
                    url: r.get(0)?,
                    source: r.get(1)?,
                    carriers: serde_json::from_str(&r.get::<_, String>(12)?).unwrap_or_default(),
                    outlet: r.get(2)?,
                    kind: r.get(3)?,
                    language: r.get(4)?,
                    title: r.get(5)?,
                    published: r.get(6)?,
                    from_updated: r.get(7)?,
                    first_seen: r.get(8)?,
                    categories: list(r.get(9)?),
                    coins: list(r.get(10)?),
                    author: r.get(11)?,
                })
            })?;
            rows.collect::<rusqlite::Result<Vec<_>>>()
        })();
        read.map_err(|e| e.to_string())
    }

    fn forget_items(&self, before: i64) -> Result<usize, String> {
        let mut conn = self.conn();
        let gone = (|| {
            let tx = conn.transaction()?;
            tx.execute(
                "DELETE FROM news_item_sources WHERE url IN
                     (SELECT url FROM news_items WHERE published < ?1)",
                params![before],
            )?;
            let gone = tx.execute(
                "DELETE FROM news_items WHERE published < ?1",
                params![before],
            )?;
            tx.commit()?;
            Ok::<_, rusqlite::Error>(gone)
        })();
        gone.map_err(|e| e.to_string())
    }

    fn feeds(&self) -> Result<Vec<chartgen_news::FeedState>, String> {
        let conn = self.conn();
        let read = (|| {
            let mut stmt = conn.prepare(
                "SELECT id, url, name, etag, last_modified, last_success, last_error,
                        failing_since, failures, next_attempt, kept_days
                 FROM news_feeds ORDER BY id",
            )?;
            let rows = stmt.query_map([], |r| {
                Ok(chartgen_news::FeedState {
                    id: r.get(0)?,
                    url: r.get(1)?,
                    name: r.get(2)?,
                    etag: r.get(3)?,
                    last_modified: r.get(4)?,
                    last_success: r.get(5)?,
                    last_error: r.get(6)?,
                    failing_since: r.get(7)?,
                    failures: r.get(8)?,
                    next_attempt: r.get(9)?,
                    kept_days: r.get(10)?,
                })
            })?;
            rows.collect::<rusqlite::Result<Vec<_>>>()
        })();
        read.map_err(|e| e.to_string())
    }

    fn save_feed(&self, f: &chartgen_news::FeedState) -> Result<(), String> {
        self.conn()
            .execute(
                "INSERT OR REPLACE INTO news_feeds
                     (id, url, name, etag, last_modified, last_success, last_error,
                      failing_since, failures, next_attempt, kept_days)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
                params![
                    f.id,
                    f.url,
                    f.name,
                    f.etag,
                    f.last_modified,
                    f.last_success,
                    f.last_error,
                    f.failing_since,
                    f.failures,
                    f.next_attempt,
                    f.kept_days
                ],
            )
            .map(|_| ())
            .map_err(|e| e.to_string())
    }
}

#[cfg(all(test, feature = "news"))]
mod news_tests {
    use super::*;
    use chartgen_news::{Carrier, FeedState, Recorded, Store as _};

    fn headline(url: &str, published: i64) -> Recorded {
        Recorded {
            url: url.into(),
            source: "outlet".into(),
            carriers: vec![Carrier {
                source: "outlet".into(),
                language: "en".into(),
                categories: vec!["Markets".into()],
                first_seen: published + 60,
            }],
            outlet: "Outlet".into(),
            kind: "rss".into(),
            language: "en".into(),
            title: "Bitcoin and Ether slide".into(),
            published,
            from_updated: published % 2 == 1,
            first_seen: published + 60,
            categories: vec!["Markets".into()],
            coins: vec!["BTC".into(), "ETH".into()],
            author: (published % 2 == 0).then(|| "Example Wire".into()),
        }
    }

    #[test]
    fn asking_for_some_sources_headlines_never_reads_every_carrier() {
        let store = Store::in_memory().unwrap();
        let conn = store.conn();
        let mut stmt = conn
            .prepare(&format!("EXPLAIN QUERY PLAN {NEWS_ITEMS_SQL}"))
            .unwrap();
        let plan: Vec<String> = stmt
            .query_map(params![0, 1, "[\"outlet\"]"], |r| r.get(3))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        // The window by its index, and each table of carriers by its key (`SEARCH`): a
        // `SCAN` of one is a read of every row there is.
        assert!(
            plan.iter()
                .any(|p| p.contains("news_items USING INDEX news_items_published")),
            "{plan:#?}"
        );
        assert!(
            plan.iter()
                .any(|p| p == "SEARCH s USING PRIMARY KEY (url=? AND source=?)"),
            "{plan:#?}"
        );
        assert!(
            !plan
                .iter()
                .any(|p| p.starts_with("SCAN s") || p.starts_with("SCAN news_item")),
            "{plan:#?}"
        );
    }

    #[test]
    fn the_news_is_recorded_once_and_survives_a_restart() {
        let dir = crate::test_dir::new("news_store");
        let path = dir.join("chartgen.db");
        let feed = FeedState {
            id: "outlet".into(),
            url: "https://outlet.example/rss".into(),
            name: "Outlet".into(),
            etag: Some("\"v1\"".into()),
            last_success: Some(1_000),
            failures: 2,
            failing_since: Some(900),
            last_error: Some("HTTP 503".into()),
            next_attempt: 1_600,
            kept_days: 365,
            ..FeedState::default()
        };
        {
            let store = Store::open(&path).unwrap();
            let items = [
                headline("https://a.example/1", 100),
                headline("https://a.example/2", 201),
            ];
            assert_eq!(store.save_items(&items).unwrap(), 2);
            // A link recorded already is left as it was, and gains the source that carried
            // it too.
            let mut again = headline("https://a.example/1", 300);
            again.title = "Edited".into();
            again.source = "other".into();
            again.categories = vec!["Solana".into()];
            assert_eq!(store.save_items(&[again]).unwrap(), 0);
            store.save_feed(&feed).unwrap();
        }
        let store = Store::open(&path).unwrap();
        let mut first = headline("https://a.example/1", 100);
        // The other source, with its own categories for it.
        first.carriers.push(Carrier {
            source: "other".into(),
            language: "en".into(),
            categories: vec!["Solana".into()],
            first_seen: 360,
        });
        assert_eq!(
            store.items(0, 1_000, None).unwrap(),
            [headline("https://a.example/2", 201), first]
        );
        assert_eq!(store.items(150, 1_000, None).unwrap().len(), 1);
        assert_eq!(store.feeds().unwrap(), [feed]);
        assert_eq!(store.forget_items(150).unwrap(), 1);
        assert_eq!(store.items(0, 1_000, None).unwrap().len(), 1);
    }

    /// How long a week's read (`get_news` with `hours: 168`) holds the store's lock, on a
    /// week of about 820 headlines a day, a tenth of them carried by a second source.
    /// `cargo test --release --lib -- --ignored a_weeks_read --nocapture`
    #[test]
    #[ignore]
    fn a_weeks_read_of_the_record_is_quick() {
        let dir = crate::test_dir::new("news_week");
        let store = Store::open(&dir.join("chartgen.db")).unwrap();
        let now = 1_800_000_000;
        let rows: Vec<Recorded> = (0..5_740)
            .map(|i| {
                let mut r = headline(
                    &format!("https://outlet{}.example/news/{i}", i % 29),
                    now - i * 105,
                );
                r.source = format!("source-{}", i % 29);
                r.title = format!("A headline of about the usual length, number {i}");
                r
            })
            .collect();
        store.save_items(&rows).unwrap();
        let again: Vec<Recorded> = rows
            .iter()
            .step_by(10)
            .map(|r| Recorded {
                source: "second".into(),
                ..r.clone()
            })
            .collect();
        store.save_items(&again).unwrap();
        let one = ["source-3".to_string()];
        let four: Vec<String> = (0..4).map(|i| format!("source-{i}")).collect();
        for (what, sources, rows) in [
            ("every source", None, 5_740),
            ("four sources", Some(&four[..]), 792),
            ("one source", Some(&one[..]), 198),
        ] {
            let mut times = Vec::new();
            for _ in 0..20 {
                let at = std::time::Instant::now();
                let got = store.items(now - 168 * 3600, now, sources).unwrap();
                times.push(at.elapsed());
                assert_eq!(got.len(), rows, "{what}");
            }
            times.sort();
            eprintln!(
                "a week's read of {what}: median {:?}, slowest {:?}",
                times[times.len() / 2],
                times[times.len() - 1]
            );
        }
        // A recorder's write of one feed's 30 items, for comparison.
        let batch: Vec<Recorded> = rows.iter().take(30).cloned().collect();
        let at = std::time::Instant::now();
        store.save_items(&batch).unwrap();
        eprintln!("a feed's write of 30 known headlines: {:?}", at.elapsed());
    }
}

static STORE: OnceLock<Option<Store>> = OnceLock::new();

/// The process-wide store at `path`, opened (and migrated) on first use;
/// later calls return that same store whatever `path` they pass. `None`
/// (logged once) when it cannot be opened.
pub fn open_global(path: &Path) -> Option<&'static Store> {
    STORE
        .get_or_init(|| match Store::open(path) {
            Ok(s) => Some(s),
            Err(e) => {
                eprintln!("[store] cannot open {}: {e}", path.display());
                None
            }
        })
        .as_ref()
}

/// Whether asking for the store may open it. Only `main` says so, and no test runs
/// `main`: a test that reaches code asking for the store must not open, and migrate,
/// the developer's own `~/.chartgen/chartgen.db`.
static OPENS_ON_DEMAND: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Let `global()` open the store at `db_path()` when it is first asked for. For the
/// start of a real process.
pub fn open_on_demand() {
    OPENS_ON_DEMAND.store(true, std::sync::atomic::Ordering::Relaxed);
}

/// Make the process-wide store one that lives in memory and touches no file, for a
/// replay server (ADR-0059). At startup, before anything asks for the store; false if
/// a store was opened already, or this one could not be.
pub fn open_global_in_memory() -> bool {
    let mut ours = false;
    STORE.get_or_init(|| {
        ours = true;
        Store::in_memory().ok()
    });
    ours && STORE.get().is_some_and(Option::is_some)
}

/// The process-wide store: the one at `db_path()`, opened on first use, in a process
/// that called `open_on_demand()`. Anywhere else, only a store that `open_global`
/// already opened, and never a file of its own choosing.
///
/// A debug build without `CHARTGEN_DB` opens none: it is a developer's or an agent's
/// run, and the default path is the developer's own `~/.chartgen/chartgen.db`, which it
/// would migrate. It runs without a store and says so once.
pub fn global() -> Option<&'static Store> {
    if OPENS_ON_DEMAND.load(std::sync::atomic::Ordering::Relaxed) {
        if cfg!(debug_assertions) && std::env::var_os("CHARTGEN_DB").is_none() {
            return STORE
                .get_or_init(|| {
                    eprintln!("[store] a debug build opens no store without CHARTGEN_DB, as it would migrate {}. Set CHARTGEN_DB to a throwaway file, e.g. target/dev.db; running without a store.", db_path().display());
                    None
                })
                .as_ref();
        }
        return open_global(&db_path());
    }
    STORE.get().and_then(Option::as_ref)
}

#[cfg(test)]
mod operator_summary_tests {
    use super::*;

    /// A store with two accounts, three clients and something of every kind the page
    /// counts, each row carrying a value that must never be read.
    fn planted() -> Store {
        let store = Store::in_memory().unwrap();
        store
            .conn()
            .execute_batch(
                "INSERT INTO users VALUES ('github:1000001', 'Ann', 10, 50, 60);
                 INSERT INTO users VALUES ('google:2000002', 'Bob', 20, 40, NULL);
                 INSERT INTO oauth_clients (client_id, redirect_uris, created_at, last_token_at, client_name)
                   VALUES ('client-old', '[\"https://secret-redirect.example/cb\"]', 1, NULL, NULL),
                          ('client-mid', '[]', 2, 30, 'An agent'),
                          ('client-new', '[]', 3, NULL, 'Newest');
                 INSERT INTO workspace_docs VALUES ('github:1000001', 'k1', 'SECRET-BODY', 1, 1),
                                                   ('github:1000001', 'k2', NULL, 2, 2);
                 INSERT INTO workspace_users VALUES ('github:1000001', 2, 11);
                 INSERT INTO setups VALUES ('s1', 'github:1000001', '{\"thesis\":\"SECRET-THESIS\"}'),
                                           ('s2', 'github:1000001', '{}'),
                                           ('s3', 'client-mid', '{}');
                 INSERT INTO server_alerts VALUES ('a1', 'google:2000002', '{\"webhook_url\":\"https://secret-hook.example\"}');
                 INSERT INTO server_alert_events (id, alert_id, body, created_at) VALUES ('e1', 'a1', 'SECRET-EVENT', 1);
                 INSERT INTO push_devices VALUES ('d1', 'github:1000001', 'https://secret-push.example', 'k', 'a', 1);
                 INSERT INTO refresh_tokens (token_hash, family, seq, client_id, user_id, created_at)
                   VALUES ('SECRET-HASH-1', 'f1', 1, 'client-mid', 'github:1000001', 1),
                          ('SECRET-HASH-2', 'f1', 2, 'client-mid', 'github:1000001', 2),
                          ('SECRET-HASH-3', 'f2', 1, 'client-new', 'github:1000001', 3);",
            )
            .unwrap();
        store
    }

    #[test]
    fn the_operator_summary_counts_what_each_account_and_client_has() {
        let summary = planted().operator_summary(200, 50).unwrap();
        assert_eq!(summary.users_total, 2);
        assert_eq!(
            summary.users,
            [
                UserSummary {
                    id: "github:1000001".into(),
                    name: "Ann".into(),
                    created_at: 10,
                    last_login_at: 50,
                    last_token_at: Some(60),
                    workspace_docs: 1,
                    workspace_bytes: 11,
                    setups: 2,
                    server_alerts: 0,
                    authorisations: 2,
                    push_devices: 1,
                },
                UserSummary {
                    id: "google:2000002".into(),
                    name: "Bob".into(),
                    created_at: 20,
                    last_login_at: 40,
                    last_token_at: None,
                    workspace_docs: 0,
                    workspace_bytes: 0,
                    setups: 0,
                    server_alerts: 1,
                    authorisations: 0,
                    push_devices: 0,
                },
            ]
        );
        assert_eq!(summary.clients_total, 3);
        let clients: Vec<_> = summary
            .clients
            .iter()
            .map(|c| {
                (
                    c.id.as_str(),
                    c.name.as_deref(),
                    c.has_family,
                    c.owns_setups,
                )
            })
            .collect();
        assert_eq!(
            clients,
            [
                ("client-new", Some("Newest"), true, false),
                ("client-mid", Some("An agent"), true, true),
                ("client-old", None, false, false),
            ]
        );
        assert_eq!(summary.setups_total, 3);
        assert_eq!(summary.pending_deliveries, 1);
        assert_eq!(summary.schema_version, MIGRATIONS.len() as i64);
    }

    #[test]
    fn the_operator_summary_shows_the_newest_only_and_still_counts_all() {
        let summary = planted().operator_summary(1, 2).unwrap();
        assert_eq!(summary.users_total, 2);
        assert_eq!(summary.users.len(), 1);
        assert_eq!(summary.users[0].id, "github:1000001");
        assert_eq!(summary.clients_total, 3);
        assert_eq!(summary.clients.len(), 2);
    }

    #[test]
    fn the_operator_summary_carries_nothing_that_is_secret_or_content() {
        let text = format!("{:?}", planted().operator_summary(200, 50).unwrap());
        for planted in ["SECRET", "secret-", "thesis", "webhook"] {
            assert!(!text.contains(planted), "{planted} in {text}");
        }
    }
}
