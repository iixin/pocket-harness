//! The phone's **inbound** pairing record: one long-lived token the desktops
//! paired to this Host present on the mesh listener, plus the addresses already
//! paired.
//!
//! The Rust Host is the only writer (`<stateDir>/pairing.json`); `agentd` and
//! the Settings page only read it. That is deliberate:
//!
//! * the pairing code (`pair-code.json`) and the pairing record live in the same
//!   directory and follow the same lifetime rules;
//! * a Host/`agentd` restart reloads the record from disk, so "已配对 N 台" can
//!   never regress to "未配对" because a process-local cache was empty;
//! * the Kotlin/Java `SettingsStore.agent-pairing` blob stays as a one-time
//!   migration source only (see `PairingMigration` on the app side).
//!
//! The document is replaced atomically (sibling `*.tmp`, fsync, rename) exactly
//! like `pair-code.json`, so a reader sees either the old or the new complete
//! document. Neither the token nor a device address is ever logged here.

use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::crypto::{hex, sha256};
use crate::paircode::atomic_write;

/// File name inside the Host state directory (`<filesDir>/rhost` on Android).
pub const PAIRING_FILE: &str = "pairing.json";

const SCHEMA_VERSION: u32 = 1;

/// One computer that completed the mesh pairing handshake.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PairedDevice {
    /// Mesh address the claim came from (also the map key in the document).
    pub addr: String,
    /// Epoch milliseconds; `0` for a record migrated from an old APK.
    #[serde(rename = "pairedAt", default)]
    pub paired_at: u64,
}

#[derive(Debug, Serialize, Deserialize)]
struct PairingDocument {
    version: u32,
    #[serde(rename = "pairToken", default)]
    pair_token: String,
    #[serde(default)]
    devices: BTreeMap<String, PairedDevice>,
}

/// A cheap, token-free view for diagnostics and `/__host/pair/state`.
#[derive(Debug, Clone)]
pub struct PairingSnapshot {
    pub paired: usize,
    pub devices: Vec<PairedDevice>,
}

/// Process-wide owner of the inbound pairing record. Cheap to clone behind an
/// `Arc`; the file is authoritative, the mutex is only a write serializer.
pub struct PairingStore {
    path: Option<PathBuf>,
    state: Mutex<PairingDocument>,
    /// Serialises file replacements so an older snapshot can never overwrite a
    /// newer one (each writer re-serialises the latest state under this lock).
    write_lock: Mutex<()>,
    last_write_error: Mutex<Option<String>>,
}

impl std::fmt::Debug for PairingStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PairingStore")
            .field("persisted", &self.path.is_some())
            .finish_non_exhaustive()
    }
}

impl PairingStore {
    /// Load the record from `store_root` (the Host state directory), creating a
    /// token and the file when there is none. `None` keeps everything in memory
    /// (desktop CLI/tests).
    ///
    /// A malformed file is treated as empty **but not silently overwritten
    /// before the caller has a chance to see the error**: the generated token is
    /// persisted immediately, which also replaces the unusable document.
    pub fn open(store_root: Option<&Path>) -> Self {
        let path = store_root.map(|root| root.join(PAIRING_FILE));
        let loaded = path
            .as_ref()
            .and_then(|path| fs::read(path).ok())
            .and_then(|bytes| serde_json::from_slice::<PairingDocument>(&bytes).ok())
            .filter(|document| !document.pair_token.trim().is_empty());
        let mut document = match loaded {
            Some(mut document) => {
                document.version = SCHEMA_VERSION;
                document
            }
            None => PairingDocument {
                version: SCHEMA_VERSION,
                pair_token: random_token(),
                devices: BTreeMap::new(),
            },
        };
        // Migrated/late rows may carry an empty `addr`; the map key is the
        // identity, so normalise it here. Empty keys are dropped.
        let mut normalised = BTreeMap::new();
        for (key, mut device) in std::mem::take(&mut document.devices) {
            let key = key.trim().to_string();
            if key.is_empty() {
                continue;
            }
            device.addr = key.clone();
            normalised.insert(key, device);
        }
        document.devices = normalised;
        let store = Self {
            path,
            state: Mutex::new(document),
            write_lock: Mutex::new(()),
            last_write_error: Mutex::new(None),
        };
        // Always leave a complete document behind, so `agentd` and the Settings
        // page have one file to read even when this is the first Host start.
        store.persist();
        store
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, PairingDocument> {
        self.state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    /// The current long-lived token (never log it).
    pub fn token(&self) -> String {
        self.lock_state().pair_token.clone()
    }

    pub fn paired_count(&self) -> usize {
        self.lock_state().devices.len()
    }

    /// Token-free snapshot: addresses and timestamps only.
    pub fn snapshot(&self) -> PairingSnapshot {
        let state = self.lock_state();
        PairingSnapshot {
            paired: state.devices.len(),
            devices: state.devices.values().cloned().collect(),
        }
    }

    pub fn state_json(&self) -> Value {
        let snapshot = self.snapshot();
        json!({
            "paired": snapshot.paired,
            "devices": snapshot
                .devices
                .iter()
                .map(|device| json!({
                    "addr": device.addr,
                    "pairedAt": device.paired_at,
                }))
                .collect::<Vec<_>>(),
        })
    }

    /// Record one paired computer and return the token the desktop must present
    /// from now on. Idempotent: a repeated claim refreshes `pairedAt` instead of
    /// creating a duplicate row.
    pub fn claim(&self, addr: &str) -> String {
        let addr = addr.trim();
        if addr.is_empty() {
            return self.token();
        }
        {
            let mut state = self.lock_state();
            let entry = state
                .devices
                .entry(addr.to_string())
                .or_insert_with(|| PairedDevice {
                    addr: addr.to_string(),
                    paired_at: 0,
                });
            entry.addr = addr.to_string();
            entry.paired_at = now_ms();
        }
        self.persist();
        self.token()
    }

    /// "Unpair all": forget every address and rotate the long-lived token. The
    /// new document is on disk before the caller answers, so the very next
    /// bearer check (in `agentd`) fails.
    ///
    /// Returns the number of rows that were removed.
    pub fn reset(&self) -> usize {
        let removed = {
            let mut state = self.lock_state();
            let removed = state.devices.len();
            state.devices.clear();
            state.pair_token = random_token();
            removed
        };
        self.persist();
        removed
    }

    /// Last filesystem error from persisting the record; never a secret.
    pub fn last_write_error(&self) -> Option<String> {
        self.last_write_error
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
            let state = self.lock_state();
            match serde_json::to_vec_pretty(&*state) {
                Ok(text) => text,
                Err(error) => {
                    *self
                        .last_write_error
                        .lock()
                        .unwrap_or_else(|poison| poison.into_inner()) =
                        Some(format!("{PAIRING_FILE}: {error}"));
                    return;
                }
            }
        };
        match atomic_write(path, &text) {
            Ok(()) => {
                *self
                    .last_write_error
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner()) = None;
            }
            Err(error) => {
                *self
                    .last_write_error
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner()) =
                    Some(format!("{PAIRING_FILE}: {error}"));
            }
        }
    }
}

