//! Independent runtime control grant ("allow this device to control me").
//!
//! Pairing and control are deliberately **two different things**:
//!
//! * pairing exchanges a token and records "we know each other" (`peers.json`
//!   outbound, `pairing.json` inbound);
//! * this file records a per-device **inbound** permission that the local user
//!   toggles at runtime (`files/rhost/control-policy.json`).
//!
//! A fresh pairing, or a pairing row migrated from an older build, therefore
//! grants **nothing**: [`ControlPolicy::allow`] is `false` unless the user moved
//! the switch. Toggling writes the file atomically and the next request — in
//! this process or in `agentd`, which reads the same file — observes it. The
//! pairing token is never touched by a toggle.
//!
//! Document shape (exactly the design):
//!
//! ```json
//! { "desktop-yixin-72ac43": { "allowInbound": true, "updatedAt": 1796820000000 } }
//! ```

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::paircode::atomic_write;

/// File name inside the Host state directory (`<filesDir>/rhost` on Android).
pub const POLICY_FILE: &str = "control-policy.json";

/// One device's inbound grant.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Grant {
    #[serde(rename = "allowInbound", default)]
    pub allow_inbound: bool,
    #[serde(rename = "updatedAt", default)]
    pub updated_at: u64,
}

/// Process-wide owner of the inbound-grant document.
///
/// Cheap to keep behind an `Arc`; the file is authoritative across processes
/// (`agentd` reads it), the mutex serialises writers so an older snapshot can
/// never overwrite a newer one.
pub struct ControlPolicy {
    path: Option<PathBuf>,
    rows: Mutex<BTreeMap<String, Grant>>,
    write_lock: Mutex<()>,
    last_error: Mutex<Option<String>>,
}

impl std::fmt::Debug for ControlPolicy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ControlPolicy")
            .field("persisted", &self.path.is_some())
            .field("devices", &self.rows.lock().map(|rows| rows.len()).unwrap_or(0))
            .finish_non_exhaustive()
    }
}

