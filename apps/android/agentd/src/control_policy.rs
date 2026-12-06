//! Read-only view of the Rust Host's per-device **control grant** document.
//!
//! Pairing and control are separate. The Host owns
//! `<filesDir>/rhost/control-policy.json` (`dsh-rust/crates/host/src/control.rs`)
//! and the phone's 「设备」 panel toggles it. `agentd` never writes it; it reads
//! it on **every** control request so "off" applies to the very next request,
//! even while the Host process stays up.
//!
//! Identity: the control document is keyed by the peer's device id, while the
//! mesh caller only gives us a source IP. The mapping comes from the Host's
//! `peers.json` (`devices.<id>.base_url` -> `http://10.144.0.2:17873`). If the
//! source address maps to no paired device, the request is denied — a missing
//! mapping must never be treated as permission.
//!
//! Document shape (exactly the Host's):
//!
//! ```json
//! { "desktop-yixin-72ac43": { "allowInbound": true, "updatedAt": 1796820000000 } }
//! ```

use std::collections::BTreeMap;
use std::fs;
use std::net::IpAddr;
use std::path::PathBuf;

use serde::Deserialize;

const POLICY_FILE: &str = "control-policy.json";
const PEERS_FILE: &str = "peers.json";

#[derive(Debug, Deserialize)]
struct Grant {
    #[serde(rename = "allowInbound", default)]
    allow_inbound: bool,
}

#[derive(Debug, Deserialize)]
struct PeersDocument {
    #[serde(default)]
    devices: BTreeMap<String, PeerRow>,
}

#[derive(Debug, Deserialize)]
struct PeerRow {
    #[serde(default)]
    base_url: String,
}

/// Resolves a mesh source address to a paired device id and reads that
/// device's live inbound grant. Cheap (two small files); intentionally
/// uncached so a toggle is visible immediately.
#[derive(Debug, Clone)]
pub struct ControlPolicy {
    root: PathBuf,
}

impl ControlPolicy {
    pub fn new(rhost_dir: PathBuf) -> Self {
        Self { root: rhost_dir }
    }

    /// Whether the device at `caller` may drive this phone right now.
    pub fn allow_inbound(&self, caller: IpAddr) -> bool {
        self.caller_device(caller)
            .map(|id| self.allow(&id))
            .unwrap_or(false)
    }

    /// The paired device id the Host recorded for a mesh source address.
    ///
    /// The control gate and `GET /peers/api/self` share this one mapping: the
    /// gate turns it into a yes/no, the self route names the caller's own
    /// grant. `None` means "not a paired device" and callers must treat it as
    /// a refusal, never as permission.
    pub fn caller_device(&self, caller: IpAddr) -> Option<String> {
        self.device_for_host(&caller.to_string())
    }

    /// Whether a known device id holds a live grant.
    pub fn allow(&self, device_id: &str) -> bool {
        let id = device_id.trim();
        if id.is_empty() {
            return false;
        }
        let Ok(text) = fs::read_to_string(self.root.join(POLICY_FILE)) else {
            return false;
        };
        let Ok(rows) = serde_json::from_str::<BTreeMap<String, Grant>>(&text) else {
            return false;
        };
        rows.get(id).map(|row| row.allow_inbound).unwrap_or(false)
    }

    /// Map one mesh IP to the paired device id recorded by the Host.
    fn device_for_host(&self, host: &str) -> Option<String> {
        let text = fs::read_to_string(self.root.join(PEERS_FILE)).ok()?;
        let document: PeersDocument = serde_json::from_str(&text).ok()?;
        for (id, row) in document.devices {
            if host_of(&row.base_url) == Some(host) && !id.trim().is_empty() {
                return Some(id.trim().to_string());
            }
        }
        None
    }
}

/// `http://10.144.0.2:17873` -> `10.144.0.2`.
fn host_of(base_url: &str) -> Option<&str> {
    let rest = base_url.trim().strip_prefix("http://")?;
    let authority = rest.split('/').next().unwrap_or(rest);
    match authority.rsplit_once(':') {
        Some((host, port)) if !port.is_empty() && port.bytes().all(|byte| byte.is_ascii_digit()) => {
            Some(host.trim_matches(|ch| ch == '[' || ch == ']'))
        }
        _ if !authority.is_empty() => Some(authority),
        _ => None,
    }
}

