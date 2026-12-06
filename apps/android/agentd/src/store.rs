//! SQLite persistence (WAL) for sessions, frames, projections, messages and
//! pending requests.
//!
//! Every write is best-effort: the in-memory session stays authoritative for a
//! live turn, and a database failure is logged instead of killing the agent.
//! On startup `Hub` restores rows and marks previously-running turns as
//! interrupted rather than pretending they can continue.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Mutex;

use anyhow::Context;
use rusqlite::{Connection, params};
use serde_json::Value;

use crate::session::Frame;

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS sessions (
    id          TEXT PRIMARY KEY,
    title       TEXT NOT NULL,
    created     INTEGER NOT NULL,
    updated     INTEGER NOT NULL,
    running     INTEGER NOT NULL DEFAULT 0,
    usage_in    INTEGER NOT NULL DEFAULT 0,
    usage_out   INTEGER NOT NULL DEFAULT 0,
    build_fixed INTEGER NOT NULL DEFAULT 0,
    build_runs  INTEGER NOT NULL DEFAULT 0,
    task_id     TEXT NOT NULL DEFAULT '',
    kind        TEXT NOT NULL DEFAULT 'chat',
    parent_id   TEXT NOT NULL DEFAULT '',
    archived    INTEGER NOT NULL DEFAULT 0,
    deleted_at  INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE IF NOT EXISTS frames (
    session_id TEXT NOT NULL,
    seq        INTEGER NOT NULL,
    kind       TEXT NOT NULL,
    data       TEXT NOT NULL,
    ts         INTEGER NOT NULL,
    PRIMARY KEY (session_id, seq)
);

CREATE TABLE IF NOT EXISTS projections (
    session_id TEXT NOT NULL,
    key        TEXT NOT NULL,
    value      TEXT NOT NULL,
    PRIMARY KEY (session_id, key)
);

CREATE TABLE IF NOT EXISTS messages (
    session_id TEXT NOT NULL,
    idx        INTEGER NOT NULL,
    payload    TEXT NOT NULL,
    PRIMARY KEY (session_id, idx)
);

CREATE TABLE IF NOT EXISTS pending (
    session_id TEXT NOT NULL,
    pending_id TEXT NOT NULL,
    kind       TEXT NOT NULL,
    data       TEXT NOT NULL,
    created    INTEGER NOT NULL,
    PRIMARY KEY (session_id, pending_id)
);

CREATE TABLE IF NOT EXISTS memories (
    id          TEXT PRIMARY KEY,
    scope       TEXT NOT NULL DEFAULT 'global',
    text        TEXT NOT NULL,
    status      TEXT NOT NULL DEFAULT 'candidate',
    source_session TEXT NOT NULL DEFAULT '',
    confidence  REAL NOT NULL DEFAULT 0.5,
    created     INTEGER NOT NULL,
    updated     INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS audit (
    id         TEXT PRIMARY KEY,
    actor      TEXT NOT NULL,
    action     TEXT NOT NULL,
    target     TEXT NOT NULL,
    before     TEXT NOT NULL DEFAULT '',
    after      TEXT NOT NULL DEFAULT '',
    created    INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS schedules (    id         TEXT PRIMARY KEY,
    text       TEXT NOT NULL,
    next_at    INTEGER NOT NULL,
    every_secs INTEGER NOT NULL DEFAULT 0,
    enabled    INTEGER NOT NULL DEFAULT 1,
    created    INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE IF NOT EXISTS meta (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS captures (
    id        TEXT PRIMARY KEY,
    kind      TEXT NOT NULL,
    text      TEXT NOT NULL,
    source    TEXT NOT NULL,
    file_path TEXT NOT NULL DEFAULT '',
    width     INTEGER NOT NULL DEFAULT 0,
    height    INTEGER NOT NULL DEFAULT 0,
    mime      TEXT NOT NULL DEFAULT '',
    bytes     INTEGER NOT NULL DEFAULT 0,
    created   INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS tasks (
    id          TEXT PRIMARY KEY,
    goal        TEXT NOT NULL,
    status      TEXT NOT NULL,
    capture_ids TEXT NOT NULL DEFAULT '[]',
    executor    TEXT NOT NULL DEFAULT 'local',
    session_id  TEXT NOT NULL DEFAULT '',
    result      TEXT NOT NULL DEFAULT '',
    deadline_at INTEGER NOT NULL DEFAULT 0,
    max_steps   INTEGER NOT NULL DEFAULT 0,
    steps       INTEGER NOT NULL DEFAULT 0,
    artifacts   TEXT NOT NULL DEFAULT '[]',
    attempts    INTEGER NOT NULL DEFAULT 0,
    retry_at    INTEGER NOT NULL DEFAULT 0,
    parent_session_id TEXT NOT NULL DEFAULT '',
    created     INTEGER NOT NULL,
    updated     INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS todos (
    id         TEXT PRIMARY KEY,
    scope      TEXT NOT NULL,
    session_id TEXT NOT NULL DEFAULT '',
    text       TEXT NOT NULL,
    status     TEXT NOT NULL DEFAULT 'todo',
    by_user    INTEGER NOT NULL DEFAULT 0,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    due_at     INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS todos_scope ON todos(scope, session_id, updated_at);

CREATE TABLE IF NOT EXISTS plans (
    id             TEXT PRIMARY KEY,
    text           TEXT NOT NULL,
    section        TEXT NOT NULL DEFAULT 'planned',
    note           TEXT NOT NULL DEFAULT '',
    invalidated_reason TEXT NOT NULL DEFAULT '',
    source_session TEXT NOT NULL DEFAULT '',
    created_at     INTEGER NOT NULL,
    updated_at     INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS machines (
    id         TEXT PRIMARY KEY,
    name       TEXT NOT NULL,
    hosts_json TEXT NOT NULL DEFAULT '[]',
    user       TEXT NOT NULL DEFAULT '',
    key_ref    TEXT NOT NULL DEFAULT '',
    password_ref TEXT NOT NULL DEFAULT '',
    platform   TEXT NOT NULL DEFAULT '',
    shell      TEXT NOT NULL DEFAULT '',
    ordinal    INTEGER NOT NULL DEFAULT 0,
    created_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS session_steps (
    session_id TEXT NOT NULL,
    idx        INTEGER NOT NULL,
    text       TEXT NOT NULL,
    status     TEXT NOT NULL DEFAULT 'todo',
    updated_at INTEGER NOT NULL,
    PRIMARY KEY (session_id, idx)
);

CREATE TABLE IF NOT EXISTS prompt_queue (
    seq         INTEGER PRIMARY KEY AUTOINCREMENT,
    id          TEXT NOT NULL UNIQUE,
    session_id  TEXT NOT NULL,
    text        TEXT NOT NULL,
    rpc_id      TEXT NOT NULL,
    images      TEXT NOT NULL DEFAULT '[]',
    attachments TEXT NOT NULL DEFAULT '[]',
    created_at  INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS prompt_queue_session_seq ON prompt_queue(session_id, seq);
"#;

#[derive(Clone, Debug)]
pub struct Capture {
    pub id: String,
    pub kind: String,
    pub text: String,
    pub source: String,
    /// Path to the stored bytes. New rows use a path relative to the data dir
    /// (`attachments/<uuid>.jpg`); older rows may still hold an absolute path
    /// or a `content://` URI.
    pub file_path: String,
    pub width: u32,
    pub height: u32,
    pub mime: String,
    pub bytes: u64,
    pub created: u64,
}

#[derive(Clone, Debug)]
pub struct Task {
    pub id: String,
    pub goal: String,
    pub status: String,
    pub capture_ids: Vec<String>,
    pub executor: String,
    pub session_id: String,
    pub result: String,
    pub deadline_at: u64,
    pub max_steps: u64,
    pub steps: u64,
    pub artifacts: Vec<String>,
    pub attempts: u64,
    pub retry_at: u64,
    pub parent_session_id: String,
    pub created: u64,
    pub updated: u64,
}

#[derive(Clone, Debug)]
pub struct Todo {
    pub id: String,
    pub scope: String,
    pub session_id: String,
    pub text: String,
    pub status: String,
    pub by_user: bool,
    pub created_at: u64,
    pub updated_at: u64,
    pub due_at: u64,
}

#[derive(Clone, Debug)]
pub struct QueuedPrompt {
    pub id: String,
    pub session_id: String,
    pub text: String,
    pub rpc_id: String,
    pub images: Vec<String>,
    pub attachments: Vec<Value>,
    pub created_at: u64,
}

#[derive(Clone, Debug)]
pub struct Plan {
    pub id: String,
    pub text: String,
    pub section: String,
    pub note: String,
    pub invalidated_reason: String,
    pub source_session: String,
    pub created_at: u64,
    pub updated_at: u64,
}

#[derive(Clone, Debug)]
pub struct SessionStep {
    pub session_id: String,
    pub idx: i64,
    pub text: String,
    pub status: String,
    pub updated_at: u64,
}

#[derive(Clone, Debug)]
pub struct StoredMachine {
    pub id: String,
    pub name: String,
    pub hosts_json: String,
    pub user: String,
    pub key_ref: String,
    pub password_ref: String,
    pub platform: String,
    pub shell: String,
    pub ordinal: i64,
    pub created_at: u64,
}

#[derive(Clone, Debug)]
pub struct StoredSession {
    pub id: String,
    pub title: String,
    pub created: u64,
    pub updated: u64,
    pub running: bool,
    pub usage_in: u64,
    pub usage_out: u64,
    pub build_fixed: bool,
    pub build_runs: u32,
    pub task_id: String,
    pub pinned: bool,
    pub kind: String,
    pub parent_id: String,
    pub archived: bool,
    pub deleted_at: u64,
}

#[derive(Clone, Debug)]
pub struct MemoryEntry {
    pub id: String,
    pub scope: String,
    pub text: String,
    pub status: String,
    pub source_session: String,
    pub confidence: f64,
    pub created: u64,
    pub updated: u64,
}

#[derive(Clone, Debug)]
pub struct AuditEntry {
    pub id: String,
    pub actor: String,
    pub action: String,
    pub target: String,
    pub before: String,
    pub after: String,
    pub created: u64,
}

#[derive(Clone, Debug)]
pub struct StoredSchedule {
    pub id: String,
    pub text: String,
    pub next_at: u64,
    pub every_secs: u64,
    pub enabled: bool,
}

pub struct Store {
    db: Mutex<Connection>,
    root: std::path::PathBuf,
}

fn warn<T>(result: rusqlite::Result<T>, what: &str) {
    if let Err(error) = result {
        log::warn!("store {what} failed: {error}");
    }
}

fn migrate_todos(db: &Connection) {
    let migrated: Option<String> = db
        .query_row(
            "SELECT value FROM meta WHERE key = 'todos.migrated.v1'",
            [],
            |row| row.get(0),
        )
        .ok();
    if migrated.is_some() {
        return;
    }
    let Ok(mut statement) = db.prepare(
        "SELECT id, scope, session_id, text, status, by_user, created_at, updated_at
         FROM todos ORDER BY created_at ASC",
    ) else {
        return;
    };
    let rows = statement.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, String>(3)?,
            row.get::<_, String>(4)?,
            row.get::<_, u64>(6)?,
            row.get::<_, u64>(7)?,
        ))
    });
    let mut next_index: HashMap<String, i64> = HashMap::new();
    if let Ok(rows) = rows {
        for row in rows.flatten() {
            let (_id, scope, session_id, text, status, created_at, updated_at) = row;
            if scope == "global" {
                let section = match status.as_str() {
                    "done" => "done",
                    "doing" => "doing",
                    _ => "planned",
                };
                let _ = db.execute(
                    "INSERT OR IGNORE INTO plans
                     (id, text, section, note, source_session, created_at, updated_at)
                     VALUES (?1, ?2, ?3, '', '', ?4, ?5)",
                    params![
                        format!("plan_{}", &uuid::Uuid::new_v4().simple().to_string()[..10]),
                        text,
                        section,
                        created_at,
                        updated_at
                    ],
                );
            } else if !session_id.is_empty() {
                let index = next_index.entry(session_id.clone()).or_insert(0);
                let status = if status == "done" { "done" } else { "todo" };
                let _ = db.execute(
                    "INSERT OR IGNORE INTO session_steps (session_id, idx, text, status, updated_at)
                     VALUES (?1, ?2, ?3, ?4, ?5)",
                    params![session_id, *index, text, status, updated_at],
                );
                *index += 1;
            }
        }
    }
    let _ = db.execute(
        "INSERT OR REPLACE INTO meta (key, value) VALUES ('todos.migrated.v1', '1')",
        [],
    );
}

impl Store {
    pub fn open(dir: &str) -> anyhow::Result<Self> {
        std::fs::create_dir_all(dir).with_context(|| format!("create data dir {dir}"))?;
        let path = Path::new(dir).join("agent.db");
        let db = Connection::open(&path)
            .with_context(|| format!("open sqlite database {}", path.display()))?;
        let mode: String = db.query_row("PRAGMA journal_mode=WAL", [], |row| row.get(0))?;
        db.pragma_update(None, "synchronous", "NORMAL")?;
        db.pragma_update(None, "foreign_keys", "ON")?;
        db.execute_batch(SCHEMA)?;
        // Migration for databases created before machine-level passwords.
        let _ = db.execute(
            "ALTER TABLE machines ADD COLUMN password_ref TEXT NOT NULL DEFAULT ''",
            [],
        );
        let _ = db.execute(
            "ALTER TABLE machines ADD COLUMN platform TEXT NOT NULL DEFAULT ''",
            [],
        );
        let _ = db.execute(
            "ALTER TABLE machines ADD COLUMN shell TEXT NOT NULL DEFAULT ''",
            [],
        );
        // Migration for databases created before tasks existed.
        let _ = db.execute(
            "ALTER TABLE sessions ADD COLUMN task_id TEXT NOT NULL DEFAULT ''",
            [],
        );
        let _ = db.execute(
            "ALTER TABLE sessions ADD COLUMN pinned INTEGER NOT NULL DEFAULT 0",
            [],
        );
        let _ = db.execute(
            "ALTER TABLE sessions ADD COLUMN kind TEXT NOT NULL DEFAULT 'chat'",
            [],
        );
        let _ = db.execute(
            "ALTER TABLE sessions ADD COLUMN parent_id TEXT NOT NULL DEFAULT ''",
            [],
        );
        let _ = db.execute(
            "ALTER TABLE sessions ADD COLUMN archived INTEGER NOT NULL DEFAULT 0",
            [],
        );
        let _ = db.execute(
            "ALTER TABLE sessions ADD COLUMN deleted_at INTEGER NOT NULL DEFAULT 0",
            [],
        );
        let _ = db.execute(
            "ALTER TABLE plans ADD COLUMN invalidated_reason TEXT NOT NULL DEFAULT ''",
            [],
        );
        let _ = db.execute(
            "ALTER TABLE tasks ADD COLUMN parent_session_id TEXT NOT NULL DEFAULT ''",
            [],
        );
        let _ = db.execute(
            "ALTER TABLE tasks ADD COLUMN attempts INTEGER NOT NULL DEFAULT 0",
            [],
        );
        let _ = db.execute(
            "ALTER TABLE tasks ADD COLUMN retry_at INTEGER NOT NULL DEFAULT 0",
            [],
        );
        let _ = db.execute(
            "ALTER TABLE tasks ADD COLUMN deadline_at INTEGER NOT NULL DEFAULT 0",
            [],
        );
        let _ = db.execute(
            "ALTER TABLE tasks ADD COLUMN max_steps INTEGER NOT NULL DEFAULT 0",
            [],
        );
        let _ = db.execute(
            "ALTER TABLE tasks ADD COLUMN steps INTEGER NOT NULL DEFAULT 0",
            [],
        );
        let _ = db.execute(
            "ALTER TABLE tasks ADD COLUMN artifacts TEXT NOT NULL DEFAULT '[]'",
            [],
        );
        // Image attachment metadata (width/height/mime/bytes) for captures.
        let _ = db.execute(
            "ALTER TABLE captures ADD COLUMN width INTEGER NOT NULL DEFAULT 0",
            [],
        );
        let _ = db.execute(
            "ALTER TABLE captures ADD COLUMN height INTEGER NOT NULL DEFAULT 0",
            [],
        );
        let _ = db.execute(
            "ALTER TABLE captures ADD COLUMN mime TEXT NOT NULL DEFAULT ''",
            [],
        );
        let _ = db.execute(
            "ALTER TABLE captures ADD COLUMN bytes INTEGER NOT NULL DEFAULT 0",
            [],
        );
        log::info!("sqlite ready at {} (journal={mode})", path.display());
        migrate_todos(&db);
        Ok(Self { db: Mutex::new(db), root: std::path::PathBuf::from(dir) })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Resolves a stored path. Relative paths are anchored at the data dir;
    /// legacy absolute paths and `content://` URIs are returned untouched so
    /// callers can fail gracefully.
    pub fn resolve_file(&self, stored: &str) -> std::path::PathBuf {
        if stored.starts_with("content://") || stored.starts_with("file://") {
            return std::path::PathBuf::from(stored);
        }
        let path = Path::new(stored);
        if path.is_absolute() {
            path.to_path_buf()
        } else {
            self.root.join(path)
        }
    }

    /// Converts a stored path to a data-dir-relative path when possible.
    /// Returns `None` for external URIs and for paths outside the data dir.
    pub fn public_path(&self, stored: &str) -> Option<String> {
        if stored.trim().is_empty()
            || stored.starts_with("content://")
            || stored.starts_with("file://")
        {
            return None;
        }
        let path = Path::new(stored);
        if path.is_absolute() {
            let relative = path.strip_prefix(&self.root).ok()?;
            let text = relative.to_string_lossy().replace('\\', "/");
            (!text.is_empty()).then_some(text)
        } else {
            let text = stored.replace('\\', "/");
            let safe = text
                .split('/')
                .all(|part| !part.is_empty() && part != "." && part != "..");
            safe.then_some(text)
        }
    }

    /// Deletes files that belong to the managed attachment directory. Absolute
    /// paths, `content://` URIs and anything outside `attachments/` are ignored.
    pub fn delete_attachment_files(&self, paths: &[String]) {
        for stored in paths {
            let Some(relative) = self.public_path(stored) else { continue };
            if !relative.starts_with("attachments/") || relative.contains("..") {
                continue;
            }
            let path = self.root.join(&relative);
            match std::fs::remove_file(&path) {
                Ok(()) => log::info!("deleted attachment {}", path.display()),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    log::warn!("failed to delete attachment {}: {error}", path.display())
                }
            }
        }
    }

    /// True when any persisted frame still references the relative attachment.
    pub fn attachment_referenced(&self, relative: &str) -> bool {
        let needle = format!("%\"path\":\"{}\"%", relative);
        let db = self.db.lock().unwrap();
        db.query_row(
            "SELECT EXISTS(SELECT 1 FROM frames WHERE data LIKE ?1)",
            params![needle],
            |row| row.get::<_, i64>(0),
        )
        .map(|found| found != 0)
        .unwrap_or(false)
    }

    pub fn delete_frames(&self, session_id: &str, seqs: &[u64]) {
        if seqs.is_empty() {
            return;
        }
        let db = self.db.lock().unwrap();
        for seq in seqs {
            warn(
                db.execute(
                    "DELETE FROM frames WHERE session_id = ?1 AND seq = ?2",
                    params![session_id, *seq as i64],
                ),
                "delete_frame",
            );
        }
    }

    pub fn insert_session(&self, session: &StoredSession) {
        let db = self.db.lock().unwrap();
        warn(
            db.execute(
                "INSERT OR REPLACE INTO sessions
                 (id, title, created, updated, running, usage_in, usage_out, build_fixed, build_runs, task_id, pinned, kind, parent_id, archived, deleted_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)",
                params![
                    session.id,
                    session.title,
                    session.created,
                    session.updated,
                    session.running as i64,
                    session.usage_in,
                    session.usage_out,
                    session.build_fixed as i64,
                    session.build_runs,
                    session.task_id,
                    session.pinned as i64,
                    session.kind,
                    session.parent_id,
                    session.archived as i64,
                    session.deleted_at as i64,
                ],
            ),
            "insert_session",
        );
    }

    pub fn append_frame(&self, session_id: &str, frame: &Frame) {
        let data = serde_json::to_string(&frame.data).unwrap_or_else(|_| "null".into());
        let db = self.db.lock().unwrap();
        warn(
            db.execute(
                "INSERT OR REPLACE INTO frames (session_id, seq, kind, data, ts)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![session_id, frame.seq, frame.kind, data, frame.ts],
            ),
            "append_frame",
        );
        warn(
            db.execute(
                "UPDATE sessions SET updated = ?2 WHERE id = ?1",
                params![session_id, frame.ts],
            ),
            "touch_session",
        );
    }

    pub fn save_title(&self, session_id: &str, title: &str) {
        let db = self.db.lock().unwrap();
        warn(
            db.execute(
                "UPDATE sessions SET title = ?2 WHERE id = ?1",
                params![session_id, title],
            ),
            "save_title",
        );
    }

    pub fn save_running(&self, session_id: &str, running: bool) {
        let db = self.db.lock().unwrap();
        warn(
            db.execute(
                "UPDATE sessions SET running = ?2 WHERE id = ?1",
                params![session_id, running as i64],
            ),
            "save_running",
        );
    }

    pub fn save_usage(&self, session_id: &str, usage_in: u64, usage_out: u64) {
        let db = self.db.lock().unwrap();
        warn(
            db.execute(
                "UPDATE sessions SET usage_in = ?2, usage_out = ?3 WHERE id = ?1",
                params![session_id, usage_in, usage_out],
            ),
            "save_usage",
        );
    }

    pub fn save_build_state(&self, session_id: &str, fixed: bool, runs: u32) {
        let db = self.db.lock().unwrap();
        warn(
            db.execute(
                "UPDATE sessions SET build_fixed = ?2, build_runs = ?3 WHERE id = ?1",
                params![session_id, fixed as i64, runs],
            ),
            "save_build_state",
        );
    }

    pub fn save_projection(&self, session_id: &str, key: &str, value: &Value) {
        let text = serde_json::to_string(value).unwrap_or_else(|_| "null".into());
        let db = self.db.lock().unwrap();
        warn(
            db.execute(
                "INSERT OR REPLACE INTO projections (session_id, key, value)
                 VALUES (?1, ?2, ?3)",
                params![session_id, key, text],
            ),
            "save_projection",
        );
    }

    pub fn append_message(&self, session_id: &str, idx: usize, message: &Value) {
        let text = serde_json::to_string(message).unwrap_or_else(|_| "null".into());
        let db = self.db.lock().unwrap();
        warn(
            db.execute(
                "INSERT OR REPLACE INTO messages (session_id, idx, payload)
                 VALUES (?1, ?2, ?3)",
                params![session_id, idx as i64, text],
            ),
            "append_message",
        );
    }

    pub fn save_pending(&self, session_id: &str, pending_id: &str, kind: &str, data: &Value) {
        let text = serde_json::to_string(data).unwrap_or_else(|_| "null".into());
        let db = self.db.lock().unwrap();
        warn(
            db.execute(
                "INSERT OR REPLACE INTO pending (session_id, pending_id, kind, data, created)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![session_id, pending_id, kind, text, crate::session::now_ms()],
            ),
            "save_pending",
        );
    }

    pub fn delete_pending(&self, session_id: &str, pending_id: &str) {
        let db = self.db.lock().unwrap();
        warn(
            db.execute(
                "DELETE FROM pending WHERE session_id = ?1 AND pending_id = ?2",
                params![session_id, pending_id],
            ),
            "delete_pending",
        );
    }

    pub fn set_session_pinned(&self, session_id: &str, pinned: bool) {
        let db = self.db.lock().unwrap();
        warn(
            db.execute(
                "UPDATE sessions SET pinned = ?2 WHERE id = ?1",
                params![session_id, pinned as i64],
            ),
            "set_session_pinned",
        );
    }

    pub fn create_schedule(
        &self,
        id: &str,
        text: &str,
        next_at: u64,
        every_secs: u64,
        created: u64,
    ) {
        let db = self.db.lock().unwrap();
        warn(
            db.execute(
                "INSERT OR REPLACE INTO schedules (id, text, next_at, every_secs, enabled, created)
                 VALUES (?1, ?2, ?3, ?4, 1, ?5)",
                params![id, text, next_at as i64, every_secs as i64, created as i64],
            ),
            "create_schedule",
        );
    }

    pub fn schedules(&self) -> Vec<StoredSchedule> {
        let db = self.db.lock().unwrap();
        let mut statement = match db.prepare(
            "SELECT id, text, next_at, every_secs, enabled FROM schedules ORDER BY next_at ASC",
        ) {
            Ok(statement) => statement,
            Err(error) => {
                log::warn!("schedules prepare failed: {error}");
                return Vec::new();
            }
        };
        let rows = match statement.query_map([], |row| {
            Ok(StoredSchedule {
                id: row.get(0)?,
                text: row.get(1)?,
                next_at: row.get::<_, i64>(2)? as u64,
                every_secs: row.get::<_, i64>(3)? as u64,
                enabled: row.get::<_, i64>(4)? != 0,
            })
        }) {
            Ok(rows) => rows,
            Err(error) => {
                log::warn!("schedules query failed: {error}");
                return Vec::new();
            }
        };
        rows.flatten().collect()
    }

    pub fn due_schedules(&self, now: u64) -> Vec<StoredSchedule> {
        self.schedules()
            .into_iter()
            .filter(|schedule| schedule.enabled && schedule.next_at <= now)
            .collect()
    }

    pub fn advance_schedule(&self, id: &str, next_at: u64, enabled: bool) {
        let db = self.db.lock().unwrap();
        warn(
            db.execute(
                "UPDATE schedules SET next_at = ?2, enabled = ?3 WHERE id = ?1",
                params![id, next_at as i64, enabled as i64],
            ),
            "advance_schedule",
        );
    }

    pub fn enable_schedule(&self, id: &str, next_at: u64) {
        let db = self.db.lock().unwrap();
        warn(
            db.execute(
                "UPDATE schedules SET enabled = 1, next_at = ?2 WHERE id = ?1",
                params![id, next_at as i64],
            ),
            "enable_schedule",
        );
    }
    pub fn delete_schedule(&self, id: &str) {
        let db = self.db.lock().unwrap();
        warn(
            db.execute("DELETE FROM schedules WHERE id = ?1", params![id]),
            "delete_schedule",
        );
    }
    pub fn disable_schedule(&self, id: &str) {
        let db = self.db.lock().unwrap();
        warn(
            db.execute("UPDATE schedules SET enabled = 0 WHERE id = ?1", params![id]),
            "disable_schedule",
        );
    }

    /// Deletes every row owned by a session. Used to discard disposable repair
    /// sessions after their backup has been written.
    pub fn purge_session(&self, session_id: &str) {
        let db = self.db.lock().unwrap();
        for table in ["messages", "frames", "projections", "pending", "prompt_queue"] {
            warn(
                db.execute(
                    &format!("DELETE FROM {table} WHERE session_id = ?1"),
                    params![session_id],
                ),
                "purge_session_rows",
            );
        }
        warn(
            db.execute("DELETE FROM sessions WHERE id = ?1", params![session_id]),
            "purge_session",
        );
    }

    pub fn replace_messages(&self, session_id: &str, messages: &[Value]) {        let db = self.db.lock().unwrap();
        warn(
            db.execute("DELETE FROM messages WHERE session_id = ?1", params![session_id]),
            "clear_messages",
        );
        for (index, message) in messages.iter().enumerate() {
            let payload = serde_json::to_string(message).unwrap_or_else(|_| "null".into());
            warn(
                db.execute(
                    "INSERT OR REPLACE INTO messages (session_id, idx, payload)
                     VALUES (?1, ?2, ?3)",
                    params![session_id, index as i64, payload],
                ),
                "replace_message",
            );
        }
    }

    pub fn sessions(&self) -> Vec<StoredSession> {
        let db = self.db.lock().unwrap();
        let mut statement = match db.prepare(
            "SELECT id, title, created, updated, running, usage_in, usage_out,
                    build_fixed, build_runs, task_id, pinned, kind, parent_id, archived, deleted_at
             FROM sessions ORDER BY updated DESC",
        ) {
            Ok(statement) => statement,
            Err(error) => {
                log::warn!("store sessions prepare failed: {error}");
                return Vec::new();
            }
        };
        let rows = statement.query_map([], |row| {
            Ok(StoredSession {
                id: row.get(0)?,
                title: row.get(1)?,
                created: row.get(2)?,
                updated: row.get(3)?,
                running: row.get::<_, i64>(4)? != 0,
                usage_in: row.get(5)?,
                usage_out: row.get(6)?,
                build_fixed: row.get::<_, i64>(7)? != 0,
                build_runs: row.get(8)?,
                task_id: row.get(9)?,
                pinned: row.get::<_, i64>(10)? != 0,
                kind: row.get(11)?,
                parent_id: row.get(12)?,
                archived: row.get::<_, i64>(13)? != 0,
                deleted_at: row.get::<_, i64>(14)? as u64,
            })
        });
        match rows {
            Ok(rows) => rows.filter_map(Result::ok).collect(),
            Err(error) => {
                log::warn!("store sessions query failed: {error}");
                Vec::new()
            }
        }
    }

    pub fn frames(&self, session_id: &str) -> Vec<Frame> {
        let db = self.db.lock().unwrap();
        let mut statement = match db.prepare(
            "SELECT seq, kind, data, ts FROM frames WHERE session_id = ?1 ORDER BY seq ASC",
        ) {
            Ok(statement) => statement,
            Err(error) => {
                log::warn!("store frames prepare failed: {error}");
                return Vec::new();
            }
        };
        let rows = statement.query_map(params![session_id], |row| {
            let data: String = row.get(2)?;
            Ok(Frame {
                seq: row.get(0)?,
                kind: row.get(1)?,
                data: serde_json::from_str(&data).unwrap_or(Value::Null),
                ts: row.get(3)?,
            })
        });
        match rows {
            Ok(rows) => rows.filter_map(Result::ok).collect(),
            Err(error) => {
                log::warn!("store frames query failed: {error}");
                Vec::new()
            }
        }
    }

    pub fn projections(&self, session_id: &str) -> HashMap<String, Value> {
        let db = self.db.lock().unwrap();
        let mut map = HashMap::new();
        let mut statement =
            match db.prepare("SELECT key, value FROM projections WHERE session_id = ?1") {
                Ok(statement) => statement,
                Err(error) => {
                    log::warn!("store projections prepare failed: {error}");
                    return map;
                }
            };
        let rows = statement.query_map(params![session_id], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        });
        if let Ok(rows) = rows {
            for (key, value) in rows.flatten() {
                if let Ok(value) = serde_json::from_str(&value) {
                    map.insert(key, value);
                }
            }
        }
        map
    }

    pub fn messages(&self, session_id: &str) -> Vec<Value> {
        let db = self.db.lock().unwrap();
        let mut statement = match db.prepare(
            "SELECT payload FROM messages WHERE session_id = ?1 ORDER BY idx ASC",
        ) {
            Ok(statement) => statement,
            Err(error) => {
                log::warn!("store messages prepare failed: {error}");
                return Vec::new();
            }
        };
        let rows = statement.query_map(params![session_id], |row| row.get::<_, String>(0));
        match rows {
            Ok(rows) => rows
                .flatten()
                .filter_map(|payload| serde_json::from_str(&payload).ok())
                .collect(),
            Err(error) => {
                log::warn!("store messages query failed: {error}");
                Vec::new()
            }
        }
    }

    pub fn capture(&self, id: &str) -> Option<Capture> {
        let db = self.db.lock().unwrap();
        db.query_row(
            "SELECT id, kind, text, source, file_path, width, height, mime, bytes, created
             FROM captures WHERE id = ?1",
            params![id],
            |row| {
                Ok(Capture {
                    id: row.get(0)?,
                    kind: row.get(1)?,
                    text: row.get(2)?,
                    source: row.get(3)?,
                    file_path: row.get(4)?,
                    width: row.get::<_, i64>(5)? as u32,
                    height: row.get::<_, i64>(6)? as u32,
                    mime: row.get(7)?,
                    bytes: row.get::<_, i64>(8)? as u64,
                    created: row.get(9)?,
                })
            },
        )
        .ok()
    }

    pub fn machines(&self) -> Vec<StoredMachine> {
        let db = self.db.lock().unwrap();
        let mut statement = match db.prepare(
            "SELECT id, name, hosts_json, user, key_ref, password_ref, platform, shell, ordinal, created_at
             FROM machines ORDER BY ordinal ASC, created_at ASC",
        ) {
            Ok(statement) => statement,
            Err(_) => return Vec::new(),
        };
        let rows = statement.query_map([], |row| {
            Ok(StoredMachine {
                id: row.get(0)?,
                name: row.get(1)?,
                hosts_json: row.get(2)?,
                user: row.get(3)?,
                key_ref: row.get(4)?,
                password_ref: row.get(5)?,
                platform: row.get(6)?,
                shell: row.get(7)?,
                ordinal: row.get(8)?,
                created_at: row.get(9)?,
            })
        });
        rows.map(|rows| rows.flatten().collect()).unwrap_or_default()
    }

    pub fn upsert_machine(&self, machine: &StoredMachine) {
        let db = self.db.lock().unwrap();
        warn(
            db.execute(
                "INSERT INTO machines (id, name, hosts_json, user, key_ref, password_ref, platform, shell, ordinal, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
                 ON CONFLICT(id) DO UPDATE SET
                    name = excluded.name,
                    hosts_json = excluded.hosts_json,
                    user = excluded.user,
                    key_ref = excluded.key_ref,
                    password_ref = excluded.password_ref,
                    platform = excluded.platform,
                    shell = excluded.shell,
                    ordinal = excluded.ordinal",
                params![
                    machine.id,
                    machine.name,
                    machine.hosts_json,
                    machine.user,
                    machine.key_ref,
                    machine.password_ref,
                    machine.platform,
                    machine.shell,
                    machine.ordinal,
                    machine.created_at
                ],
            ),
            "upsert_machine",
        );
    }

    pub fn set_machine_runtime(&self, id: &str, platform: &str, shell: &str) {
        let db = self.db.lock().unwrap();
        warn(
            db.execute(
                "UPDATE machines SET platform = ?2, shell = ?3 WHERE id = ?1",
                params![id, platform, shell],
            ),
            "set_machine_runtime",
        );
    }
    pub fn delete_machine(&self, id: &str) {
        let db = self.db.lock().unwrap();
        warn(
            db.execute("DELETE FROM machines WHERE id = ?1", params![id]),
            "delete_machine",
        );
    }

    pub fn reorder_machines(&self, ids: &[String]) {
        let db = self.db.lock().unwrap();
        for (index, id) in ids.iter().enumerate() {
            warn(
                db.execute(
                    "UPDATE machines SET ordinal = ?2 WHERE id = ?1",
                    params![id, index as i64],
                ),
                "reorder_machines",
            );
        }
    }

    pub fn enqueue_prompt(
        &self,
        id: &str,
        session_id: &str,
        text: &str,
        rpc_id: &str,
        images: &[String],
        attachments: &[Value],
    ) {
        let db = self.db.lock().unwrap();
        let images = serde_json::to_string(images).unwrap_or_else(|_| "[]".into());
        let attachments = serde_json::to_string(attachments).unwrap_or_else(|_| "[]".into());
        warn(
            db.execute(
                "INSERT INTO prompt_queue
                 (id, session_id, text, rpc_id, images, attachments, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![id, session_id, text, rpc_id, images, attachments, crate::session::now_ms()],
            ),
            "enqueue_prompt",
        );
    }

    pub fn queued_prompts(&self, session_id: &str) -> Vec<QueuedPrompt> {
        let db = self.db.lock().unwrap();
        let mut statement = match db.prepare(
            "SELECT id, session_id, text, rpc_id, images, attachments, created_at
             FROM prompt_queue WHERE session_id = ?1 ORDER BY seq ASC",
        ) {
            Ok(statement) => statement,
            Err(error) => {
                log::warn!("queued_prompts prepare failed: {error}");
                return Vec::new();
            }
        };
        let rows = statement.query_map(params![session_id], |row| {
            Ok(QueuedPrompt {
                id: row.get(0)?,
                session_id: row.get(1)?,
                text: row.get(2)?,
                rpc_id: row.get(3)?,
                images: serde_json::from_str(&row.get::<_, String>(4)?).unwrap_or_default(),
                attachments: serde_json::from_str(&row.get::<_, String>(5)?).unwrap_or_default(),
                created_at: row.get::<_, i64>(6)? as u64,
            })
        });
        rows.map(|rows| rows.flatten().collect()).unwrap_or_default()
    }

    pub fn queued_prompt_count(&self, session_id: &str) -> usize {
        let db = self.db.lock().unwrap();
        db.query_row(
            "SELECT COUNT(*) FROM prompt_queue WHERE session_id = ?1",
            params![session_id],
            |row| row.get::<_, i64>(0),
        )
        .unwrap_or(0) as usize
    }

    pub fn delete_queued_prompt(&self, id: &str) {
        let db = self.db.lock().unwrap();
        warn(
            db.execute("DELETE FROM prompt_queue WHERE id = ?1", params![id]),
            "delete_queued_prompt",
        );
    }
    pub fn plans(&self) -> Vec<Plan> {
        let db = self.db.lock().unwrap();
        let mut statement = match db.prepare(
            "SELECT id, text, section, note, invalidated_reason, source_session, created_at, updated_at
             FROM plans ORDER BY updated_at DESC",
        ) {
            Ok(statement) => statement,
            Err(_) => return Vec::new(),
        };
        let rows = statement.query_map([], |row| {
            Ok(Plan {
                id: row.get(0)?,
                text: row.get(1)?,
                section: row.get(2)?,
                note: row.get(3)?,
                invalidated_reason: row.get(4)?,
                source_session: row.get(5)?,
                created_at: row.get(6)?,
                updated_at: row.get(7)?,
            })
        });
        rows.map(|rows| rows.flatten().collect()).unwrap_or_default()
    }

    pub fn insert_plan(&self, plan: &Plan) {
        let db = self.db.lock().unwrap();
        warn(
            db.execute(
                "INSERT OR REPLACE INTO plans
                 (id, text, section, note, source_session, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    plan.id,
                    plan.text,
                    plan.section,
                    plan.note,
                    plan.source_session,
                    plan.created_at,
                    plan.updated_at
                ],
            ),
            "insert_plan",
        );
    }

    pub fn delete_plan(&self, id: &str) {
        let db = self.db.lock().unwrap();
        warn(db.execute("DELETE FROM plans WHERE id = ?1", params![id]), "delete_plan");
    }
    pub fn set_plan_invalidated_reason(&self, id: &str, reason: &str) {
        let db = self.db.lock().unwrap();
        warn(
            db.execute(
                "UPDATE plans SET invalidated_reason = ?2, updated_at = ?3 WHERE id = ?1",
                params![id, reason, crate::session::now_ms()],
            ),
            "set_plan_invalidated_reason",
        );
    }
    pub fn update_plan(
        &self,
        id: &str,
        text: Option<&str>,
        section: Option<&str>,
        note: Option<&str>,
    ) -> bool {
        let db = self.db.lock().unwrap();
        matches!(
            db.execute(
                "UPDATE plans SET
                    text = COALESCE(?2, text),
                    section = COALESCE(?3, section),
                    note = COALESCE(?4, note),
                    invalidated_reason = CASE WHEN ?3 IS NOT NULL AND ?3 <> 'archived' THEN '' ELSE invalidated_reason END,
                    updated_at = ?5
                 WHERE id = ?1",
                params![id, text, section, note, crate::session::now_ms()],
            ),
            Ok(count) if count > 0
        )
    }

    pub fn steps(&self, session_id: &str) -> Vec<SessionStep> {
        let db = self.db.lock().unwrap();
        let mut statement = match db.prepare(
            "SELECT session_id, idx, text, status, updated_at
             FROM session_steps WHERE session_id = ?1 ORDER BY idx ASC",
        ) {
            Ok(statement) => statement,
            Err(_) => return Vec::new(),
        };
        let rows = statement.query_map(params![session_id], |row| {
            Ok(SessionStep {
                session_id: row.get(0)?,
                idx: row.get(1)?,
                text: row.get(2)?,
                status: row.get(3)?,
                updated_at: row.get(4)?,
            })
        });
        rows.map(|rows| rows.flatten().collect()).unwrap_or_default()
    }

    pub fn add_step(&self, session_id: &str, text: &str, status: &str) -> i64 {
        let db = self.db.lock().unwrap();
        let index: i64 = db
            .query_row(
                "SELECT COALESCE(MAX(idx) + 1, 0) FROM session_steps WHERE session_id = ?1",
                params![session_id],
                |row| row.get(0),
            )
            .unwrap_or(0);
        warn(
            db.execute(
                "INSERT INTO session_steps (session_id, idx, text, status, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![session_id, index, text, status, crate::session::now_ms()],
            ),
            "add_step",
        );
        index
    }

    pub fn update_step(
        &self,
        session_id: &str,
        index: i64,
        text: Option<&str>,
        status: Option<&str>,
    ) -> bool {
        let db = self.db.lock().unwrap();
        matches!(
            db.execute(
                "UPDATE session_steps SET
                    text = COALESCE(?3, text),
                    status = COALESCE(?4, status),
                    updated_at = ?5
                 WHERE session_id = ?1 AND idx = ?2",
                params![session_id, index, text, status, crate::session::now_ms()],
            ),
            Ok(count) if count > 0
        )
    }

    pub fn insert_todo(&self, todo: &Todo) {        let db = self.db.lock().unwrap();
        warn(
            db.execute(
                "INSERT OR REPLACE INTO todos
                 (id, scope, session_id, text, status, by_user, created_at, updated_at, due_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                params![
                    todo.id,
                    todo.scope,
                    todo.session_id,
                    todo.text,
                    todo.status,
                    todo.by_user as i64,
                    todo.created_at,
                    todo.updated_at,
                    todo.due_at,
                ],
            ),
            "insert_todo",
        );
    }

    pub fn update_todo(
        &self,
        id: &str,
        text: Option<&str>,
        status: Option<&str>,
        due_at: Option<u64>,
    ) -> bool {
        let db = self.db.lock().unwrap();
        let changed = db.execute(
            "UPDATE todos SET
                text = COALESCE(?2, text),
                status = COALESCE(?3, status),
                due_at = COALESCE(?4, due_at),
                updated_at = ?5
             WHERE id = ?1",
            params![
                id,
                text,
                status,
                due_at.map(|value| value as i64),
                crate::session::now_ms(),
            ],
        );
        matches!(changed, Ok(count) if count > 0)
    }

    pub fn todo(&self, id: &str) -> Option<Todo> {
        let db = self.db.lock().unwrap();
        db.query_row(
            "SELECT id, scope, session_id, text, status, by_user, created_at, updated_at, due_at
             FROM todos WHERE id = ?1",
            params![id],
            |row| {
                Ok(Todo {
                    id: row.get(0)?,
                    scope: row.get(1)?,
                    session_id: row.get(2)?,
                    text: row.get(3)?,
                    status: row.get(4)?,
                    by_user: row.get::<_, i64>(5)? != 0,
                    created_at: row.get(6)?,
                    updated_at: row.get(7)?,
                    due_at: row.get(8)?,
                })
            },
        )
        .ok()
    }

    /// Global todos plus todos owned by any of the supplied session ids.
    pub fn visible_todos(&self, session_ids: &[String]) -> Vec<Todo> {
        let db = self.db.lock().unwrap();
        let mut statement = match db.prepare(
            "SELECT id, scope, session_id, text, status, by_user, created_at, updated_at, due_at
             FROM todos ORDER BY created_at ASC",
        ) {
            Ok(statement) => statement,
            Err(error) => {
                log::warn!("store visible_todos prepare failed: {error}");
                return Vec::new();
            }
        };
        let rows = statement.query_map([], |row| {
            Ok(Todo {
                id: row.get(0)?,
                scope: row.get(1)?,
                session_id: row.get(2)?,
                text: row.get(3)?,
                status: row.get(4)?,
                by_user: row.get::<_, i64>(5)? != 0,
                created_at: row.get(6)?,
                updated_at: row.get(7)?,
                due_at: row.get(8)?,
            })
        });
        let mut todos = Vec::new();
        if let Ok(rows) = rows {
            for todo in rows.flatten() {
                if todo.scope == "global" || session_ids.iter().any(|id| id == &todo.session_id) {
                    todos.push(todo);
                }
            }
        }
        todos
    }

    pub fn insert_task(&self, task: &Task) {        let ids = serde_json::to_string(&task.capture_ids).unwrap_or_else(|_| "[]".into());
        let db = self.db.lock().unwrap();
        warn(
            db.execute(
                "INSERT OR REPLACE INTO tasks
                 (id, goal, status, capture_ids, executor, session_id, result, deadline_at, max_steps, steps, artifacts, attempts, retry_at, parent_session_id, created, updated)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)",
                params![
                    task.id,
                    task.goal,
                    task.status,
                    ids,
                    task.executor,
                    task.session_id,
                    task.result,
                    task.deadline_at,
                    task.max_steps,
                    task.steps,
                    serde_json::to_string(&task.artifacts).unwrap_or_else(|_| "[]".into()),
                    task.attempts,
                    task.retry_at,
                    task.parent_session_id,
                    task.created,
                    task.updated,
                ],
            ),
            "insert_task",
        );
    }

    fn read_task(row: &rusqlite::Row<'_>) -> rusqlite::Result<Task> {
        let ids: String = row.get(3)?;
        Ok(Task {
            id: row.get(0)?,
            goal: row.get(1)?,
            status: row.get(2)?,
            capture_ids: serde_json::from_str(&ids).unwrap_or_default(),
            executor: row.get(4)?,
            session_id: row.get(5)?,
            result: row.get(6)?,
            deadline_at: row.get(9)?,
            max_steps: row.get(10)?,
            steps: row.get(11)?,
            artifacts: {
                let raw: String = row.get(12)?;
                serde_json::from_str(&raw).unwrap_or_default()
            },
            created: row.get(7)?,
            updated: row.get(8)?,
            attempts: row.get(13)?,
            retry_at: row.get(14)?,
            parent_session_id: row.get(15)?,
        })
    }

    pub fn task(&self, id: &str) -> Option<Task> {
        let db = self.db.lock().unwrap();
        db.query_row(
            "SELECT id, goal, status, capture_ids, executor, session_id, result, created, updated, deadline_at, max_steps, steps, artifacts, attempts, retry_at, parent_session_id
             FROM tasks WHERE id = ?1",
            params![id],
            Self::read_task,
        )
        .ok()
    }

    /// Returns false when the task has already consumed all allowed tool calls.
    pub fn consume_step(&self, task_id: &str, max_steps: u64) -> bool {
        if max_steps == 0 {
            return true;
        }
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|value| value.as_millis() as u64)
            .unwrap_or(0);
        let db = self.db.lock().unwrap();
        match db.execute(
            "UPDATE tasks SET steps = steps + 1, updated = ?2 WHERE id = ?1 AND steps < ?3",
            params![task_id, now, max_steps],
        ) {
            Ok(changed) => changed > 0,
            Err(error) => {
                log::warn!("store consume_step failed: {error}");
                false
            }
        }
    }

    pub fn delete_task(&self, id: &str) -> bool {        let db = self.db.lock().unwrap();
        match db.execute(
            "DELETE FROM tasks WHERE id = ?1 AND status != 'running'",
            params![id],
        ) {
            Ok(changed) => changed > 0,
            Err(error) => {
                log::warn!("store delete_task failed: {error}");
                false
            }
        }
    }

    pub fn delete_capture(&self, id: &str) -> bool {
        let db = self.db.lock().unwrap();
        match db.execute("DELETE FROM captures WHERE id = ?1", params![id]) {
            Ok(changed) => changed > 0,
            Err(error) => {
                log::warn!("store delete_capture failed: {error}");
                false
            }
        }
    }

    pub fn tasks(&self, limit: usize) -> Vec<Task> {
        let db = self.db.lock().unwrap();
        let mut statement = match db.prepare(
            "SELECT id, goal, status, capture_ids, executor, session_id, result, created, updated, deadline_at, max_steps, steps, artifacts, attempts, retry_at, parent_session_id
             FROM tasks ORDER BY created DESC LIMIT ?1",
        ) {
            Ok(statement) => statement,
            Err(error) => {
                log::warn!("store tasks prepare failed: {error}");
                return Vec::new();
            }
        };
        let rows = statement.query_map(params![limit as i64], Self::read_task);
        match rows {
            Ok(rows) => rows.filter_map(Result::ok).collect(),
            Err(error) => {
                log::warn!("store tasks query failed: {error}");
                Vec::new()
            }
        }
    }

    pub fn update_task_running(&self, id: &str, session_id: &str) {
        let db = self.db.lock().unwrap();
        warn(
            db.execute(
                "UPDATE tasks SET status = 'running', session_id = ?2, attempts = attempts + 1, retry_at = 0, updated = ?3 WHERE id = ?1",
                params![id, session_id, crate::session::now_ms()],
            ),
            "update_task_running",
        );
    }

    pub fn set_task_artifacts(&self, id: &str, artifacts: &[String]) {
        let encoded = serde_json::to_string(artifacts).unwrap_or_else(|_| "[]".into());
        let db = self.db.lock().unwrap();
        warn(
            db.execute(
                "UPDATE tasks SET artifacts = ?2, updated = ?3 WHERE id = ?1",
                params![id, encoded, crate::session::now_ms()],
            ),
            "set_task_artifacts",
        );
    }

    pub fn set_task_retry(&self, id: &str, retry_at: u64) {
        let db = self.db.lock().unwrap();
        warn(
            db.execute(
                "UPDATE tasks SET retry_at = ?2, updated = ?3 WHERE id = ?1",
                params![id, retry_at as i64, crate::session::now_ms()],
            ),
            "set_task_retry",
        );
    }

    pub fn due_retry_tasks(&self, now: u64) -> Vec<Task> {
        let db = self.db.lock().unwrap();
        let mut statement = match db.prepare(
            "SELECT id, goal, status, capture_ids, executor, session_id, result, created, updated, deadline_at, max_steps, steps, artifacts, attempts, retry_at, parent_session_id
             FROM tasks WHERE retry_at > 0 AND retry_at <= ?1 AND status != 'running' ORDER BY retry_at ASC",
        ) {
            Ok(statement) => statement,
            Err(error) => {
                log::warn!("due_retry_tasks prepare failed: {error}");
                return Vec::new();
            }
        };
        let rows = statement.query_map(params![now as i64], Self::read_task);
        match rows {
            Ok(rows) => rows.filter_map(Result::ok).collect(),
            Err(error) => {
                log::warn!("due_retry_tasks query failed: {error}");
                Vec::new()
            }
        }
    }

    pub fn update_task_status(&self, id: &str, status: &str, result: &str) {        let db = self.db.lock().unwrap();
        warn(
            db.execute(
                "UPDATE tasks SET status = ?2, result = ?3, updated = ?4 WHERE id = ?1",
                params![id, status, result, crate::session::now_ms()],
            ),
            "update_task_status",
        );
    }

    pub fn set_session_kind(&self, session_id: &str, kind: &str) {
        let db = self.db.lock().unwrap();
        warn(
            db.execute(
                "UPDATE sessions SET kind = ?2 WHERE id = ?1",
                params![session_id, kind],
            ),
            "set_session_kind",
        );
    }

    pub fn set_session_archived(&self, session_id: &str, archived: bool) {        let db = self.db.lock().unwrap();
        warn(
            db.execute(
                "UPDATE sessions SET archived = ?2 WHERE id = ?1",
                params![session_id, archived as i64],
            ),
            "set_session_archived",
        );
    }

    pub fn set_session_deleted(&self, session_id: &str, deleted_at: u64) {
        let db = self.db.lock().unwrap();
        warn(
            db.execute(
                "UPDATE sessions SET deleted_at = ?2 WHERE id = ?1",
                params![session_id, deleted_at as i64],
            ),
            "set_session_deleted",
        );
    }

    pub fn insert_memory(
        &self,
        id: &str,
        scope: &str,
        text: &str,
        status: &str,
        source_session: &str,
        confidence: f64,
    ) {
        let now = crate::session::now_ms();
        let db = self.db.lock().unwrap();
        warn(
            db.execute(
                "INSERT OR REPLACE INTO memories
                 (id, scope, text, status, source_session, confidence, created, updated)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![
                    id,
                    scope,
                    text,
                    status,
                    source_session,
                    confidence,
                    now as i64,
                    now as i64
                ],
            ),
            "insert_memory",
        );
    }

    pub fn memories(&self, status: Option<&str>) -> Vec<MemoryEntry> {        let db = self.db.lock().unwrap();
        let (sql, args): (&str, Vec<String>) = match status {
            Some(value) => (
                "SELECT id, scope, text, status, source_session, confidence, created, updated
                 FROM memories WHERE status = ?1 ORDER BY updated DESC",
                vec![value.to_string()],
            ),
            None => (
                "SELECT id, scope, text, status, source_session, confidence, created, updated
                 FROM memories ORDER BY updated DESC",
                Vec::new(),
            ),
        };
        let mut statement = match db.prepare(sql) {
            Ok(statement) => statement,
            Err(error) => {
                log::warn!("memories prepare failed: {error}");
                return Vec::new();
            }
        };
        let rows = if args.is_empty() {
            statement.query_map([], Self::read_memory)
        } else {
            statement.query_map(params![args[0]], Self::read_memory)
        };
        match rows {
            Ok(rows) => rows.filter_map(Result::ok).collect(),
            Err(error) => {
                log::warn!("memories query failed: {error}");
                Vec::new()
            }
        }
    }

    pub fn search_memories(&self, query: &str, limit: usize) -> Vec<MemoryEntry> {
        let needle = query.trim().to_lowercase();
        self.memories(None)
            .into_iter()
            .filter(|memory| {
                needle.is_empty() || memory.text.to_lowercase().contains(&needle)
            })
            .take(limit.clamp(1, 50))
            .collect()
    }

    fn read_memory(row: &rusqlite::Row<'_>) -> rusqlite::Result<MemoryEntry> {
        Ok(MemoryEntry {
            id: row.get(0)?,
            scope: row.get(1)?,
            text: row.get(2)?,
            status: row.get(3)?,
            source_session: row.get(4)?,
            confidence: row.get(5)?,
            created: row.get::<_, i64>(6)? as u64,
            updated: row.get::<_, i64>(7)? as u64,
        })
    }

    pub fn set_memory_status(&self, id: &str, status: &str) {
        let db = self.db.lock().unwrap();
        warn(
            db.execute(
                "UPDATE memories SET status = ?2, updated = ?3 WHERE id = ?1",
                params![id, status, crate::session::now_ms() as i64],
            ),
            "set_memory_status",
        );
    }

    pub fn delete_memory(&self, id: &str) {
        let db = self.db.lock().unwrap();
        warn(
            db.execute("DELETE FROM memories WHERE id = ?1", params![id]),
            "delete_memory",
        );
    }

    /// Replaces the single session-scoped summary for a session.
    pub fn replace_session_memory(&self, id: &str, session_id: &str, text: &str) {
        let db = self.db.lock().unwrap();
        warn(
            db.execute(
                "DELETE FROM memories WHERE scope = 'session' AND source_session = ?1",
                params![session_id],
            ),
            "clear_session_memory",
        );
        let now = crate::session::now_ms();
        warn(
            db.execute(
                "INSERT OR REPLACE INTO memories
                 (id, scope, text, status, source_session, confidence, created, updated)
                 VALUES (?1, 'session', ?2, 'active', ?3, 0.7, ?4, ?4)",
                params![id, text, session_id, now as i64],
            ),
            "insert_session_memory",
        );
    }

    pub fn record_audit(        &self,
        id: &str,
        actor: &str,
        action: &str,
        target: &str,
        before: &str,
        after: &str,
    ) {
        let db = self.db.lock().unwrap();
        warn(
            db.execute(
                "INSERT INTO audit (id, actor, action, target, before, after, created)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    id,
                    actor,
                    action,
                    target,
                    before,
                    after,
                    crate::session::now_ms() as i64
                ],
            ),
            "record_audit",
        );
    }

    pub fn last_audit(&self, actor: &str) -> Option<AuditEntry> {
        let db = self.db.lock().unwrap();
        db.query_row(
            "SELECT id, actor, action, target, before, after, created
             FROM audit WHERE actor = ?1 ORDER BY created DESC, rowid DESC LIMIT 1",
            params![actor],
            |row| {
                Ok(AuditEntry {
                    id: row.get(0)?,
                    actor: row.get(1)?,
                    action: row.get(2)?,
                    target: row.get(3)?,
                    before: row.get(4)?,
                    after: row.get(5)?,
                    created: row.get::<_, i64>(6)? as u64,
                })
            },
        )
        .ok()
    }

    pub fn delete_audit(&self, id: &str) {
        let db = self.db.lock().unwrap();
        warn(
            db.execute("DELETE FROM audit WHERE id = ?1", params![id]),
            "delete_audit",
        );
    }

    pub fn save_session_task(&self, session_id: &str, task_id: &str) {        let db = self.db.lock().unwrap();
        warn(
            db.execute(
                "UPDATE sessions SET task_id = ?2 WHERE id = ?1",
                params![session_id, task_id],
            ),
            "save_session_task",
        );
    }

    pub fn insert_capture(&self, capture: &Capture) {
        let db = self.db.lock().unwrap();
        warn(
            db.execute(
                "INSERT OR REPLACE INTO captures
                 (id, kind, text, source, file_path, width, height, mime, bytes, created)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                params![
                    capture.id,
                    capture.kind,
                    capture.text,
                    capture.source,
                    capture.file_path,
                    capture.width as i64,
                    capture.height as i64,
                    capture.mime,
                    capture.bytes as i64,
                    capture.created,
                ],
            ),
            "insert_capture",
        );
    }

    pub fn captures(&self, limit: usize) -> Vec<Capture> {
        let db = self.db.lock().unwrap();
        let mut statement = match db.prepare(
            "SELECT id, kind, text, source, file_path, width, height, mime, bytes, created
             FROM captures ORDER BY created DESC LIMIT ?1",
        ) {
            Ok(statement) => statement,
            Err(error) => {
                log::warn!("store captures prepare failed: {error}");
                return Vec::new();
            }
        };
        let rows = statement.query_map(params![limit as i64], |row| {
            Ok(Capture {
                id: row.get(0)?,
                kind: row.get(1)?,
                text: row.get(2)?,
                source: row.get(3)?,
                file_path: row.get(4)?,
                width: row.get::<_, i64>(5)? as u32,
                height: row.get::<_, i64>(6)? as u32,
                mime: row.get(7)?,
                bytes: row.get::<_, i64>(8)? as u64,
                created: row.get(9)?,
            })
        });
        match rows {
            Ok(rows) => rows.filter_map(Result::ok).collect(),
            Err(error) => {
                log::warn!("store captures query failed: {error}");
                Vec::new()
            }
        }
    }

    pub fn get_meta(&self, key: &str) -> Option<String> {        let db = self.db.lock().unwrap();
        db.query_row("SELECT value FROM meta WHERE key = ?1", params![key], |row| {
            row.get::<_, String>(0)
        })
        .ok()
    }

    pub fn forget_meta_prefix(&self, prefix: &str) {
        let db = self.db.lock().unwrap();
        warn(
            db.execute("DELETE FROM meta WHERE key LIKE ?1", params![format!("{prefix}%")]),
            "forget_meta_prefix",
        );
    }

    pub fn set_meta(&self, key: &str, value: &str) {        let db = self.db.lock().unwrap();
        warn(
            db.execute(
                "INSERT OR REPLACE INTO meta (key, value) VALUES (?1, ?2)",
                params![key, value],
            ),
            "set_meta",
        );
    }

    pub fn pending(&self, session_id: &str) -> Vec<(String, String)> {
        let db = self.db.lock().unwrap();
        let mut statement =
            match db.prepare("SELECT pending_id, kind FROM pending WHERE session_id = ?1") {
                Ok(statement) => statement,
                Err(error) => {
                    log::warn!("store pending prepare failed: {error}");
                    return Vec::new();
                }
            };
        let rows = statement.query_map(params![session_id], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        });
        match rows {
            Ok(rows) => rows.flatten().collect(),
            Err(error) => {
                log::warn!("store pending query failed: {error}");
                Vec::new()
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "agentd-store-{tag}-{}-{}",
            std::process::id(),
            crate::session::now_ms()
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    fn sample_session() -> StoredSession {
        StoredSession {
            id: "s1".into(),
            title: "构建失败排查".into(),
            created: 100,
            updated: 200,
            running: false,
            usage_in: 0,
            usage_out: 0,
            build_fixed: false,
            build_runs: 0,
            task_id: String::new(),
            pinned: false,
            kind: "chat".into(),
            parent_id: String::new(),
            archived: false,
            deleted_at: 0,
        }
    }

    #[test]
    fn round_trip_session_state() {
        let dir = temp_dir("roundtrip");
        {
            let store = Store::open(dir.to_str().unwrap()).expect("open store");
            store.insert_session(&sample_session());
            store.append_frame(
                "s1",
                &Frame {
                    seq: 1,
                    kind: "user/message".into(),
                    data: json!({ "text": "hi" }),
                    ts: 123,
                },
            );
            store.save_projection("s1", "todos", &json!({ "items": [] }));
            store.append_message("s1", 0, &json!({ "role": "user", "content": "hi" }));
            store.save_pending("s1", "q1", "question", &json!({ "question": "选哪个" }));
            store.save_running("s1", true);
            store.save_usage("s1", 11, 22);
            store.save_build_state("s1", true, 2);
        }

        let store = Store::open(dir.to_str().unwrap()).expect("reopen store");
        let sessions = store.sessions();
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].title, "构建失败排查");
        assert!(sessions[0].running);
        assert_eq!(sessions[0].usage_in, 11);
        assert_eq!(sessions[0].usage_out, 22);
        assert!(sessions[0].build_fixed);
        assert_eq!(sessions[0].build_runs, 2);

        let frames = store.frames("s1");
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].seq, 1);
        assert_eq!(frames[0].data["text"], json!("hi"));

        let projections = store.projections("s1");
        assert!(projections.contains_key("todos"));

        let messages = store.messages("s1");
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0]["role"], json!("user"));

        let pending = store.pending("s1");
        assert_eq!(pending, vec![("q1".to_string(), "question".to_string())]);

        store.delete_pending("s1", "q1");
        assert!(store.pending("s1").is_empty());

        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn task_and_capture_round_trip() {
        let dir = temp_dir("tasks");
        {
            let store = Store::open(dir.to_str().unwrap()).expect("open store");
            store.insert_capture(&Capture {
                id: "cap1".into(),
                kind: "text".into(),
                text: "构建报错".into(),
                source: "com.example.app".into(),
                file_path: String::new(),
                width: 0,
                height: 0,
                mime: String::new(),
                bytes: 0,
                created: 1,
            });
            store.insert_task(&Task {
                id: "task1".into(),
                goal: "修复构建".into(),
                status: "draft".into(),
                capture_ids: vec!["cap1".into()],
                executor: "local".into(),
                session_id: String::new(),
                result: String::new(),
                deadline_at: 0,
                max_steps: 0,
                steps: 0,
                artifacts: Vec::new(),
                attempts: 0,
                retry_at: 0,
                parent_session_id: String::new(),
                created: 2,
                updated: 2,
            });
            store.update_task_running("task1", "s9");
            store.save_session_task("s1", "task1");
        }

        let store = Store::open(dir.to_str().unwrap()).expect("reopen store");
        let task = store.task("task1").expect("task exists");
        assert_eq!(task.status, "running");
        assert_eq!(task.session_id, "s9");
        assert_eq!(task.capture_ids, vec!["cap1".to_string()]);
        assert_eq!(store.capture("cap1").expect("capture").text, "构建报错");
        assert_eq!(store.tasks(10).len(), 1);

        store.update_task_status("task1", "done", "ok");
        assert_eq!(store.task("task1").expect("task").status, "done");
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn opening_empty_dir_creates_database() {
        let dir = temp_dir("empty");
        let store = Store::open(dir.to_str().unwrap()).expect("open store");
        assert!(store.sessions().is_empty());
        assert!(dir.join("agent.db").is_file());
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn updates_plan_section_and_clears_invalidation_reason() {
        let dir = temp_dir("plan-section");
        let store = Store::open(dir.to_str().unwrap()).expect("open store");
        store.insert_plan(&Plan {
            id: "p1".into(),
            text: "验收计划".into(),
            section: "planned".into(),
            note: String::new(),
            invalidated_reason: "stale".into(),
            source_session: String::new(),
            created_at: 1,
            updated_at: 1,
        });
        assert!(store.update_plan("p1", None, Some("done"), None));
        let plan = store.plans().into_iter().find(|plan| plan.id == "p1").unwrap();
        assert_eq!(plan.section, "done");
        assert_eq!(plan.invalidated_reason, "");
        assert!(store.update_plan("p1", None, Some("archived"), None));
        let plan = store.plans().into_iter().find(|plan| plan.id == "p1").unwrap();
        assert_eq!(plan.section, "archived");
        assert_eq!(plan.invalidated_reason, "");
        assert!(!store.update_plan("missing", None, Some("done"), None));
        std::fs::remove_dir_all(dir).ok();
    }


    #[test]
    fn migrates_machines_table_without_password_ref() {
        let dir = temp_dir("machines-migrate");
        let conn = rusqlite::Connection::open(dir.join("agent.db")).unwrap();
        conn.execute_batch(
            "CREATE TABLE machines (
                id TEXT PRIMARY KEY, name TEXT NOT NULL,
                hosts_json TEXT NOT NULL DEFAULT '[]', user TEXT NOT NULL DEFAULT '',
                key_ref TEXT NOT NULL DEFAULT '', ordinal INTEGER NOT NULL DEFAULT 0,
                created_at INTEGER NOT NULL
            );
            INSERT INTO machines VALUES ('old', 'Old', '[]', 'me', 'phone', 0, 1);",
        )
        .unwrap();
        drop(conn);
        let store = Store::open(dir.to_str().unwrap()).expect("open store");
        let machines = store.machines();
        assert_eq!(machines.len(), 1);
        assert_eq!(machines[0].password_ref, "");
        std::fs::remove_dir_all(dir).ok();
    }    #[test]
    fn machines_round_trip_and_reorder() {
        let dir = temp_dir("machines");
        let store = Store::open(dir.to_str().unwrap()).expect("open store");
        store.upsert_machine(&StoredMachine {
            id: "a".into(),
            name: "A".into(),
            hosts_json: "[{\"label\":\"lan\",\"host\":\"10.0.0.2\",\"port\":22}]".into(),
            user: "me".into(),
            key_ref: "phone".into(),
            password_ref: String::new(),
            platform: String::new(),
            shell: String::new(),
            ordinal: 1,
            created_at: 1,
        });
        store.upsert_machine(&StoredMachine {
            id: "b".into(),
            name: "B".into(),
            hosts_json: "[]".into(),
            user: "me".into(),
            key_ref: "phone".into(),
            password_ref: String::new(),
            platform: String::new(),
            shell: String::new(),
            ordinal: 0,
            created_at: 2,
        });
        let machines = store.machines();
        assert_eq!(machines.len(), 2);
        assert_eq!(machines[0].id, "b");
        store.reorder_machines(&["a".into(), "b".into()]);
        assert_eq!(store.machines()[0].id, "a");
        store.delete_machine("a");
        assert_eq!(store.machines().len(), 1);
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn archiving_parent_does_not_archive_child() {
        let dir = temp_dir("lifecycle");
        let store = Store::open(dir.to_str().unwrap()).expect("open store");
        store.insert_session(&sample_session());
        let mut child = sample_session();
        child.id = "s2".into();
        child.title = "child".into();
        child.kind = "child".into();
        child.parent_id = "s1".into();
        store.insert_session(&child);
        store.set_session_archived("s1", true);
        let sessions = store.sessions();
        let parent = sessions.iter().find(|item| item.id == "s1").expect("parent");
        let child = sessions.iter().find(|item| item.id == "s2").expect("child");
        assert!(parent.archived);
        assert!(!child.archived, "child lifecycle must stay independent");
        assert_eq!(child.parent_id, "s1");
        std::fs::remove_dir_all(dir).ok();
    }
}