impl ControlPolicy {
    /// Load the document from `store_root` (the Host state directory). A missing
    /// file is an empty policy: every device is denied. A malformed file is
    /// treated as empty as well, but the next explicit toggle replaces it.
    pub fn open(store_root: Option<&Path>) -> Self {
        let path = store_root.map(|root| root.join(POLICY_FILE));
        let mut rows = BTreeMap::new();
        let mut last_error = None;
        if let Some(path) = path.as_ref() {
            match std::fs::read(path) {
                Ok(bytes) => match serde_json::from_slice::<BTreeMap<String, Grant>>(&bytes) {
                    Ok(loaded) => {
                        rows = loaded
                            .into_iter()
                            .filter_map(|(id, row)| {
                                let id = id.trim().to_string();
                                if id.is_empty() {
                                    None
                                } else {
                                    Some((id, row))
                                }
                            })
                            .collect();
                    }
                    Err(error) => {
                        last_error = Some(format!("{POLICY_FILE}: {error}"));
                    }
                },
                Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                    last_error = Some(format!("{POLICY_FILE}: {error}"));
                }
                Err(_) => {}
            }
        }
        Self {
            path,
            rows: Mutex::new(rows),
            write_lock: Mutex::new(()),
            last_error: Mutex::new(last_error),
        }
    }

    fn lock_rows(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, Grant>> {
        self.rows
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    /// Whether `device_id` may issue control requests to this Host right now.
    ///
    /// Unknown devices (including a device that is paired but never toggled)
    /// are denied.
    pub fn allow(&self, device_id: &str) -> bool {
        let id = device_id.trim();
        if id.is_empty() {
            return false;
        }
        self.lock_rows()
            .get(id)
            .map(|row| row.allow_inbound)
            .unwrap_or(false)
    }

    /// Set one device's grant and persist before returning.
    pub fn set(&self, device_id: &str, allow: bool) -> Option<Grant> {
        let id = device_id.trim();
        if id.is_empty() {
            return None;
        }
        let grant = {
            let mut rows = self.lock_rows();
            let row = rows.entry(id.to_string()).or_default();
            row.allow_inbound = allow;
            row.updated_at = now_ms();
            row.clone()
        };
        self.persist();
        Some(grant)
    }

    /// Drop one device's grant (unpair). Idempotent.
    pub fn remove(&self, device_id: &str) -> bool {
        let removed = self.lock_rows().remove(device_id.trim()).is_some();
        if removed {
            self.persist();
        }
        removed
    }

    /// "Unpair all": forget every grant. The next pairing starts denied.
    pub fn clear(&self) {
        let had_rows = {
            let mut rows = self.lock_rows();
            let had = !rows.is_empty();
            rows.clear();
            had
        };
        if had_rows || self.path.is_some() {
            self.persist();
        }
    }

    /// Token-free view for diagnostics / tests.
    pub fn snapshot(&self) -> Value {
        let rows = self.lock_rows();
        let devices: Vec<Value> = rows
            .iter()
            .map(|(id, row)| {
                json!({
                    "id": id,
                    "allowInbound": row.allow_inbound,
                    "updatedAt": row.updated_at,
                })
            })
            .collect();
        json!({ "devices": devices })
    }

    pub fn last_write_error(&self) -> Option<String> {
        self.last_error
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .clone()
    }

    fn persist(&self) {
        let Some(path) = self.path.as_ref() else {
            return;
        };
        let _write = self
            .write_lock
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let text = {
            let rows = self.lock_rows();
            match serde_json::to_vec_pretty(&*rows) {
                Ok(text) => text,
                Err(error) => {
                    *self
                        .last_error
                        .lock()
                        .unwrap_or_else(|poison| poison.into_inner()) =
                        Some(format!("{POLICY_FILE}: {error}"));
                    return;
                }
            }
        };
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        match atomic_write(path, &text) {
            Ok(()) => {
                *self
                    .last_error
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner()) = None;
            }
            Err(error) => {
                *self
                    .last_error
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner()) =
                    Some(format!("{POLICY_FILE}: {error}"));
            }
        }
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "dsh-control-{tag}-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_missing_policy_denies_every_device() {
        let dir = temp_dir("missing");
        let policy = ControlPolicy::open(Some(&dir));
        assert!(!policy.allow("desktop-a"));
        assert!(!policy.allow(""));
        assert!(!dir.join(POLICY_FILE).exists(), "reading must never write");
    }

    #[test]
    fn set_is_immediate_and_persisted_for_the_next_process() {
        let dir = temp_dir("set");
        let policy = ControlPolicy::open(Some(&dir));
        let grant = policy.set("desktop-a", true).unwrap();
        assert!(grant.allow_inbound);
        assert!(grant.updated_at > 0);
        assert!(policy.allow("desktop-a"));

        // A second process (agentd, a restarted Host) sees the same value.
        let reloaded = ControlPolicy::open(Some(&dir));
        assert!(reloaded.allow("desktop-a"));
        assert!(!reloaded.allow("desktop-b"));
    }

    #[test]
    fn toggling_off_is_immediate_and_does_not_touch_other_rows() {
        let dir = temp_dir("toggle");
        let policy = ControlPolicy::open(Some(&dir));
        policy.set("desktop-a", true);
        policy.set("desktop-b", true);
        policy.set("desktop-a", false);
        assert!(!policy.allow("desktop-a"));
        assert!(policy.allow("desktop-b"));
        let raw = std::fs::read_to_string(dir.join(POLICY_FILE)).unwrap();
        let value: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(value["desktop-a"]["allowInbound"], false);
        assert_eq!(value["desktop-b"]["allowInbound"], true);
        assert!(value["desktop-a"]["updatedAt"].as_u64().unwrap() > 0);
    }

    #[test]
    fn remove_clears_the_grant_and_clear_empties_the_document() {
        let dir = temp_dir("remove");
        let policy = ControlPolicy::open(Some(&dir));
        policy.set("desktop-a", true);
        policy.set("desktop-b", true);
        assert!(policy.remove("desktop-a"));
        assert!(!policy.allow("desktop-a"));
        policy.clear();
        assert!(!policy.allow("desktop-b"));
        let reloaded = ControlPolicy::open(Some(&dir));
        assert!(!reloaded.allow("desktop-b"));
        let raw = std::fs::read_to_string(dir.join(POLICY_FILE)).unwrap();
        assert_eq!(raw.trim(), "{}");
    }

    #[test]
    fn a_malformed_document_reads_as_deny_and_is_replaced_on_the_next_write() {
        let dir = temp_dir("malformed");
        std::fs::write(dir.join(POLICY_FILE), "{not json").unwrap();
        let policy = ControlPolicy::open(Some(&dir));
        assert!(!policy.allow("desktop-a"));
        assert!(policy.last_write_error().is_some());
        policy.set("desktop-a", true);
        let reloaded = ControlPolicy::open(Some(&dir));
        assert!(reloaded.allow("desktop-a"));
    }

    #[test]
    fn a_memory_policy_never_touches_the_filesystem() {
        let policy = ControlPolicy::open(None);
        policy.set("desktop-a", true);
        assert!(policy.allow("desktop-a"));
        policy.clear();
        assert!(!policy.allow("desktop-a"));
    }
}