/// The mesh routes that drive this device. `GET /api/device`, the pairing
/// claim and `/api/health` stay anonymous so discovery/repair still works;
/// everything else under `/api/` needs a live grant. `GET /peers/api/self` is
/// deliberately outside this prefix: it only reports the caller's own grant,
/// and gating it would make "not allowed" impossible to observe.
pub fn is_control_path(path: &str) -> bool {
    path.starts_with("/api/")
        && !matches!(
            path,
            "/api/device" | "/api/pair/claim" | "/api/health"
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "agentd-control-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_millis()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn seed(dir: &PathBuf, allow: bool) {
        fs::write(
            dir.join(PEERS_FILE),
            r#"{"version":1,"devices":{"desktop-yixin-72ac43":{"id":"desktop-yixin-72ac43","base_url":"http://10.144.0.2:17873"}}}"#,
        )
        .unwrap();
        fs::write(
            dir.join(POLICY_FILE),
            format!(
                r#"{{"desktop-yixin-72ac43":{{"allowInbound":{allow},"updatedAt":1}}}}"#
            ),
        )
        .unwrap();
    }

    #[test]
    fn allow_is_read_live_from_disk() {
        let dir = temp_dir("live");
        seed(&dir, false);
        let policy = ControlPolicy::new(dir.clone());
        let desktop: IpAddr = "10.144.0.2".parse().unwrap();
        assert!(!policy.allow_inbound(desktop));
        seed(&dir, true);
        // No restart: the same value is re-read for the next request.
        assert!(policy.allow_inbound(desktop));
        seed(&dir, false);
        assert!(!policy.allow_inbound(desktop));
    }

    #[test]
    fn an_unmapped_source_is_denied() {
        let dir = temp_dir("unmapped");
        seed(&dir, true);
        let policy = ControlPolicy::new(dir);
        assert!(!policy.allow_inbound("10.144.0.9".parse().unwrap()));
        assert!(!policy.allow_inbound("127.0.0.1".parse().unwrap()));
    }

    #[test]
    fn caller_device_reuses_the_peers_mapping() {
        let dir = temp_dir("caller");
        seed(&dir, true);
        let policy = ControlPolicy::new(dir);
        assert_eq!(
            policy.caller_device("10.144.0.2".parse().unwrap()).as_deref(),
            Some("desktop-yixin-72ac43")
        );
        assert_eq!(policy.caller_device("10.144.0.9".parse().unwrap()), None);
    }

    #[test]
    fn a_missing_or_malformed_document_denies() {
        let dir = temp_dir("missing");
        let policy = ControlPolicy::new(dir.clone());
        assert!(!policy.allow_inbound("10.144.0.2".parse().unwrap()));
        fs::write(dir.join(POLICY_FILE), "{not json").unwrap();
        assert!(!policy.allow_inbound("10.144.0.2".parse().unwrap()));
    }

    #[test]
    fn control_paths_exclude_discovery_and_pairing() {
        assert!(is_control_path("/api/session.list"));
        assert!(is_control_path("/api/session.prompt"));
        assert!(is_control_path("/api/session.history"));
        assert!(is_control_path("/api/events"));
        assert!(!is_control_path("/api/device"));
        assert!(!is_control_path("/api/pair/claim"));
        assert!(!is_control_path("/api/health"));
        assert!(!is_control_path("/peers/api/self"));
        assert!(!is_control_path("/"));
    }

    #[test]
    fn host_of_ignores_scheme_port_and_path() {
        assert_eq!(host_of("http://10.144.0.2:17873"), Some("10.144.0.2"));
        assert_eq!(host_of("http://10.144.0.2:17873/"), Some("10.144.0.2"));
        assert_eq!(host_of("http://[::1]:9"), Some("::1"));
        assert_eq!(host_of(""), None);
    }
}
