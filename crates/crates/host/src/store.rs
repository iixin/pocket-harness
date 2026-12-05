//! Durable Host state: workspace registry, Session index, settings overlay and
//! the per-Session event log.
//!
//! Layout under `--state-dir` (default `%LOCALAPPDATA%/dsh-rust/state`, or
//! `/data` inside a container, or `~/.local/share/dsh-rust/state`):
//!
//! ```text
//! workspaces.json          { version, items:[…], archivedSessionIds, pinnedSessionIds }
//! sessions.json            { version, sessions:[SessionMeta…] }
//! settings.json            { version, namespaces: { ns: { revision, value } } }
//! sessions/<id>-<hash>.jsonl   one SessionWireEvent per line, append-only
//! ```
//!
//! * **Atomic writes** for the three snapshots: write a sibling temp file, then
//!   rename over the target (on Windows, where rename-over-existing fails, the
//!   old file is removed first).
//! * **Corruption degrades, never crashes**: a malformed snapshot is logged and
//!   treated as empty; malformed JSONL lines are skipped. The bad file is left
//!   in place (renamed aside only when it is a snapshot) so it can be inspected.
//! * **Event logs are append-only** (a line per event, `flush` after each) which
//!   is what makes a restart cheap and a crash lose at most the in-flight line.

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

use dsh_kernel::{Event, Journal};
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const REGISTRY_FILE: &str = "workspaces.json";
pub const SESSION_INDEX_FILE: &str = "sessions.json";
pub const SETTINGS_FILE: &str = "settings.json";
pub const SESSIONS_DIR: &str = "sessions";
const STATE_VERSION: u32 = 1;

/// One persisted Session: everything the kernel needs besides the event log.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionMeta {
    pub session_id: String,
    pub cwd: String,
    #[serde(default = "default_agent_preset")]
    pub agent_preset: String,
    #[serde(default)]
    pub workspace_id: Option<String>,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub created_at: i64,
    #[serde(default)]
    pub updated_at: i64,
    #[serde(default)]
    pub last_prompt_at: Option<i64>,
    #[serde(default)]
    pub blank: bool,
    #[serde(default)]
    pub turn: u32,
}

fn default_agent_preset() -> String {
    dsh_kernel::DEFAULT_AGENT_PRESET.to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SessionIndex {
    #[serde(default = "state_version")]
    version: u32,
    #[serde(default)]
    sessions: Vec<SessionMeta>,
}

fn state_version() -> u32 {
    STATE_VERSION
}

/// One loaded Session: metadata plus its durable events.
#[derive(Debug, Clone)]
pub struct PersistedSession {
    pub meta: SessionMeta,
    pub events: Vec<Event>,
    pub skipped_events: usize,
}

/// The Host's state directory.
pub struct Store {
    root: PathBuf,
    /// Open append handles, one per Session.
    writers: Mutex<HashMap<String, File>>,
    /// Serialises whole-file writes (registry/index/settings).
    write_lock: Mutex<()>,
}

impl std::fmt::Debug for Store {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Store").field("root", &self.root).finish()
    }
}

/// The default state directory:
/// `%LOCALAPPDATA%/dsh-rust/state` → `/data` (container) →
/// `$HOME/.local/share/dsh-rust/state` → `./.dsh-rust-state`.
///
/// `DSH_RUST_STATE_DIR` overrides everything (the `--state-dir` flag is read by
/// `main` first).
pub fn default_state_dir() -> PathBuf {
    if let Some(value) = std::env::var_os("DSH_RUST_STATE_DIR") {
        let path = PathBuf::from(value);
        if !path.as_os_str().is_empty() {
            return path;
        }
    }
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        if !local.is_empty() {
            return PathBuf::from(local).join("dsh-rust").join("state");
        }
    }
    if Path::new("/data").is_dir() {
        return PathBuf::from("/data");
    }
    if let Some(home) = std::env::var_os("HOME") {
        if !home.is_empty() {
            return PathBuf::from(home).join(".local/share/dsh-rust/state");
        }
    }
    PathBuf::from(".dsh-rust-state")
}