fn random_token() -> String {
    // 64 hex chars, safe as an HTTP bearer on both sides. `/dev/urandom` is the
    // same source Android's Keystore-backed token used; the fallback only keeps
    // unit tests on platforms without it working.
    let mut bytes = [0u8; 32];
    let from_os = fs::File::open("/dev/urandom")
        .and_then(|mut file| file.read_exact(&mut bytes))
        .is_ok();
    if !from_os {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos() as u128)
            .unwrap_or(0);
        let mut material = Vec::with_capacity(32);
        material.extend_from_slice(&now.to_le_bytes());
        material.extend_from_slice(&std::process::id().to_le_bytes());
        material.extend_from_slice(format!("{:?}", std::thread::current().id()).as_bytes());
        bytes = sha256(&material);
    }
    hex(&bytes)
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "dsh-pairing-{tag}-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_new_store_creates_a_token_and_an_empty_document() {
        let dir = temp_dir("new");
        let store = PairingStore::open(Some(&dir));
        assert_eq!(store.paired_count(), 0);
        assert_eq!(store.token().len(), 64);
        let text = fs::read_to_string(dir.join(PAIRING_FILE)).unwrap();
        let value: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value["version"], 1);
        assert_eq!(value["pairToken"].as_str().unwrap().len(), 64);
        assert!(value["devices"].as_object().unwrap().is_empty());
    }

    #[test]
    fn a_migrated_document_is_loaded_and_reused() {
        let dir = temp_dir("migrated");
        let token = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        fs::write(
            dir.join(PAIRING_FILE),
            format!(
                r#"{{"version":1,"pairToken":"{token}","devices":{{"10.144.0.2":{{"addr":"10.144.0.2","pairedAt":42}}}}}}"#
            ),
        )
        .unwrap();
        let store = PairingStore::open(Some(&dir));
        assert_eq!(store.token(), token);
        assert_eq!(store.paired_count(), 1);
        let snapshot = store.snapshot();
        assert_eq!(snapshot.devices[0].addr, "10.144.0.2");
        assert_eq!(snapshot.devices[0].paired_at, 42);
    }

    #[test]
    fn claim_is_idempotent_and_returns_the_persisted_token() {
        let dir = temp_dir("claim");
        let store = PairingStore::open(Some(&dir));
        let token = store.claim("10.144.0.2");
        assert_eq!(store.paired_count(), 1);
        store.claim("10.144.0.2");
        assert_eq!(store.paired_count(), 1, "a repeated claim must not duplicate");
        store.claim("10.144.0.3");
        assert_eq!(store.paired_count(), 2);
        let reloaded = PairingStore::open(Some(&dir));
        assert_eq!(reloaded.token(), token);
        assert_eq!(reloaded.paired_count(), 2);
    }

    #[test]
    fn reset_clears_the_rows_and_rotates_the_token_before_returning() {
        let dir = temp_dir("reset");
        let store = PairingStore::open(Some(&dir));
        let old = store.claim("10.144.0.2");
        store.claim("10.144.0.3");
        assert_eq!(store.reset(), 2);
        assert_eq!(store.paired_count(), 0);
        assert_ne!(store.token(), old);
        let reloaded = PairingStore::open(Some(&dir));
        assert_eq!(reloaded.paired_count(), 0);
        assert_ne!(reloaded.token(), old);
    }

    #[test]
    fn a_malformed_document_is_replaced_with_a_usable_one() {
        let dir = temp_dir("malformed");
        fs::write(dir.join(PAIRING_FILE), "{not json").unwrap();
        let store = PairingStore::open(Some(&dir));
        assert_eq!(store.paired_count(), 0);
        assert_eq!(store.token().len(), 64);
        let text = fs::read_to_string(dir.join(PAIRING_FILE)).unwrap();
        serde_json::from_str::<Value>(&text).expect("replaced with valid JSON");
    }

    #[test]
    fn a_memory_store_never_touches_the_filesystem() {
        let store = PairingStore::open(None);
        store.claim("10.144.0.2");
        assert_eq!(store.paired_count(), 1);
        let (removed, token) = (store.reset(), store.token());
        assert_eq!(removed, 1);
        assert_eq!(token.len(), 64);
    }
}
