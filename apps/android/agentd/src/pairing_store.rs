//! Read-only view of the Rust Host's inbound pairing record.
//!
//! The Host owns `<filesDir>/rhost/pairing.json` (see
//! `dsh-rust/crates/host/src/pairing.rs`): the long-lived token desktops present
//! on the mesh listener, plus the addresses already paired. `agentd` never
//! writes it; it reads it once at boot so a Host/`agentd` restart reloads the
//! same pairing instead of relying on a process-local copy.
//!
//! The Keystore-encrypted `SettingsStore` blob is only a one-time migration
//! source now (`PairingMigration` on the app side); it is not read here.

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

use serde::Deserialize;

use crate::config::PairedDevice;

const JSON_FILE: &str = "pairing.json";

/// One read of the Host-owned pairing record.
#[derive(Debug, Clone, Default)]
pub struct PairingSnapshot {
    pub token: String,
    pub devices: Vec<PairedDevice>,
}

#[derive(Debug, Deserialize)]
struct PairingDocument {
    #[serde(rename = "pairToken", default)]
    pair_token: String,
    #[serde(default)]
    devices: BTreeMap<String, PairingRow>,
}

#[derive(Debug, Deserialize)]
struct PairingRow {
    #[serde(default)]
    addr: String,
    #[serde(rename = "pairedAt", default)]
    paired_at: u64,
}

/// Resolves the Host state file and reads it on demand. Used at boot and after
/// an explicit "unpair all"; `None` means "no Host document yet", which keeps
/// the legacy boot config in charge during migration.
#[derive(Debug, Clone)]
pub struct SharedPairing {
    root: PathBuf,
}

impl SharedPairing {
    pub fn new(rhost_dir: PathBuf) -> Self {
        Self { root: rhost_dir }
    }

    pub fn read(&self) -> Option<PairingSnapshot> {
        let text = fs::read_to_string(self.root.join(JSON_FILE)).ok()?;
        let document: PairingDocument = serde_json::from_str(&text).ok()?;
        let token = document.pair_token.trim().to_string();
        let mut devices: Vec<PairedDevice> = document
            .devices
            .into_iter()
            .filter_map(|(key, row)| {
                let addr = if row.addr.trim().is_empty() {
                    key.trim().to_string()
                } else {
                    row.addr.trim().to_string()
                };
                if addr.is_empty() {
                    return None;
                }
                Some(PairedDevice {
                    addr,
                    paired_at: row.paired_at,
                })
            })
            .collect();
        devices.sort_by(|left, right| left.addr.cmp(&right.addr));
        Some(PairingSnapshot { token, devices })
    }

    /// Remove the Host document. Only used by "unpair all" while the Host is
    /// **not running** (a running Host clears and rotates it itself); deleting is
    /// the one write `agentd` may do, so the unpair cannot be undone by the next
    /// Host start.
    pub fn remove(&self) -> std::io::Result<()> {
        match fs::remove_file(self.root.join(JSON_FILE)) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "agentd-pairing-{tag}-{}-{}",
            std::process::id(),
            crate::paircode::now_ms()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn reads_the_host_document() {
        let dir = temp_dir("read");
        fs::write(
            dir.join(JSON_FILE),
            r#"{"version":1,"pairToken":"abc123","devices":{"10.144.0.2":{"addr":"10.144.0.2","pairedAt":42}}}"#,
        )
        .unwrap();
        let snapshot = SharedPairing::new(dir).read().unwrap();
        assert_eq!(snapshot.token, "abc123");
        assert_eq!(snapshot.devices.len(), 1);
        assert_eq!(snapshot.devices[0].addr, "10.144.0.2");
        assert_eq!(snapshot.devices[0].paired_at, 42);
    }

    #[test]
    fn a_missing_or_malformed_document_reads_as_none() {
        let dir = temp_dir("missing");
        assert!(SharedPairing::new(dir.clone()).read().is_none());
        fs::write(dir.join(JSON_FILE), "{not json").unwrap();
        assert!(SharedPairing::new(dir).read().is_none());
    }

    #[test]
    fn a_legacy_row_without_an_addr_uses_the_map_key() {
        let dir = temp_dir("legacy");
        fs::write(
            dir.join(JSON_FILE),
            r#"{"version":1,"pairToken":"t","devices":{"10.144.0.9":{}}}"#,
        )
        .unwrap();
        let snapshot = SharedPairing::new(dir).read().unwrap();
        assert_eq!(snapshot.devices[0].addr, "10.144.0.9");
    }

    #[test]
    fn remove_is_idempotent() {
        let dir = temp_dir("remove");
        let shared = SharedPairing::new(dir.clone());
        assert!(shared.remove().is_ok());
        assert!(shared.remove().is_ok());
        assert!(shared.read().is_none());
    }
}