impl Store {
    /// Open (creating if needed) the state directory. A failure here makes the
    /// Host run in memory rather than refusing to start.
    pub fn open(root: impl Into<PathBuf>) -> std::io::Result<Self> {
        let root = root.into();
        fs::create_dir_all(root.join(SESSIONS_DIR))?;
        Ok(Self {
            root,
            writers: Mutex::new(HashMap::new()),
            write_lock: Mutex::new(()),
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    fn path_of(&self, name: &str) -> PathBuf {
        self.root.join(name)
    }

    // ------------------------------------------------------------ snapshots

    pub fn save_registry(&self, value: &Value) {
        let mut value = value.clone();
        value["version"] = Value::from(STATE_VERSION);
        self.save_snapshot(REGISTRY_FILE, &value);
    }

    pub fn load_registry(&self) -> Option<Value> {
        self.load_snapshot(REGISTRY_FILE)
    }

    pub fn save_settings(&self, value: &Value) {
        let mut value = value.clone();
        value["version"] = Value::from(STATE_VERSION);
        self.save_snapshot(SETTINGS_FILE, &value);
    }

    pub fn load_settings(&self) -> Option<Value> {
        self.load_snapshot(SETTINGS_FILE)
    }

    pub fn save_session_index(&self, sessions: &[SessionMeta]) {
        let index = SessionIndex {
            version: STATE_VERSION,
            sessions: sessions.to_vec(),
        };
        match serde_json::to_vec_pretty(&index) {
            Ok(bytes) => {
                let _guard = self
                    .write_lock
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner());
                if let Err(cause) = atomic_write(&self.path_of(SESSION_INDEX_FILE), &bytes) {
                    eprintln!("[store] cannot write {}: {cause}", self.path_of(SESSION_INDEX_FILE).display());
                }
            }
            Err(cause) => eprintln!("[store] cannot serialize the Session index: {cause}"),
        }
    }

    pub fn load_session_index(&self) -> Vec<SessionMeta> {
        match self.load_snapshot(SESSION_INDEX_FILE) {
            Some(value) => serde_json::from_value::<SessionIndex>(value)
                .map(|index| index.sessions)
                .unwrap_or_else(|cause| {
                    eprintln!("[store] Session index is not in the expected shape ({cause}); starting empty");
                    Vec::new()
                }),
            None => Vec::new(),
        }
    }

    fn save_snapshot(&self, name: &str, value: &Value) {
        let bytes = match serde_json::to_vec_pretty(value) {
            Ok(bytes) => bytes,
            Err(cause) => {
                eprintln!("[store] cannot serialize {name}: {cause}");
                return;
            }
        };
        let _guard = self
            .write_lock
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if let Err(cause) = atomic_write(&self.path_of(name), &bytes) {
            eprintln!("[store] cannot write {}: {cause}", self.path_of(name).display());
        }
    }

    fn load_snapshot(&self, name: &str) -> Option<Value> {
        let path = self.path_of(name);
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(cause) if cause.kind() == std::io::ErrorKind::NotFound => return None,
            Err(cause) => {
                eprintln!("[store] cannot read {}: {cause}", path.display());
                return None;
            }
        };
        match serde_json::from_slice::<Value>(&bytes) {
            Ok(value) if value.is_object() => Some(value),
            Ok(_) => {
                eprintln!("[store] {} is not a JSON object; ignoring it", path.display());
                None
            }
            Err(cause) => {
                eprintln!(
                    "[store] {} is corrupt ({cause}); starting from empty state (file kept for inspection)",
                    path.display()
                );
                None
            }
        }
    }

    // --------------------------------------------------------------- events

    /// File name for one Session log (`<sanitized id>-<hash>.jsonl`).
    pub fn event_file(&self, session_id: &str) -> PathBuf {
        let digest = crate::crypto::sha256(session_id.as_bytes());
        let hash: String = digest.iter().take(8).map(|byte| format!("{byte:02x}")).collect();
        let mut clean: String = session_id
            .chars()
            .take(60)
            .map(|ch| {
                if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
                    ch
                } else {
                    '_'
                }
            })
            .collect();
        if clean.is_empty() {
            clean.push_str("session");
        }
        self.root
            .join(SESSIONS_DIR)
            .join(format!("{clean}-{hash}.jsonl"))
    }

    /// Append one event line and flush it (the journal side of the kernel).
    pub fn append_event(&self, session_id: &str, event: &Event) -> std::io::Result<()> {
        let line = serde_json::to_string(event)
            .map_err(|cause| std::io::Error::new(std::io::ErrorKind::InvalidData, cause))?;
        let mut writers = self
            .writers
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if !writers.contains_key(session_id) {
            let path = self.event_file(session_id);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)?;
            }
            let file = OpenOptions::new().create(true).append(true).open(&path)?;
            writers.insert(session_id.to_string(), file);
        }
        let file = writers
            .get_mut(session_id)
            .expect("inserted a writer above");
        file.write_all(line.as_bytes())?;
        file.write_all(b"\n")?;
        file.flush()
    }

    /// Read one Session's log; malformed lines are skipped and counted.
    pub fn load_events(&self, session_id: &str) -> (Vec<Event>, usize) {
        let path = self.event_file(session_id);
        let text = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(cause) if cause.kind() == std::io::ErrorKind::NotFound => return (Vec::new(), 0),
            Err(cause) => {
                eprintln!("[store] cannot read {}: {cause}", path.display());
                return (Vec::new(), 0);
            }
        };
        let mut events = Vec::new();
        let mut skipped = 0usize;
        for line in text.lines() {
            if line.trim().is_empty() {
                continue;
            }
            match serde_json::from_str::<Event>(line) {
                Ok(event) => events.push(event),
                Err(_) => skipped += 1,
            }
        }
        if skipped > 0 {
            eprintln!(
                "[store] {}: skipped {skipped} corrupt event line(s)",
                path.display()
            );
        }
        events.sort_by_key(|event| event.seq);
        events.dedup_by_key(|event| event.seq);
        (events, skipped)
    }

    /// Everything the Host restores at startup (newest Session first).
    pub fn load_sessions(&self) -> Vec<PersistedSession> {
        let mut sessions: Vec<PersistedSession> = self
            .load_session_index()
            .into_iter()
            .map(|meta| {
                let (events, skipped_events) = self.load_events(&meta.session_id);
                PersistedSession {
                    meta,
                    events,
                    skipped_events,
                }
            })
            .collect();
        sessions.sort_by(|left, right| right.meta.updated_at.cmp(&left.meta.updated_at));
        sessions
    }
}

impl Journal for Store {
    fn append(&self, session_id: &str, event: &Event) {
        if let Err(cause) = self.append_event(session_id, event) {
            eprintln!("[store] cannot append a {kind} event for {session_id}: {cause}", kind = event.kind);
        }
    }
}

/// Durable state size for the startup log line.
pub fn describe(store: &Store) -> Value {
    let sessions = store.load_session_index().len();
    let bytes = fs::read_dir(store.root.join(SESSIONS_DIR))
        .map(|entries| {
            entries
                .filter_map(Result::ok)
                .filter_map(|entry| entry.metadata().ok())
                .map(|metadata| metadata.len())
                .sum::<u64>()
        })
        .unwrap_or(0);
    serde_json::json!({
        "stateDir": store.root().display().to_string(),
        "sessions": sessions,
        "eventLogBytes": bytes,
    })
}

/// Atomic snapshot write: temp file in the same directory, then rename.
fn atomic_write(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    static COUNTER: AtomicUsize = AtomicUsize::new(0);
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("state");
    let temp = parent.join(format!(
        ".{name}.tmp-{}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::SeqCst)
    ));
    {
        let mut file = File::create(&temp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
    }
    match fs::rename(&temp, path) {
        Ok(()) => Ok(()),
        Err(cause) if cfg!(windows) => {
            // Windows refuses to rename over an existing file.
            let _ = fs::remove_file(path);
            match fs::rename(&temp, path) {
                Ok(()) => Ok(()),
                Err(second) => {
                    let _ = fs::remove_file(&temp);
                    Err(if second.kind() == std::io::ErrorKind::PermissionDenied {
                        cause
                    } else {
                        second
                    })
                }
            }
        }
        Err(cause) => {
            let _ = fs::remove_file(&temp);
            Err(cause)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dsh_kernel::Event;
    use serde_json::json;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "dsh-host-store-{tag}-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    static COUNTER: AtomicUsize = AtomicUsize::new(0);

    fn event(seq: u64, kind: &str) -> Event {
        Event {
            kind: kind.into(),
            seq,
            time: 1_700_000_000_000 + seq as i64,
            data: json!({ "turn": 1 }),
            surface_op: None,
        }
    }

    #[test]
    fn snapshots_and_events_survive_a_new_store_instance() {
        let dir = temp_dir("roundtrip");
        let meta = SessionMeta {
            session_id: "session-abc/with weird chars".into(),
            cwd: "/work".into(),
            agent_preset: "standard".into(),
            workspace_id: Some("ws-1".into()),
            title: Some("Hello".into()),
            created_at: 1,
            updated_at: 2,
            last_prompt_at: Some(2),
            blank: false,
            turn: 1,
        };
        {
            let store = Store::open(&dir).unwrap();
            store.save_registry(&json!({ "items": [{ "workspaceId": "ws-1" }] }));
            store.save_settings(&json!({ "namespaces": { "ui": { "revision": 3, "value": { "a": 1 } } } }));
            store.save_session_index(&[meta.clone()]);
            store.append_event(&meta.session_id, &event(0, "turn/start")).unwrap();
            store.append_event(&meta.session_id, &event(1, "turn/end")).unwrap();
        }
        let store = Store::open(&dir).unwrap();
        assert_eq!(store.load_registry().unwrap()["items"][0]["workspaceId"], "ws-1");
        assert_eq!(
            store.load_settings().unwrap()["namespaces"]["ui"]["revision"],
            3
        );
        let sessions = store.load_sessions();
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].meta.title.as_deref(), Some("Hello"));
        assert_eq!(sessions[0].events.len(), 2);
        assert_eq!(sessions[0].events[1].kind, "turn/end");
        assert!(store.event_file(&meta.session_id).is_file());
        // No temp files left behind.
        let leftovers: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().contains(".tmp-"))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
    }

    #[test]
    fn corrupt_snapshots_and_event_lines_degrade_to_empty() {
        let dir = temp_dir("corrupt");
        fs::write(dir.join(REGISTRY_FILE), b"{not json").unwrap();
        fs::write(dir.join(SESSION_INDEX_FILE), b"[1,2,3]").unwrap();
        let session_id = "session-corrupt";
        let store = Store::open(&dir).unwrap();
        let path = store.event_file(session_id);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(
            &path,
            "{\"type\":\"turn/start\",\"seq\":0,\"time\":1,\"data\":{}}\n\
             {this is not json}\n\
             {\"type\":\"turn/end\",\"seq\":1,\"time\":2,\"data\":{}}\n",
        )
        .unwrap();
        assert!(store.load_registry().is_none());
        assert!(store.load_session_index().is_empty());
        let (events, skipped) = store.load_events(session_id);
        assert_eq!(events.len(), 2, "{events:?}");
        assert_eq!(skipped, 1);
    }

    #[test]
    fn the_default_state_dir_honours_the_environment() {
        let previous = std::env::var_os("DSH_RUST_STATE_DIR");
        std::env::set_var("DSH_RUST_STATE_DIR", "/tmp/dsh-explicit");
        assert_eq!(default_state_dir(), PathBuf::from("/tmp/dsh-explicit"));
        match previous {
            Some(value) => std::env::set_var("DSH_RUST_STATE_DIR", value),
            None => std::env::remove_var("DSH_RUST_STATE_DIR"),
        }
    }
}
