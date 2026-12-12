//! Device discovery peers for the in-process Host.
//!
//! The phone's Host scans the EasyTier mesh (`10.144.0.0/24:17873` by default)
//! for other DSH hosts that answer the token-free `GET /api/device` identity
//! endpoint. Results are cached for 30 s, paired devices are read from the local
//! state directory, and one device's UI can be proxied through this Host so the
//! phone's official shell never needs a cross-origin iframe:
//!
//! ```text
//! GET  /peers/api/devices                 cached list (scans when stale)
//! POST /peers/api/scan                    force a fresh scan
//! POST /peers/api/pair    {"id",…}        record pairing (+ optional token)
//! POST /peers/api/unpair  {"id"}          forget pairing
//! GET  /peers/api/proxy/<deviceId>/<rest> reverse proxy to that device
//! GET  /api/device                        this Host's own identity (no token)
//! ```
//!
//! Identity is the id, not the address: the desktop advertises a random UUID
//! persisted in its own `identity.json`, so two machines with one hostname (or
//! one `peersName`) stay two rows. Two records with one id at two addresses are
//! still two devices: they are keyed `id@host:port`, flagged
//! `identityConflict: true`, and every row also carries its `addressKey`.
//! Pairing rows written under the old name-derived `desktop-<name>-<hash>` id
//! are migrated to the UUID by name + address; an unmappable row is reported as
//! "needs re-pairing" instead of being dropped.
//!
//! Extra probe targets (beyond `10.144.0.0/24:17873`) come from this device's
//! loopback, `DSH_PEERS_EXTRA` and `<stateDir>/peers-targets.txt`; they exist so
//! an emulator (or a second forwarded desktop) can be discovered too.
//!
//! The proxy rewrites nothing except the `/peers/api/proxy/<deviceId>` prefix:
//! the browser's `Host` header is forwarded unchanged (the desktop gateway's
//! official-shell proxy signs its cookie against the authority it receives), the
//! browser's own `dsh-auth-*` cookie is dropped, and the upstream `Set-Cookie`
//! headers are kept in a per-device jar on the Host side instead of leaking into
//! the phone's origin. A paired device's token is sent as `Authorization:
//! Bearer`; it is never logged and never returned in a response body.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{self, Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpStream, UdpSocket};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::crypto::{hex, sha1};
use crate::http::{self, Request, Response};

/// Default mesh scan port (the same port the desktop identity listener uses).
pub const SCAN_PORT: u16 = 17873;
/// Default scan window: the EasyTier mesh subnet.
pub const SCAN_SUBNET: &str = "10.144.0.0/24";
/// Per-host TCP connect timeout for a scan probe.
pub const PROBE_TIMEOUT: Duration = Duration::from_millis(300);
/// How long a discovery result is reused.
pub const CACHE_TTL: Duration = Duration::from_secs(30);
/// Upper bound for one identity response (defensive).
const MAX_RESPONSE_BYTES: usize = 64 * 1024;
/// Concurrent probes per scan.
const SCAN_WORKERS: usize = 48;
/// File (in the Host state directory) holding paired devices.
const PAIRS_FILE: &str = "peers.json";
/// Extra `host:port` probe targets, one per line (blank/`#` lines ignored).
/// Read at start beside `peers.json`; complements `DSH_PEERS_EXTRA`.
const EXTRA_TARGETS_FILE: &str = "peers-targets.txt";
/// Pairs file schema version.
const PAIRS_VERSION: u64 = 1;

/// One identity returned by `GET /api/device`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Identity {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub port: u16,
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub capabilities: Vec<String>,
}

impl Identity {
    fn base_url(&self, fallback_host: &str, fallback_port: u16) -> String {
        let port = if self.port > 0 { self.port } else { fallback_port };
        format!("http://{fallback_host}:{port}")
    }
}

/// A device reported by `GET /peers/api/devices`.
#[derive(Clone, Debug)]
struct Found {
    identity: Identity,
    base_url: String,
    host: String,
    source: &'static str,
    last_seen_ms: u64,
}

/// A pairing row persisted in `peers.json`.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct Paired {
    #[serde(default)]
    id: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    base_url: String,
    #[serde(default)]
    port: u16,
    /// Device token for the proxy. Never logged, never echoed back.
    #[serde(default)]
    token: String,
    #[serde(default)]
    paired_at: u64,
}

#[derive(Serialize, Deserialize)]
struct PairsFile {
    #[serde(default)]
    version: u64,
    #[serde(default)]
    devices: BTreeMap<String, Paired>,
}

#[derive(Default)]
struct Cache {
    devices: Vec<Found>,
    scanned_at: Option<Instant>,
    /// Wall-clock time of the last completed scan (reported as `scannedAt`).
    scanned_at_ms: u64,
    last_error: Option<String>,
}

/// One pairing row moved from the old name-derived id to the persistent UUID.
#[derive(Clone, Debug, Default)]
struct RemappedPair {
    from: String,
    to: String,
    name: String,
    address: String,
}

/// One legacy pairing row that could not be mapped and must be re-paired.
#[derive(Clone, Debug, Default)]
struct RepairPair {
    id: String,
    name: String,
}

/// What `Peers::migrate_legacy_pairs` did on this request (also audited).
#[derive(Clone, Debug, Default)]
struct MigrationReport {
    remapped: Vec<RemappedPair>,
    needs_repair: Vec<RepairPair>,
}

/// Discovery + pairing + proxy state shared by every request handler.
pub struct Peers {
    scan_port: u16,
    subnet: String,
    /// Extra probe targets (IP, port): the phone's own loopback is used by the
    /// emulator fallback (`adb reverse tcp:17873 tcp:17873`).
    extra_targets: Vec<(String, u16)>,
    cache: Mutex<Cache>,
    scan_lock: Mutex<()>,
    pairs: Mutex<BTreeMap<String, Paired>>,
    pairs_path: Option<PathBuf>,
    /// Per-device inbound grants, owned by the Host and read by `agentd`.
    control: Option<Arc<crate::control::ControlPolicy>>,
    /// Append-only pairing audit (no codes/tokens) beside `peers.json`.
    audit_path: Option<PathBuf>,
    /// Server-side cookie jar per device id, so the upstream shell's cookies do
    /// not leak into the phone origin (and its `dsh-auth-*` cookies are not
    /// forwarded to the desktop Host).
    jars: Mutex<HashMap<String, BTreeMap<String, String>>>,
    /// The port this Host listens on (filled by `HostServer::start`).
    listen_port: AtomicU16,
}

/// One extra probe target: `host:port` (IPv6 in brackets), `#` for a comment.
fn parse_target(line: &str) -> Option<(String, u16)> {
    let text = line.trim();
    if text.is_empty() || text.starts_with('#') {
        return None;
    }
    let (host, port) = text.rsplit_once(':')?;
    let port: u16 = port.trim().parse().ok()?;
    let host = host.trim().trim_start_matches('[').trim_end_matches(']');
    if host.is_empty() || port == 0 {
        return None;
    }
    Some((host.to_string(), port))
}

fn push_target(targets: &mut Vec<(String, u16)>, host: &str, port: u16) {
    let host = host.trim();
    if host.is_empty() || port == 0 {
        return;
    }
    if targets.iter().any(|(known, known_port)| known == host && *known_port == port) {
        return;
    }
    targets.push((host.to_string(), port));
}

/// The scan's non-/24 targets: this device's own loopback (the emulator's
/// `adb reverse` fallback) plus anything in `DSH_PEERS_EXTRA` or
/// `<stateDir>/peers-targets.txt`.
///
/// The file lets a phone whose mesh port is taken reach a *second* forwarded
/// desktop (`adb reverse tcp:17973 tcp:17973` + `127.0.0.1:17973`), which is how
/// two same-hostname desktops are verified on one test rig; it is a plain
/// discovery input, never a credential.
fn load_extra_targets(store_root: Option<&Path>) -> Vec<(String, u16)> {
    let mut targets = Vec::new();
    push_target(&mut targets, "127.0.0.1", SCAN_PORT);
    if let Ok(extra) = std::env::var("DSH_PEERS_EXTRA") {
        for line in extra.split([',', ';', '\n']) {
            if let Some((host, port)) = parse_target(line) {
                push_target(&mut targets, &host, port);
            }
        }
    }
    if let Some(root) = store_root {
        if let Ok(text) = std::fs::read_to_string(root.join(EXTRA_TARGETS_FILE)) {
            for line in text.lines() {
                if let Some((host, port)) = parse_target(line) {
                    push_target(&mut targets, &host, port);
                }
            }
        }
    }
    targets
}

impl Peers {
    /// Build the discovery state; `store_root` is the Host state directory.
    pub fn new(store_root: Option<&Path>) -> Self {
        let pairs_path = store_root.map(|root| root.join(PAIRS_FILE));
        let audit_path = store_root.map(|root| root.join("peers.log"));
        let mut pairs = BTreeMap::new();
        if let Some(path) = pairs_path.as_ref() {
            if let Ok(text) = std::fs::read(path) {
                if let Ok(file) = serde_json::from_slice::<PairsFile>(&text) {
                    pairs = file.devices;
                }
            }
        }
        Self {
            scan_port: SCAN_PORT,
            subnet: SCAN_SUBNET.to_string(),
            extra_targets: load_extra_targets(store_root),
            cache: Mutex::new(Cache::default()),
            scan_lock: Mutex::new(()),
            pairs: Mutex::new(pairs),
            pairs_path,
            control: None,
            audit_path,
            jars: Mutex::new(HashMap::new()),
            listen_port: AtomicU16::new(SCAN_PORT),
        }
    }

    /// Scan port override (`DSH_PEERS_PORT`; tests and non-default deployments).
    pub fn with_scan_port(mut self, port: u16) -> Self {
        if port > 0 {
            self.scan_port = port;
        }
        self
    }

    /// `HostServer::start` records the real listening port for `/api/device`.
    pub fn set_listen_port(&self, port: u16) {
        if port > 0 {
            self.listen_port.store(port, Ordering::Relaxed);
        }
    }

    pub fn scan_port(&self) -> u16 {
        self.scan_port
    }

    pub fn subnets(&self) -> String {
        self.subnet.clone()
    }

    // ------------------------------------------------------------ discovery

    /// The cached devices, rescanning when the cache is older than 30 s.
    pub fn devices(&self, force: bool) -> Value {
        let (found, scanned_at, cached) = self.ensure_scan(force);
        // A pairing row written under the old name-derived id
        // (`desktop-<name>-<hash>`) is moved to the desktop's persistent UUID by
        // name + address **before** the rows are merged, so an upgraded desktop
        // stays paired instead of showing up as a new, unpaired device.
        let migration = self.migrate_legacy_pairs(&found);
        let pairs = self
            .pairs
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .clone();
        let own_id = self.own_id();
        let mut rows = Vec::new();
        let mut seen = std::collections::HashSet::new();

        // Identity is the id; the address is only where it answers today. Two
        // *different* addresses answering with one id are two devices (a cloned
        // `identity.json`, or an old build that derived the id from the
        // hostname): keep both rows, key them `id@host:port` and flag the
        // conflict instead of collapsing them into one.
        let mut addresses: HashMap<String, HashSet<String>> = HashMap::new();
        for device in &found {
            addresses
                .entry(device.identity.id.clone())
                .or_default()
                .insert(address_of(device));
        }
        let conflicted = |device: &Found| {
            addresses
                .get(&device.identity.id)
                .map(|set| set.len() > 1)
                .unwrap_or(false)
        };

        // The same identity can answer both on the mesh and on loopback (the
        // emulator fallback uses `adb reverse`); keep the mesh entry.
        let mut best: HashMap<String, &Found> = HashMap::new();
        for device in &found {
            let key = if conflicted(device) {
                address_key_of(device)
            } else {
                device.identity.id.clone()
            };
            match best.get(&key) {
                Some(existing) if existing.source == "mesh" || device.source != "mesh" => {}
                _ => {
                    best.insert(key, device);
                }
            }
        }
        let mut ordered: Vec<(String, &Found)> = best.into_iter().collect();
        ordered.sort_by(|left, right| left.0.cmp(&right.0));
        for (_key, device) in ordered {
            seen.insert(device.identity.id.clone());
            let conflict = conflicted(device);
            let paired = if conflict {
                pair_for_address(&pairs, device)
            } else {
                pairs.get(&device.identity.id)
            };
            let mut row = device_json(device, paired, true, conflict);
            row["allowInbound"] = json!(self.control_allow(&device.identity.id));
            rows.push(row);
        }
        // Paired devices that are not answering right now stay listed as offline
        // so the panel does not lose them between scans.
        for (id, paired) in &pairs {
            // A pairing row written before self-exclusion existed must not
            // resurrect this Host as an offline device.
            if seen.contains(id) || (!own_id.is_empty() && id == &own_id) {
                continue;
            }
            let identity = Identity {
                id: id.clone(),
                name: if paired.name.is_empty() {
                    id.clone()
                } else {
                    paired.name.clone()
                },
                port: paired.port,
                version: String::new(),
                capabilities: Vec::new(),
            };
            let device = Found {
                base_url: paired.base_url.clone(),
                host: host_of(&paired.base_url),
                identity,
                source: "stored",
                last_seen_ms: 0,
            };
            let mut row = device_json(&device, Some(paired), false, false);
            row["allowInbound"] = json!(self.control_allow(id));
            rows.push(row);
        }
        rows.sort_by(|left, right| left["id"].as_str().cmp(&right["id"].as_str()));
        json!({
            "devices": rows,
            "selfId": own_id,
            "scannedAt": scanned_at,
            "cached": cached,
            "scanning": false,
            "subnet": self.subnet,
            "port": self.scan_port,
            "identityMigration": {
                "remapped": migration.remapped.iter().map(|entry| json!({
                    "from": entry.from,
                    "to": entry.to,
                    "name": entry.name,
                    "address": entry.address,
                })).collect::<Vec<_>>(),
                "needsRepair": migration.needs_repair.iter().map(|entry| json!({
                    "id": entry.id,
                    "name": entry.name,
                    "reason": "name-matches-but-address-does-not; needs re-pairing / 需要重新配对",
                })).collect::<Vec<_>>(),
            },
        })
    }

    /// Move pairing rows keyed by the old name-derived id
    /// (`desktop-<hostname>-<sha1[0..6]>`) onto the desktop's persistent UUID.
    ///
    /// The upgrade leaves exactly two facts that identify the same machine: its
    /// display name and the address it was reached at. A row matching both is
    /// re-keyed (token included) so the user does not have to pair again. A row
    /// whose name matches a *live* device at another address cannot be trusted
    /// (the machine moved, or two machines share a name) and is reported as
    /// "needs re-pairing" instead of being dropped silently.
    fn migrate_legacy_pairs(&self, found: &[Found]) -> MigrationReport {
        let mut report = MigrationReport::default();
        let changed = {
            let mut pairs = self
                .pairs
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            remap_legacy_pairs(&mut pairs, found, &mut report)
        };
        for entry in &report.remapped {
            self.audit(&format!(
                "identity-migrated from={} to={} name={} address={}",
                entry.from, entry.to, entry.name, entry.address
            ));
        }
        for entry in &report.needs_repair {
            self.audit(&format!(
                "identity-migration needs re-pairing id={} name={} \
                 (name matches a live device at another address)",
                entry.id, entry.name
            ));
        }
        if changed {
            self.save_pairs();
        }
        report
    }

    fn ensure_scan(&self, force: bool) -> (Vec<Found>, u64, bool) {
        // Fast path: a fresh cache answers without taking the scan lock.
        if !force {
            let cache = self.cache.lock().unwrap_or_else(|poison| poison.into_inner());
            if let Some(at) = cache.scanned_at {
                if at.elapsed() < CACHE_TTL {
                    return (cache.devices.clone(), cache.scanned_at_ms, true);
                }
            }
        }
        let _guard = self.scan_lock.lock().unwrap_or_else(|poison| poison.into_inner());
        // Another thread may have finished the scan while we waited.
        if !force {
            let cache = self.cache.lock().unwrap_or_else(|poison| poison.into_inner());
            if let Some(at) = cache.scanned_at {
                if at.elapsed() < CACHE_TTL {
                    return (cache.devices.clone(), cache.scanned_at_ms, true);
                }
            }
        }
        let _started = Instant::now();
        let (found, error) = match self.scan() {
            Ok(found) => (found, None),
            Err(error) => (Vec::new(), Some(error.to_string())),
        };
        let mut cache = self.cache.lock().unwrap_or_else(|poison| poison.into_inner());
        cache.devices = found.clone();
        cache.scanned_at = Some(Instant::now());
        let scanned_at_ms = now_ms();
        cache.scanned_at_ms = scanned_at_ms;
        cache.last_error = error;
        (found, scanned_at_ms, false)
    }

    /// One full scan: every address in the /24 plus the extra targets, probed
    /// concurrently with a 300 ms connect timeout.
    fn scan(&self) -> io::Result<Vec<Found>> {
        let mut targets: Vec<(String, u16)> = Vec::new();
        for last in 1u8..=254 {
            let addr = Ipv4Addr::new(10, 144, 0, last);
            targets.push((addr.to_string(), self.scan_port));
        }
        for (host, port) in &self.extra_targets {
            targets.push((host.clone(), *port));
        }
        let targets = Arc::new(Mutex::new(targets.into_iter()));
        let results = Arc::new(Mutex::new(Vec::<Found>::new()));
        let workers = SCAN_WORKERS.min(
            targets
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .len()
                .max(1),
        );
        let mut handles = Vec::with_capacity(workers);
        for _ in 0..workers {
            let targets = Arc::clone(&targets);
            let results = Arc::clone(&results);
            handles.push(thread::spawn(move || loop {
                let next = targets
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner())
                    .next();
                let Some((host, port)) = next else { break };
                if let Some(found) = probe(&host, port, port) {
                    results
                        .lock()
                        .unwrap_or_else(|poison| poison.into_inner())
                        .push(found);
                }
            }));
        }
        for handle in handles {
            let _ = handle.join();
        }
        let found = results
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .clone();
        // A /24 scan that includes this device's own mesh address will find its
        // own mesh identity (the Android agent's `/api/device`): drop it before
        // it reaches the cache, otherwise the panel lists "this phone" as an
        // unpaired nearby device.
        let mut found = self.exclude_self(found);
        found.sort_by(|left, right| left.identity.id.cmp(&right.identity.id));
        Ok(found)
    }

    /// Keep only devices that are genuinely remote.
    ///
    /// The primary key is this Host's own identity id (the same value
    /// `GET /api/device` returns). On Android the mesh listener is a *different*
    /// process (`agentd`) with its own id, so the second rule compares the
    /// advertised host/port with this device's own mesh address and port:
    /// a destination that is one of our local IPv4 addresses and answers on the
    /// mesh port is ourselves, whatever id it advertises.
    ///
    /// Once one address of an id is proven local, every address of that id is
    /// dropped: the same process can answer on the mesh address and on
    /// loopback (the emulator fallback), and the panel must not keep one copy.
    fn exclude_self(&self, found: Vec<Found>) -> Vec<Found> {
        let own_id = self.own_id();
        let listen_port = self.listen_port.load(Ordering::Relaxed);
        let own_ports = [self.scan_port, listen_port];
        exclude_self_with(found, &own_id, &own_ports, is_mesh_ip, is_local_host)
    }

    // --------------------------------------------------------------- pairing

    /// Attach the inbound-grant document. Pairing success writes the default
    /// (`allowInbound: false`); unpair/all forget the row. Without a policy
    /// (tests) pairings still work, they just never grant control.
    pub fn with_control(mut self, control: Arc<crate::control::ControlPolicy>) -> Self {
        self.control = Some(control);
        self
    }

    /// The live inbound grant for one device (false without a policy).
    fn control_allow(&self, id: &str) -> bool {
        self.control
            .as_ref()
            .map(|control| control.allow(id))
            .unwrap_or(false)
    }

    /// Whether `id` is one of the devices this Host paired with (outbound).
    pub fn is_paired(&self, id: &str) -> bool {        self.pairs
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .contains_key(id.trim())
    }

    /// Paired device ids, sorted (diagnostics/tests).
    pub fn paired_ids(&self) -> Vec<String> {
        self.pairs
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .keys()
            .cloned()
            .collect()
    }

    /// The recorded display name for one paired device, if any.
    pub fn paired_name(&self, id: &str) -> Option<String> {
        self.pairs
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .get(id.trim())
            .map(|row| row.name.clone())
            .filter(|name| !name.trim().is_empty())
    }

    /// Who is calling this Host?
    ///
    /// The bearer itself is the **shared** inbound pairing token, so it proves
    /// "a paired device" but not *which* one. Resolution order:
    ///
    /// 1. an explicit `x-dsh-device-id` header naming a paired device (the
    ///    desktop relay knows its own id and sends it);
    /// 2. the TCP source address matched against a paired device's recorded
    ///    mesh address (the normal EasyTier path: 10.144.0.2 -> desktop id);
    /// 3. loopback (adb forward, tests) when exactly one device is paired.
    ///
    /// Anything else is `None`, and control endpoints answer 403 rather than
    /// guessing: the user's grant is keyed by a device id, not by "someone".
    pub fn resolve_caller(&self, source: IpAddr, request: &Request) -> Option<String> {
        if let Some(id) = request
            .header("x-dsh-device-id")
            .map(str::trim)
            .filter(|id| !id.is_empty())
        {
            if self.is_paired(id) {
                return Some(id.to_string());
            }
        }
        let pairs = self
            .pairs
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .clone();
        let source_text = source.to_string();
        for (id, row) in &pairs {
            if let Some((host, _)) = split_base_url(&row.base_url) {
                if host == source_text {
                    return Some(id.clone());
                }
            }
        }
        if source.is_loopback() && pairs.len() == 1 {
            return pairs.keys().next().cloned();
        }
        None
    }

    /// `POST /peers/api/pair`: remember a device and store its token.
    ///
    /// Two shapes are accepted:
    /// - `{id, token}` — the caller already owns a device token (desktop ->
    ///   phone, existing dsh-devices flow);
    /// - `{id, code}` — the phone asks this Host to claim the remote desktop
    ///   with the 6-digit code shown on it. The claim runs **server-side** here,
    ///   because the browser cannot make a cross-origin POST to the mesh
    ///   address and must never see the minted token. On success the token is
    ///   persisted in `peers.json` (0600) and never returned to the browser.
    pub fn pair(&self, request: &Request) -> Response {
        let body = match parse_json_body(request) {
            Ok(value) => value,
            Err(error) => return Response::json(400, "Bad Request", &json!({ "ok": false, "error": error })),
        };
        let id = body
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        if id.is_empty() {
            return Response::json(400, "Bad Request", &json!({ "ok": false, "error": "id is required" }));
        }
        if id == self.own_id() {
            return Response::json(
                400,
                "Bad Request",
                &json!({ "ok": false, "error": "cannot-pair-self" }),
            );
        }
        let known = {
            // `addressKey` disambiguates two discovered devices that still share
            // one identity id; the panel sends it for identityConflict rows.
            let address_key = body
                .get("addressKey")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
            self
                .cache
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .devices
                .iter()
                .find(|device| {
                    if address_key.is_empty() {
                        device.identity.id == id
                    } else {
                        address_key_of(device) == address_key
                    }
                })
                .cloned()
        };
        let name = body
            .get("name")
            .and_then(Value::as_str)
            .map(str::to_string)
            .or_else(|| known.as_ref().map(|device| device.identity.name.clone()))
            .unwrap_or_else(|| id.clone());
        let base_url = body
            .get("baseUrl")
            .and_then(Value::as_str)
            .map(str::to_string)
            .or_else(|| known.as_ref().map(|device| device.base_url.clone()))
            .unwrap_or_default();
        let port = body
            .get("port")
            .and_then(Value::as_u64)
            .map(|value| value as u16)
            .or_else(|| known.as_ref().map(|device| device.identity.port))
            .filter(|value| *value > 0)
            .unwrap_or(self.scan_port);
        let code = body
            .get("code")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        let mut token = body
            .get("token")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        if !code.is_empty() {
            if base_url.is_empty() {
                return Response::json(
                    400,
                    "Bad Request",
                    &json!({
                        "ok": false,
                        "error": {
                            "code": "device-has-no-address",
                            "message": "scan the device first so its address is known"
                        }
                    }),
                );
            }
            match claim_peer(&base_url, &self.own_id(), "dsh-android", &code) {
                Ok(claim) => {
                    if claim.token.is_empty() {
                        return Response::json(
                            502,
                            "Bad Gateway",
                            &json!({
                                "ok": false,
                                "error": {
                                    "code": "claim-empty-token",
                                    "message": "the device accepted the code but returned no token"
                                }
                            }),
                        );
                    }
                    token = claim.token;
                    self.audit(&format!("pair ok id={id} base={base_url}"));
                }
                Err(error) => {
                    self.audit(&format!(
                        "pair failed id={id} status={} code={}",
                        error.status, error.code
                    ));
                    return Response::json(
                        error.status,
                        "Pairing Failed",
                        &json!({
                            "ok": false,
                            "error": { "code": error.code, "message": error.message }
                        }),
                    );
                }
            }
        }
        let mut pairs = self.pairs.lock().unwrap_or_else(|poison| poison.into_inner());
        let entry = pairs.entry(id.clone()).or_default();
        entry.id = id.clone();
        if !name.is_empty() {
            entry.name = name;
        }
        if !base_url.is_empty() {
            entry.base_url = base_url;
        }
        if port > 0 {
            entry.port = port;
        }
        if !token.is_empty() {
            entry.token = token;
        }
        entry.paired_at = now_ms();
        let row = entry.clone();
        drop(pairs);
        self.save_pairs();
        // Pairing and control are separate: a successful pairing grants
        // nothing. Re-pairing also resets an older grant to the safe default.
        if let Some(control) = self.control.as_ref() {
            control.set(&row.id, false);
        }
        Response::json(
            200,
            "OK",
            &json!({
                "ok": true,
                "device": {
                    "id": row.id,
                    "name": row.name,
                    "baseUrl": row.base_url,
                    "port": row.port,
                    "paired": true,
                    "hasToken": !row.token.is_empty()
                }
            }),
        )
    }

    /// `POST /peers/api/unpair`: forget a device.
    pub fn unpair(&self, request: &Request) -> Response {
        let body = match parse_json_body(request) {
            Ok(value) => value,
            Err(error) => return Response::json(400, "Bad Request", &json!({ "ok": false, "error": error })),
        };
        let id = body.get("id").and_then(Value::as_str).unwrap_or("").trim();
        if id.is_empty() {
            return Response::json(400, "Bad Request", &json!({ "ok": false, "error": "id is required" }));
        }
        let removed = self
            .pairs
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .remove(id)
            .is_some();
        self.save_pairs();
        if removed {
            if let Some(control) = self.control.as_ref() {
                control.remove(id);
            }
        }
        self.audit(&format!("unpair id={id} removed={removed}"));
        Response::json(200, "OK", &json!({ "ok": true, "removed": removed }))
    }

    /// Forget every paired device and its proxied cookie jar.
    ///
    /// This is the phone side of "unpair all": `peers.json` holds the desktop
    /// tokens this Host uses to reach a paired desktop, so leaving it behind
    /// would let the old credentials keep working after the user revoked them.
    /// The file is rewritten (not merely deleted in memory) before the caller
    /// answers, and the audit log contains neither ids nor tokens.
    pub fn clear_all(&self) -> usize {
        let removed = {
            let mut pairs = self
                .pairs
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            let count = pairs.len();
            pairs.clear();
            count
        };
        self.jars
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .clear();
        // Rewrite even when the in-memory map was already empty: a corrupt or
        // legacy file could still contain tokens that `Peers::new` refused to
        // load, and "unpair all" must leave no usable credential behind.
        if self.pairs_path.is_some() {
            self.save_pairs();
        }
        if let Some(control) = self.control.as_ref() {
            control.clear();
        }
        self.audit(&format!("unpair-all removed={removed}"));
        removed
    }

    /// Append one pairing/proxy event to `peers.log` (never codes or tokens).
    /// Best-effort: auditing must not affect pairing.
    fn audit(&self, message: &str) {
        use std::io::Write as _;
        let Some(path) = self.audit_path.as_ref() else { return };
        let Ok(mut file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
        else {
            return;
        };
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
        }
        let _ = writeln!(file, "{} {message}", now_ms());
    }

    fn save_pairs(&self) {
        let Some(path) = self.pairs_path.as_ref() else { return };
        let devices = self
            .pairs
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .clone();
        let file = PairsFile {
            version: PAIRS_VERSION,
            devices,
        };
        let Ok(text) = serde_json::to_vec_pretty(&file) else { return };
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let temporary = path.with_extension("json.tmp");
        if std::fs::write(&temporary, &text).is_err() {
            return;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&temporary, std::fs::Permissions::from_mode(0o600));
        }
        let _ = std::fs::rename(&temporary, path);
    }

    // --------------------------------------------------------------- identity

    /// This Host's stable identity id, derived from the state directory.
    ///
    /// `identity()` and the discovery self-check share it, so the id the Host
    /// advertises is exactly the id it refuses to list as a peer.
    fn own_id(&self) -> String {
        let root = self
            .pairs_path
            .as_ref()
            .and_then(|path| path.parent())
            .map(|path| path.to_string_lossy().to_string())
            .unwrap_or_else(|| "dsh-host".to_string());
        let digest = hex(&sha1(root.as_bytes()));
        format!("dsh-android-{}", &digest[..12])
    }

    /// `GET /api/device`: this Host's own token-free identity.
    pub fn identity(&self) -> Value {
        let id = self.own_id();
        let paired = !self
            .pairs
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .is_empty();
        json!({
            "id": id,
            "name": "dsh-android",
            "port": self.listen_port.load(Ordering::Relaxed),
            "version": env!("CARGO_PKG_VERSION"),
            "capabilities": ["identity", "session", "voice", "device-tools"],
            "paired": paired,
        })
    }

    // ----------------------------------------------------------------- proxy

    /// `GET /peers/api/proxy/<deviceId>/<rest>`: forward one HTTP exchange (or a
    /// WebSocket upgrade) to the device, returning the upstream response as-is.
    pub fn proxy(
        &self,
        stream: &mut TcpStream,
        request: &Request,
        device_id: &str,
        rest: &str,
    ) -> io::Result<()> {
        let Some((base_url, token)) = self.find_device(device_id) else {
            return http::write_response(
                stream,
                &Response::json(
                    404,
                    "Not Found",
                    &json!({ "ok": false, "error": "device-not-found", "id": device_id }),
                ),
            );
        };
        let Some((host, port)) = split_base_url(&base_url) else {
            return http::write_response(
                stream,
                &Response::json(
                    502,
                    "Bad Gateway",
                    &json!({ "ok": false, "error": "device-has-no-address", "id": device_id }),
                ),
            );
        };
        let upstream = match connect(&host, port, Duration::from_secs(10)) {
            Ok(stream) => stream,
            Err(error) => {
                return http::write_response(
                    stream,
                    &Response::json(
                        502,
                        "Bad Gateway",
                        &json!({ "ok": false, "error": "device-unreachable", "id": device_id, "message": error.to_string() }),
                    ),
                )
            }
        };
        let query = if request.raw_query.is_empty() {
            String::new()
        } else {
            format!("?{}", request.raw_query)
        };
        let path = if rest.is_empty() {
            format!("/{query}")
        } else {
            format!("/{rest}{query}")
        };
        let upgrade = request.is_websocket_upgrade();
        let mut first = build_upstream_request(request, device_id, &path, &token, upgrade, self);
        let mut upstream = upstream;
        upstream.set_nodelay(true).ok();
        write_all(&mut upstream, &first)?;
        if upgrade {
            return relay_upgrade(stream, upstream);
        }
        // The request body (if any) follows the headers in the same buffer.
        let (status, headers, leftover) = match read_response_head(&mut upstream, Duration::from_secs(20))? {
            Some(value) => value,
            None => {
                return http::write_response(
                    stream,
                    &Response::json(502, "Bad Gateway", &json!({ "ok": false, "error": "empty-upstream-response" })),
                )
            }
        };
        self.collect_cookies(device_id, &headers);
        let location = header_value(&headers, "location");
        let mut status = status;
        let mut headers = headers;
        let mut leftover = leftover;
        // Follow one redirect internally: the desktop gateway answers the first
        // document request with 303 + its upstream cookie. Getting to the 200
        // here keeps the browser's `./` from bouncing through our prefixed URL.
        if matches!(status, 301 | 302 | 303 | 307 | 308)
            && (request.method == "GET" || request.method == "HEAD")
            && path != "/favicon.ico"
        {
            if let Some(location) = location.as_deref() {
                let next = resolve_location(&path, location);
                self.collect_cookies(device_id, &headers);
                first = build_upstream_request(request, device_id, &next, &token, false, self);
                let mut second = connect(&host, port, Duration::from_secs(10))?;
                second.set_nodelay(true).ok();
                write_all(&mut second, &first)?;
                if let Some((next_status, next_headers, next_leftover)) =
                    read_response_head(&mut second, Duration::from_secs(20))?
                {
                    self.collect_cookies(device_id, &next_headers);
                    status = next_status;
                    headers = next_headers;
                    leftover = next_leftover;
                    upstream = second;
                }
            }
        }
        write_response_head(stream, status, &headers)?;
        copy_response_body(stream, &mut upstream, &headers, &leftover)?;
        Ok(())
    }

    /// Resolve a device id to `(baseUrl, token)` from the scan cache or pairs.
    fn find_device(&self, id: &str) -> Option<(String, String)> {
        if let Some(paired) = self
            .pairs
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .get(id)
            .cloned()
        {
            let base = if paired.base_url.is_empty() {
                let cache = self.cache.lock().unwrap_or_else(|poison| poison.into_inner());
                cache
                    .devices
                    .iter()
                    .find(|device| device.identity.id == id)
                    .map(|device| device.base_url.clone())
                    .unwrap_or_default()
            } else {
                paired.base_url.clone()
            };
            if !base.is_empty() {
                return Some((base, paired.token));
            }
        }
        let cache = self.cache.lock().unwrap_or_else(|poison| poison.into_inner());
        cache
            .devices
            .iter()
            .find(|device| device.identity.id == id)
            .map(|device| (device.base_url.clone(), String::new()))
    }

    fn collect_cookies(&self, device_id: &str, headers: &[(String, String)]) {
        let mut jars = self.jars.lock().unwrap_or_else(|poison| poison.into_inner());
        let jar = jars.entry(device_id.to_string()).or_default();
        for (name, value) in headers {
            if name != "set-cookie" {
                continue;
            }
            let Some(pair) = value.split(';').next() else { continue };
            let Some((cookie_name, cookie_value)) = pair.split_once('=') else { continue };
            let cookie_name = cookie_name.trim();
            if cookie_name.is_empty() {
                continue;
            }
            jar.insert(cookie_name.to_string(), cookie_value.trim().to_string());
        }
    }

    fn jar_header(&self, device_id: &str) -> String {
        let jars = self.jars.lock().unwrap_or_else(|poison| poison.into_inner());
        jars.get(device_id)
            .map(|jar| {
                jar.iter()
                    .map(|(name, value)| format!("{name}={value}"))
                    .collect::<Vec<_>>()
                    .join("; ")
            })
            .unwrap_or_default()
    }
}

// ------------------------------------------------------------------ helpers

fn device_json(device: &Found, paired: Option<&Paired>, online: bool, conflict: bool) -> Value {
    json!({
        "id": device.identity.id,
        // Always present: `id@host:port`. Unique even when two devices still
        // advertise one id, and the key the panel/proxy can address them by.
        "addressKey": address_key_of(device),
        "identityConflict": conflict,
        "name": if device.identity.name.is_empty() { device.identity.id.clone() } else { device.identity.name.clone() },
        "baseUrl": device.base_url,
        "host": device.host,
        "port": device_port(device),
        "version": device.identity.version,
        "capabilities": device.identity.capabilities,
        "online": online,
        "paired": paired.is_some(),
        "source": device.source,
        "lastSeen": device.last_seen_ms,
    })
}

/// The port a discovered device actually answers on (advertised, else the URL).
fn device_port(device: &Found) -> u16 {
    if device.identity.port > 0 {
        device.identity.port
    } else {
        split_base_url(&device.base_url)
            .map(|(_, port)| port)
            .unwrap_or(0)
    }
}

/// `host:port` of a discovery result: the address, never the identity.
fn address_of(device: &Found) -> String {
    format!("{}:{}", device.host, device_port(device))
}

/// Dedup/key fallback for two records that share one identity id.
fn address_key_of(device: &Found) -> String {
    format!("{}@{}", device.identity.id, address_of(device))
}

/// True for an id the old name derivation could have produced.
fn legacy_desktop_id(id: &str) -> bool {
    id.starts_with("desktop-") && id.len() > "desktop-".len()
}

fn same_name(left: &str, right: &str) -> bool {
    let left = left.trim();
    let right = right.trim();
    !left.is_empty() && !right.is_empty() && left.eq_ignore_ascii_case(right)
}

/// The pairing row that belongs to one address-conflicted discovery result.
fn pair_for_address<'a>(
    pairs: &'a BTreeMap<String, Paired>,
    device: &Found,
) -> Option<&'a Paired> {
    pairs.values().find(|row| {
        host_of(&row.base_url) == device.host
            && (row.port == 0 || row.port == device_port(device))
    })
}

/// Re-key legacy pairing rows; see `Peers::migrate_legacy_pairs`.
///
/// Kept as a free function over the map so the unit tests can exercise the
/// mapping (and the "needs re-pairing" branch) without a filesystem or a scan.
fn remap_legacy_pairs(
    pairs: &mut BTreeMap<String, Paired>,
    found: &[Found],
    report: &mut MigrationReport,
) -> bool {
    let mut changed = false;
    let legacy: Vec<String> = pairs
        .keys()
        .filter(|id| legacy_desktop_id(id))
        .cloned()
        .collect();
    for old_id in legacy {
        let Some(row) = pairs.get(&old_id).cloned() else {
            continue;
        };
        let address = split_base_url(&row.base_url).map(|(host, _)| host);
        let candidate = found.iter().find(|device| {
            let advertised = device.identity.id.trim();
            !advertised.is_empty()
                && advertised != old_id
                // A row stored with the id as its name has no name to compare;
                // the address alone is then the only usable fact.
                && (row.name.is_empty() || row.name == old_id || same_name(&row.name, &device.identity.name))
                && match address.as_deref() {
                    Some(host) => device.host == host,
                    None => true,
                }
        });
        let Some(device) = candidate else {
            // The name is live but at a different address: the user must pair
            // again, and must be told instead of losing the row quietly.
            let name_live = !row.name.is_empty()
                && row.name != old_id
                && found
                    .iter()
                    .any(|device| same_name(&row.name, &device.identity.name));
            if name_live {
                report.needs_repair.push(RepairPair {
                    id: old_id.clone(),
                    name: row.name.clone(),
                });
            }
            continue;
        };
        let new_id = device.identity.id.clone();
        let mut entry = row.clone();
        entry.id = new_id.clone();
        if entry.name.is_empty() {
            entry.name = device.identity.name.clone();
        }
        if entry.base_url.is_empty() {
            entry.base_url = device.base_url.clone();
        }
        if entry.port == 0 {
            entry.port = device_port(device);
        }
        match pairs.get(&new_id) {
            Some(existing) => {
                // A row written after the upgrade wins: only fill its blanks.
                let mut merged = existing.clone();
                if merged.token.is_empty() {
                    merged.token = entry.token;
                }
                if merged.base_url.is_empty() {
                    merged.base_url = entry.base_url;
                }
                if merged.name.is_empty() {
                    merged.name = entry.name;
                }
                if merged.port == 0 {
                    merged.port = entry.port;
                }
                if merged.paired_at == 0 {
                    merged.paired_at = entry.paired_at;
                }
                pairs.insert(new_id.clone(), merged);
            }
            None => {
                pairs.insert(new_id.clone(), entry);
            }
        }
        pairs.remove(&old_id);
        report.remapped.push(RemappedPair {
            from: old_id,
            to: new_id,
            name: row.name.clone(),
            address: address.unwrap_or_default(),
        });
        changed = true;
    }
    changed
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

fn host_of(url: &str) -> String {
    split_base_url(url)
        .map(|(host, _)| host)
        .unwrap_or_default()
}

/// Split `http://host:port/...` into `(host, port)`.
pub fn split_base_url(url: &str) -> Option<(String, u16)> {
    let rest = url.trim().strip_prefix("http://")?;
    let authority = rest.split('/').next().unwrap_or(rest);
    if authority.is_empty() {
        return None;
    }
    match authority.rsplit_once(':') {
        Some((host, port)) if !port.is_empty() => {
            let port = port.parse().ok()?;
            Some((host.trim_matches(|c| c == '[' || c == ']').to_string(), port))
        }
        _ => Some((authority.to_string(), 80)),
    }
}

fn connect(host: &str, port: u16, timeout: Duration) -> io::Result<TcpStream> {
    let addr: SocketAddr = format!("{host}:{port}")
        .parse()
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "bad device address"))?;
    let stream = TcpStream::connect_timeout(&addr, timeout)?;
    stream.set_read_timeout(Some(Duration::from_secs(30)))?;
    stream.set_write_timeout(Some(Duration::from_secs(30)))?;
    Ok(stream)
}

/// A desktop claim accepted a pairing code.
struct PeerClaim {
    token: String,
}

/// A desktop rejected/failed the claim; `status` is safe to relay verbatim.
struct PeerClaimError {
    status: u16,
    code: String,
    message: String,
}

impl PeerClaimError {
    fn new(status: u16, code: &str, message: impl Into<String>) -> Self {
        Self {
            status,
            code: code.to_string(),
            message: message.into(),
        }
    }
}

/// Claim a desktop's pairing code server-side and return its long-lived token.
///
/// The phone browser never calls the mesh address directly (cross-origin, and
/// the token must not reach the page); this function is the only caller.
fn claim_peer(base_url: &str, id: &str, name: &str, code: &str) -> Result<PeerClaim, PeerClaimError> {
    let Some((host, port)) = split_base_url(base_url) else {
        return Err(PeerClaimError::new(
            400,
            "device-has-no-address",
            "the device address is not a usable http://host:port",
        ));
    };
    let payload = json!({
        "code": code,
        "device": { "id": id, "name": name },
    })
    .to_string();
    let mut stream = connect(&host, port, Duration::from_secs(5))
        .map_err(|error| PeerClaimError::new(502, "device-unreachable", error.to_string()))?;
    let request = format!(
        "POST /api/pair/claim HTTP/1.1\r\n\
         host: {host}:{port}\r\n\
         content-type: application/json\r\n\
         accept: application/json\r\n\
         content-length: {}\r\n\
         connection: close\r\n\
         \r\n\
         {payload}",
        payload.len()
    );
    write_all(&mut stream, request.as_bytes())
        .map_err(|error| PeerClaimError::new(502, "claim-write-failed", error.to_string()))?;
    let mut raw = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(read) => {
                raw.extend_from_slice(&chunk[..read]);
                if raw.len() > MAX_RESPONSE_BYTES {
                    break;
                }
            }
            Err(error) => {
                return Err(PeerClaimError::new(502, "claim-read-failed", error.to_string()));
            }
        }
    }
    let Some((status, _headers, body)) = parse_response(&raw) else {
        return Err(PeerClaimError::new(
            502,
            "claim-bad-response",
            "the device answered without a parsable HTTP response",
        ));
    };
    let value: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    if status != 200 {
        let code = value
            .pointer("/error/code")
            .and_then(Value::as_str)
            .unwrap_or("pair-rejected")
            .to_string();
        let message = value
            .pointer("/error/message")
            .and_then(Value::as_str)
            .unwrap_or("the device rejected the pairing code")
            .to_string();
        return Err(PeerClaimError::new(status, &code, message));
    }
    let token = value
        .get("token")
        .and_then(Value::as_str)
        .or_else(|| value.pointer("/value/token").and_then(Value::as_str))
        .unwrap_or("")
        .to_string();
    Ok(PeerClaim { token })
}

/// Probe one address for `GET /api/device`.
fn probe(host: &str, port: u16, fallback_port: u16) -> Option<Found> {
    let addr: SocketAddr = format!("{host}:{port}").parse().ok()?;
    let mut stream = TcpStream::connect_timeout(&addr, PROBE_TIMEOUT).ok()?;
    stream.set_read_timeout(Some(Duration::from_millis(700))).ok()?;
    stream.set_write_timeout(Some(PROBE_TIMEOUT)).ok()?;
    let authority = format!("{host}:{port}");
    let request = format!(
        "GET /api/device HTTP/1.1\r\nHost: {authority}\r\nAccept: application/json\r\nConnection: close\r\n\r\n"
    );
    stream.write_all(request.as_bytes()).ok()?;
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        if buffer.len() > MAX_RESPONSE_BYTES {
            break;
        }
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(read) => buffer.extend_from_slice(&chunk[..read]),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock || error.kind() == io::ErrorKind::TimedOut => break,
            Err(_) => return None,
        }
    }
    let (status, _headers, body) = parse_response(&buffer)?;
    if status != 200 {
        return None;
    }
    let identity: Identity = serde_json::from_slice(&body).ok()?;
    if identity.id.trim().is_empty() {
        return None;
    }
    let source = if is_mesh_ip(host) { "mesh" } else { "loopback" };
    Some(Found {
        base_url: identity.base_url(host, fallback_port),
        host: host.to_string(),
        identity,
        source,
        last_seen_ms: now_ms(),
    })
}

fn is_mesh_ip(host: &str) -> bool {
    host.starts_with("10.144.0.")
}

/// Whether `host` is one of this device's own IPv4 addresses.
///
/// Connecting a UDP socket sends no packet: the kernel only performs a route
/// lookup, and a destination that is local to this host selects itself as the
/// source address. That answer needs no dependencies or interface enumeration,
/// which keeps the Host portable to Android and to the desktop.
fn is_local_host(host: &str) -> bool {
    let Ok(target) = format!("{host}:9").parse::<SocketAddr>() else {
        return false;
    };
    let Ok(socket) = UdpSocket::bind("0.0.0.0:0") else {
        return false;
    };
    if socket.connect(target).is_err() {
        return false;
    }
    socket
        .local_addr()
        .map(|local| local.ip() == target.ip())
        .unwrap_or(false)
}

/// Drop every discovery that belongs to this device.
///
/// * `own_id` — the id `GET /api/device` advertises;
/// * `own_ports` — this device's own listening ports (mesh + Host);
/// * `is_mesh_host` — the scan subnet predicate;
/// * `is_local` — whether an address belongs to this device.
///
/// Kept generic over the predicates so the unit tests can mock a self response
/// (and a local mesh address) without needing a real EasyTier interface.
fn exclude_self_with(
    found: Vec<Found>,
    own_id: &str,
    own_ports: &[u16],
    is_mesh_host: impl Fn(&str) -> bool,
    is_local: impl Fn(&str) -> bool,
) -> Vec<Found> {
    let own_id = own_id.trim();
    let mut self_ids: HashSet<String> = HashSet::new();
    for device in &found {
        let advertised = device.identity.port;
        let probed = split_base_url(&device.base_url)
            .map(|(_, port)| port)
            .unwrap_or(advertised);
        let id_hit = !own_id.is_empty() && device.identity.id.trim() == own_id;
        let port_hit = own_ports
            .iter()
            .any(|port| *port > 0 && (*port == advertised || *port == probed));
        let address_hit = port_hit && is_mesh_host(&device.host) && is_local(&device.host);
        if id_hit || address_hit {
            self_ids.insert(device.identity.id.clone());
        }
    }
    found
        .into_iter()
        .filter(|device| !self_ids.contains(&device.identity.id))
        .collect()
}

/// Parse one raw HTTP response from a probe (`Connection: close`).
fn parse_response(raw: &[u8]) -> Option<(u16, HashMap<String, String>, Vec<u8>)> {
    let end = find(raw, b"\r\n\r\n")?;
    let head = String::from_utf8_lossy(&raw[..end]);
    let mut lines = head.split("\r\n");
    let status_line = lines.next()?;
    let status = status_line.split_whitespace().nth(1)?.parse().ok()?;
    let mut headers = HashMap::new();
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
        }
    }
    let mut body = raw[end + 4..].to_vec();
    if headers
        .get("transfer-encoding")
        .map(|value| value.to_ascii_lowercase().contains("chunked"))
        .unwrap_or(false)
    {
        body = decode_chunked(&body)?;
    } else if let Some(length) = headers
        .get("content-length")
        .and_then(|value| value.parse::<usize>().ok())
    {
        body.truncate(length.min(MAX_RESPONSE_BYTES));
    } else {
        body.truncate(MAX_RESPONSE_BYTES);
    }
    Some((status, headers, body))
}

fn decode_chunked(raw: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let mut cursor = 0usize;
    loop {
        let line_end = find(&raw[cursor..], b"\r\n")? + cursor;
        let size_text = String::from_utf8_lossy(&raw[cursor..line_end]);
        let size = usize::from_str_radix(size_text.split(';').next()?.trim(), 16).ok()?;
        cursor = line_end + 2;
        if size == 0 {
            break;
        }
        if cursor + size > raw.len() {
            return None;
        }
        out.extend_from_slice(&raw[cursor..cursor + size]);
        cursor += size + 2;
    }
    Some(out)
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn parse_json_body(request: &Request) -> Result<Value, String> {
    if request.body.is_empty() {
        return Ok(Value::Null);
    }
    serde_json::from_slice(&request.body).map_err(|error| format!("invalid json body: {error}"))
}

fn header_value(headers: &[(String, String)], name: &str) -> Option<String> {
    headers
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.clone())
}

/// Read one upstream response head; preserves duplicate headers (`set-cookie`).
fn read_response_head(
    stream: &mut TcpStream,
    timeout: Duration,
) -> io::Result<Option<(u16, Vec<(String, String)>, Vec<u8>)>> {
    stream.set_read_timeout(Some(timeout))?;
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 8192];
    let end = loop {
        if let Some(position) = find(&buffer, b"\r\n\r\n") {
            break position;
        }
        if buffer.len() > 64 * 1024 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "upstream headers too large"));
        }
        match stream.read(&mut chunk) {
            Ok(0) => return Ok(None),
            Ok(read) => buffer.extend_from_slice(&chunk[..read]),
            Err(error) => return Err(error),
        }
    };
    let head = String::from_utf8_lossy(&buffer[..end]).to_string();
    let leftover = buffer[end + 4..].to_vec();
    let mut lines = head.split("\r\n");
    let status_line = lines.next().unwrap_or_default();
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|value| value.parse().ok())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "bad upstream status line"))?;
    let mut headers = Vec::new();
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            headers.push((name.trim().to_ascii_lowercase(), value.trim().to_string()));
        }
    }
    Ok(Some((status, headers, leftover)))
}

/// Build the upstream request bytes for one forwarded exchange.
fn build_upstream_request(
    request: &Request,
    device_id: &str,
    path: &str,
    token: &str,
    upgrade: bool,
    peers: &Peers,
) -> Vec<u8> {
    const HOP_BY_HOP: &[&str] = &[
        "connection",
        "keep-alive",
        "proxy-authenticate",
        "proxy-authorization",
        "te",
        "trailer",
        "transfer-encoding",
        "upgrade",
    ];
    let mut head = format!("{} {} HTTP/1.1\r\n", request.method, path);
    let mut host_written = false;
    let mut authorization = false;
    let mut cookie_written = false;
    for (name, value) in &request.headers {
        let lower = name.to_ascii_lowercase();
        if lower == "host" {
            host_written = true;
        } else if lower == "authorization" {
            authorization = true;
        } else if lower == "cookie" {
            // Drop the phone Host's own auth cookies; upstream cookies come from
            // the Host-side jar instead.
            let kept = value
                .split(';')
                .map(str::trim)
                .filter(|part| {
                    !part.is_empty()
                        && !part
                            .split('=')
                            .next()
                            .map(|cookie| cookie.starts_with("dsh-auth-") || cookie.starts_with("mobile_gateway"))
                            .unwrap_or(false)
                })
                .collect::<Vec<_>>();
            let jar = peers.jar_header(device_id);
            if jar.is_empty() {
                if !kept.is_empty() {
                    head.push_str(&format!("cookie: {}\r\n", kept.join("; ")));
                }
            } else {
                head.push_str(&format!("cookie: {jar}\r\n"));
            }
            cookie_written = true;
            continue;
        }
        if HOP_BY_HOP.contains(&lower.as_str()) {
            continue;
        }
        // Framing is rebuilt from `request.body` below. Keeping the browser's
        // `content-length` *and* appending our own emits the header twice, and a
        // strict HTTP/1.1 parser (Node, i.e. the desktop gateway) rejects that
        // with a bare `400 Bad Request` and no body — every POST (all the
        // shell's JSON-RPC calls) then dies before the desktop ever sees it.
        if lower == "content-length" {
            continue;
        }
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    if !host_written {
        head.push_str(&format!("host: {}\r\n", request.host()));
    }
    if !cookie_written {
        let jar = peers.jar_header(device_id);
        if !jar.is_empty() {
            head.push_str(&format!("cookie: {jar}\r\n"));
        }
    }
    if !authorization && !token.is_empty() {
        head.push_str(&format!("authorization: Bearer {token}\r\n"));
    }
    if !request.body.is_empty() {
        head.push_str(&format!("content-length: {}\r\n", request.body.len()));
    } else if matches!(request.method.as_str(), "POST" | "PUT" | "PATCH") {
        // A bodyless POST still needs framing: without it the upstream may read
        // the next bytes on the connection as a new request.
        head.push_str("content-length: 0\r\n");
    }
    if upgrade {
        head.push_str("connection: Upgrade\r\n");
        if let Some(value) = request.header("upgrade") {
            head.push_str(&format!("upgrade: {value}\r\n"));
        }
    } else {
        head.push_str("connection: close\r\n");
    }
    head.push_str("\r\n");
    let mut bytes = head.into_bytes();
    bytes.extend_from_slice(&request.body);
    bytes
}

/// Resolve an upstream `Location` against the request path we sent.
fn resolve_location(path: &str, location: &str) -> String {
    if location.starts_with("http://") || location.starts_with("https://") {
        let stripped = location
            .trim_start_matches("http://")
            .trim_start_matches("https://");
        let after_authority = stripped.split_once('/').map(|(_, rest)| rest).unwrap_or("");
        return format!("/{after_authority}");
    }
    if location.starts_with('/') {
        return normalize_path(location);
    }
    let dir = match path.rsplit_once('/') {
        Some((prefix, _)) => format!("{prefix}/"),
        None => "/".to_string(),
    };
    normalize_path(&format!("{dir}{location}"))
}

/// Collapse `.`/`..` segments so a relative redirect stays a plain proxy path.
fn normalize_path(path: &str) -> String {
    let mut segments: Vec<&str> = Vec::new();
    for segment in path.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                segments.pop();
            }
            other => segments.push(other),
        }
    }
    format!("/{}", segments.join("/"))
}

fn write_all(stream: &mut TcpStream, bytes: &[u8]) -> io::Result<()> {
    stream.write_all(bytes)?;
    stream.flush()
}

/// Copy the upstream response head to the client, dropping `set-cookie` (the
/// jar owns those) and keeping the content framing headers verbatim.
fn write_response_head(
    stream: &mut TcpStream,
    status: u16,
    headers: &[(String, String)],
) -> io::Result<()> {
    let reason = match status {
        200 => "OK",
        201 => "Created",
        204 => "No Content",
        206 => "Partial Content",
        301 => "Moved Permanently",
        302 => "Found",
        303 => "See Other",
        304 => "Not Modified",
        307 => "Temporary Redirect",
        308 => "Permanent Redirect",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        409 => "Conflict",
        413 => "Payload Too Large",
        415 => "Unsupported Media Type",
        422 => "Unprocessable Entity",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        504 => "Gateway Timeout",
        _ => "OK",
    };
    let mut head = format!("HTTP/1.1 {status} {reason}\r\n");
    for (name, value) in headers {
        let lower = name.to_ascii_lowercase();
        if lower == "set-cookie" || lower == "connection" {
            continue;
        }
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    if !headers.iter().any(|(name, _)| name.eq_ignore_ascii_case("connection")) {
        head.push_str("connection: close\r\n");
    }
    head.push_str("\r\n");
    write_all(stream, head.as_bytes())
}

fn copy_response_body(
    client: &mut TcpStream,
    upstream: &mut TcpStream,
    headers: &[(String, String)],
    leftover: &[u8],
) -> io::Result<()> {
    let chunked = header_value(headers, "transfer-encoding")
        .map(|value| value.to_ascii_lowercase().contains("chunked"))
        .unwrap_or(false);
    if chunked {
        // Forward the raw chunk framing: the client decodes it as the upstream
        // encoded it.
        let mut buffer = leftover.to_vec();
        let mut chunk = [0u8; 8192];
        loop {
            if let Some(position) = find(&buffer, b"\r\n") {
                let size_text = String::from_utf8_lossy(&buffer[..position]);
                let size = usize::from_str_radix(size_text.split(';').next().unwrap_or("").trim(), 16)
                    .unwrap_or(0);
                let needed = position + 2 + size + 2;
                if size == 0 && buffer.len() >= needed {
                    client.write_all(&buffer)?;
                    client.flush()?;
                    return Ok(());
                }
                if buffer.len() >= needed {
                    client.write_all(&buffer[..needed])?;
                    buffer.drain(..needed);
                    continue;
                }
            }
            let read = match upstream.read(&mut chunk) {
                Ok(0) => {
                    client.write_all(&buffer)?;
                    client.flush()?;
                    return Ok(());
                }
                Ok(read) => read,
                Err(error) => return Err(error),
            };
            buffer.extend_from_slice(&chunk[..read]);
        }
    }
    if let Some(length) = header_value(headers, "content-length").and_then(|value| value.parse::<usize>().ok()) {
        let written = leftover.len().min(length);
        client.write_all(&leftover[..written])?;
        let mut remaining = length - written;
        let mut chunk = [0u8; 16 * 1024];
        while remaining > 0 {
            let cap = chunk.len().min(remaining);
            let read = match upstream.read(&mut chunk[..cap]) {
                Ok(0) => break,
                Ok(read) => read,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock || error.kind() == io::ErrorKind::TimedOut => break,
                Err(error) => return Err(error),
            };
            client.write_all(&chunk[..read])?;
            remaining -= read;
        }
        client.flush()?;
        return Ok(());
    }
    client.write_all(leftover)?;
    let mut chunk = [0u8; 16 * 1024];
    loop {
        match upstream.read(&mut chunk) {
            Ok(0) => break,
            Ok(read) => client.write_all(&chunk[..read])?,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock || error.kind() == io::ErrorKind::TimedOut => break,
            Err(error) => return Err(error),
        }
    }
    client.flush()
}

/// Bidirectional byte relay for a WebSocket upgrade (both directions until EOF).
fn relay_upgrade(client: &mut TcpStream, upstream: TcpStream) -> io::Result<()> {
    client.set_read_timeout(None)?;
    client.set_write_timeout(None)?;
    let mut upstream = upstream;
    upstream.set_read_timeout(None)?;
    upstream.set_write_timeout(None)?;
    let mut client_read = client.try_clone()?;
    let mut upstream_write = upstream.try_clone()?;
    let forward = thread::spawn(move || {
        let _ = io::copy(&mut client_read, &mut upstream_write);
    });
    let mut client_write = client.try_clone()?;
    let _ = io::copy(&mut upstream, &mut client_write);
    let _ = forward.join();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_uses_fallback_port_and_host() {
        let identity = Identity {
            id: "desktop".into(),
            name: "pc".into(),
            port: 0,
            version: "1".into(),
            capabilities: Vec::new(),
        };
        assert_eq!(identity.base_url("10.144.0.2", 17873), "http://10.144.0.2:17873");
    }

    #[test]
    fn clear_all_removes_tokens_and_rewrites_peers_json() {
        let dir = std::env::temp_dir().join(format!("dsh-peers-clear-{}", now_ms()));
        let _ = std::fs::remove_dir_all(&dir);
        let peers = Peers::new(Some(&dir));
        {
            let mut pairs = peers.pairs.lock().unwrap();
            pairs.insert(
                "desktop-1".into(),
                Paired {
                    id: "desktop-1".into(),
                    name: "pc".into(),
                    base_url: "http://10.144.0.2:17873".into(),
                    port: 17873,
                    token: "should-never-survive".into(),
                    paired_at: 1,
                },
            );
        }
        peers.save_pairs();
        let path = dir.join(PAIRS_FILE);
        assert!(std::fs::read_to_string(&path).unwrap().contains("should-never-survive"));

        assert_eq!(peers.clear_all(), 1);
        assert!(peers.pairs.lock().unwrap().is_empty());
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains("should-never-survive"), "revoked token stayed on disk");
        assert!(text.contains("\"devices\""));

        // A restart must not resurrect the old pairing from the file.
        let reloaded = Peers::new(Some(&dir));
        assert!(reloaded.pairs.lock().unwrap().is_empty());
        assert_eq!(peers.clear_all(), 0, "clearing twice is harmless");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn split_base_url_reads_authority() {
        assert_eq!(
            split_base_url("http://10.144.0.2:17873/"),
            Some(("10.144.0.2".to_string(), 17873))
        );
        assert_eq!(
            split_base_url("http://127.0.0.1:18080"),
            Some(("127.0.0.1".to_string(), 18080))
        );
        assert_eq!(split_base_url("https://x"), None);
    }

    #[test]
    fn parse_response_reads_content_length_and_status() {
        let raw = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\n\r\n{}";
        let (status, headers, body) = parse_response(raw).expect("parsed");
        assert_eq!(status, 200);
        assert_eq!(headers.get("content-type").map(String::as_str), Some("application/json"));
        assert_eq!(body, b"{}");
    }

    #[test]
    fn parse_response_decodes_chunked() {
        let raw = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n2\r\n{}\r\n0\r\n\r\n";
        let (_, _, body) = parse_response(raw).expect("parsed");
        assert_eq!(body, b"{}");
    }

    #[test]
    fn resolve_location_keeps_it_under_the_proxy_prefix() {
        assert_eq!(resolve_location("/", "./"), "/");
        assert_eq!(resolve_location("/", "/assets/x.js"), "/assets/x.js");
        assert_eq!(resolve_location("/", "http://10.144.0.2/x"), "/x");
        assert_eq!(resolve_location("/app/", "./next"), "/app/next");
    }

    fn found_device(id: &str, host: &str, port: u16) -> Found {
        let identity = Identity {
            id: id.into(),
            name: id.into(),
            port,
            version: "test".into(),
            capabilities: Vec::new(),
        };
        Found {
            base_url: identity.base_url(host, port),
            host: host.into(),
            identity,
            source: if is_mesh_ip(host) { "mesh" } else { "loopback" },
            last_seen_ms: 0,
        }
    }

    /// One-shot mock `GET /api/device` server; returns its loopback port.
    fn serve_identity(body: String) -> u16 {
        use std::io::{Read as _, Write as _};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind mock");
        let port = listener.local_addr().expect("mock addr").port();
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut request = [0u8; 1024];
                let _ = stream.read(&mut request);
                let head = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(body.as_bytes());
                let _ = stream.flush();
            }
        });
        port
    }

    #[test]
    fn a_mocked_self_response_is_filtered() {
        let id = "dsh-android-self";
        let port = serve_identity(format!(
            r#"{{"id":"{id}","name":"dsh-android","port":17873,"version":"0.1.0","capabilities":[]}}"#
        ));
        let device = probe("127.0.0.1", port, port).expect("mock identity");
        assert_eq!(device.identity.id, id);
        let kept = exclude_self_with(
            vec![device],
            id,
            &[17873, 18_080],
            is_mesh_ip,
            is_local_host,
        );
        assert!(
            kept.is_empty(),
            "a /api/device response with our own id must be filtered, got {kept:?}"
        );
    }

    #[test]
    fn the_local_mesh_address_is_filtered_even_with_another_process_id() {
        // The Android mesh endpoint is `agentd`, not this Host, so its id never
        // matches. It must still be recognized by address + mesh port.
        let peer = found_device("2b4cbb75-a87c-475d-9d82-6c3c9184eae1", "10.144.0.3", 17873);
        let kept = exclude_self_with(
            vec![peer],
            "dsh-android-self",
            &[17873, 18_080],
            |host| host.starts_with("10.144.0."),
            |host| host == "10.144.0.3",
        );
        assert!(kept.is_empty(), "the local mesh address is self");
    }

    #[test]
    fn a_remote_mesh_device_is_kept() {
        let peer = found_device("desktop-yixin-72ac43", "10.144.0.2", 17873);
        let kept = exclude_self_with(
            vec![peer],
            "dsh-android-self",
            &[17873, 18_080],
            |host| host.starts_with("10.144.0."),
            |host| host == "10.144.0.3",
        );
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].identity.id, "desktop-yixin-72ac43");
    }

    #[test]
    fn every_address_of_a_self_id_is_dropped() {
        // The same process can answer on the mesh address and on loopback (the
        // emulator fallback); proving one address local drops the id entirely.
        let mesh = found_device("agentd-id", "10.144.0.3", 17873);
        let loopback = found_device("agentd-id", "127.0.0.1", 17873);
        let kept = exclude_self_with(
            vec![mesh, loopback],
            "dsh-android-self",
            &[17873, 18_080],
            |host| host.starts_with("10.144.0."),
            |host| host == "10.144.0.3",
        );
        assert!(kept.is_empty());
    }

    #[test]
    fn loopback_is_recognized_as_local() {
        assert!(is_local_host("127.0.0.1"));
    }

    /// One-shot mock desktop claim endpoint; returns its loopback port and the
    /// request text it observed.
    fn serve_claim(status: u16, body: &'static str) -> (u16, std::sync::Arc<Mutex<String>>) {
        use std::io::{Read as _, Write as _};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind claim mock");
        let port = listener.local_addr().expect("claim mock addr").port();
        let seen = std::sync::Arc::new(Mutex::new(String::new()));
        let observed = std::sync::Arc::clone(&seen);
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buffer = Vec::new();
                let mut chunk = [0u8; 1024];
                loop {
                    match stream.read(&mut chunk) {
                        Ok(0) => break,
                        Ok(read) => {
                            buffer.extend_from_slice(&chunk[..read]);
                            if buffer.windows(4).any(|window| window == b"\r\n\r\n") {
                                let text = String::from_utf8_lossy(&buffer).to_string();
                                let length = text
                                    .lines()
                                    .find_map(|line| {
                                        line.to_ascii_lowercase()
                                            .strip_prefix("content-length:")
                                            .map(|value| value.trim().parse::<usize>().unwrap_or(0))
                                    })
                                    .unwrap_or(0);
                                let head_end = text.find("\r\n\r\n").unwrap_or(0) + 4;
                                if buffer.len() >= head_end + length {
                                    break;
                                }
                            }
                        }
                        Err(_) => break,
                    }
                }
                *observed.lock().unwrap_or_else(|poison| poison.into_inner()) =
                    String::from_utf8_lossy(&buffer).to_string();
                let reason = if status == 200 { "OK" } else { "Forbidden" };
                let head = format!(
                    "HTTP/1.1 {status} {reason}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(body.as_bytes());
                let _ = stream.flush();
            }
        });
        (port, seen)
    }

    #[test]
    fn a_pairing_code_is_claimed_server_side_and_the_token_is_stored() {
        let (port, observed) = serve_claim(
            200,
            r#"{"ok":true,"token":"peer-token","deviceId":"desktop-x","name":"yixin"}"#,
        );
        let dir = std::env::temp_dir().join(format!("dsh-peers-claim-{}", now_ms()));
        std::fs::create_dir_all(&dir).unwrap();
        let peers = Peers::new(Some(&dir));
        let request = Request {
            method: "POST".into(),
            path: "/peers/api/pair".into(),
            raw_query: String::new(),
            query: HashMap::new(),
            headers: HashMap::new(),
            body: format!(
                r#"{{"id":"desktop-x","name":"yixin","baseUrl":"http://127.0.0.1:{port}","code":"123456"}}"#
            )
            .into_bytes(),
        };
        let response = peers.pair(&request);
        assert_eq!(response.status, 200, "pair should succeed");
        let text = String::from_utf8(response.body).unwrap();
        assert!(text.contains("\"paired\":true"));
        assert!(!text.contains("peer-token"), "pair response leaked the token: {text}");
        let seen = observed.lock().unwrap_or_else(|poison| poison.into_inner()).clone();
        assert!(seen.starts_with("POST /api/pair/claim "), "unexpected claim request: {seen}");
        assert!(seen.contains("\"code\":\"123456\""), "code missing from claim: {seen}");
        let pairs = peers.pairs.lock().unwrap();
        assert_eq!(
            pairs.get("desktop-x").map(|row| row.token.as_str()),
            Some("peer-token")
        );
        drop(pairs);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_rejected_pairing_code_is_relayed_not_silently_ignored() {
        let (port, _observed) = serve_claim(
            403,
            r#"{"ok":false,"error":{"code":"invalid-code","message":"the pairing code is wrong"}}"#,
        );
        let peers = Peers::new(None);
        let request = Request {
            method: "POST".into(),
            path: "/peers/api/pair".into(),
            raw_query: String::new(),
            query: HashMap::new(),
            headers: HashMap::new(),
            body: format!(
                r#"{{"id":"desktop-x","baseUrl":"http://127.0.0.1:{port}","code":"000000"}}"#
            )
            .into_bytes(),
        };
        let response = peers.pair(&request);
        assert_eq!(response.status, 403);
        let text = String::from_utf8(response.body).unwrap();
        assert!(text.contains("invalid-code"), "error not relayed: {text}");
        assert!(peers.pairs.lock().unwrap().is_empty(), "a failed claim must not pair");
    }

    #[test]
    fn pairing_grants_no_control_until_the_switch_is_on() {
        let dir = std::env::temp_dir().join(format!("dsh-peers-control-{}", now_ms()));
        std::fs::create_dir_all(&dir).unwrap();
        let control = Arc::new(crate::control::ControlPolicy::open(Some(&dir)));
        let peers = Peers::new(Some(&dir)).with_control(Arc::clone(&control));
        let request = Request {
            method: "POST".into(),
            path: "/peers/api/pair".into(),
            raw_query: String::new(),
            query: HashMap::new(),
            headers: HashMap::new(),
            body: br#"{"id":"desktop-1","name":"pc","token":"secret","baseUrl":"http://10.144.0.2:17873","port":17873}"#.to_vec(),
        };
        assert_eq!(peers.pair(&request).status, 200);
        // Pairing is not permission: the row exists, the grant does not.
        assert!(peers.is_paired("desktop-1"));
        assert!(!control.allow("desktop-1"));
        control.set("desktop-1", true);
        assert!(control.allow("desktop-1"));
        // Unpair forgets the grant along with the token.
        let unpair = Request {
            method: "POST".into(),
            path: "/peers/api/unpair".into(),
            raw_query: String::new(),
            query: HashMap::new(),
            headers: HashMap::new(),
            body: br#"{"id":"desktop-1"}"#.to_vec(),
        };
        assert_eq!(peers.unpair(&unpair).status, 200);
        assert!(!peers.is_paired("desktop-1"));
        assert!(!control.allow("desktop-1"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn resolve_caller_maps_the_mesh_source_and_honours_the_id_header() {
        let dir = std::env::temp_dir().join(format!("dsh-peers-caller-{}", now_ms()));
        std::fs::create_dir_all(&dir).unwrap();
        let peers = Peers::new(Some(&dir));
        {
            let mut pairs = peers.pairs.lock().unwrap();
            pairs.insert(
                "desktop-1".into(),
                Paired {
                    id: "desktop-1".into(),
                    name: "pc".into(),
                    base_url: "http://10.144.0.2:17873".into(),
                    port: 17873,
                    token: "t".into(),
                    paired_at: 1,
                },
            );
        }
        let mut request = Request {
            method: "GET".into(),
            path: "/peers/api/self".into(),
            raw_query: String::new(),
            query: HashMap::new(),
            headers: HashMap::new(),
            body: Vec::new(),
        };
        assert_eq!(
            peers.resolve_caller("10.144.0.2".parse().unwrap(), &request),
            Some("desktop-1".into())
        );
        assert_eq!(
            peers.resolve_caller("10.144.0.9".parse().unwrap(), &request),
            None,
            "an unmapped mesh source must not be treated as a paired device"
        );
        request
            .headers
            .insert("x-dsh-device-id".into(), "desktop-1".into());
        assert_eq!(
            peers.resolve_caller("10.144.0.9".parse().unwrap(), &request),
            Some("desktop-1".into())
        );
        assert_eq!(
            peers.resolve_caller("127.0.0.1".parse().unwrap(), &request),
            Some("desktop-1".into())
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn peers_persist_pairings_without_echoing_tokens() {
        let dir = std::env::temp_dir().join(format!("dsh-peers-test-{}", now_ms()));
        std::fs::create_dir_all(&dir).unwrap();
        let peers = Peers::new(Some(&dir));
        let request = Request {
            method: "POST".into(),
            path: "/peers/api/pair".into(),
            raw_query: String::new(),
            query: HashMap::new(),
            headers: HashMap::new(),
            body: br#"{"id":"desktop-1","name":"pc","token":"secret","baseUrl":"http://10.144.0.2:17873","port":17873}"#.to_vec(),
        };
        let response = peers.pair(&request);
        assert_eq!(response.status, 200);
        let text = String::from_utf8(response.body).unwrap();
        assert!(!text.contains("secret"), "pair response leaked the token: {text}");
        let reloaded = Peers::new(Some(&dir));
        let pairs = reloaded.pairs.lock().unwrap();
        assert_eq!(pairs.get("desktop-1").map(|row| row.token.as_str()), Some("secret"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn proxy_request(method: &str, body: &[u8], content_length: Option<usize>) -> Request {
        let mut headers = HashMap::new();
        headers.insert("host".to_string(), "127.0.0.1:18080".to_string());
        headers.insert("content-type".to_string(), "application/json".to_string());
        if let Some(length) = content_length {
            headers.insert("content-length".to_string(), length.to_string());
        }
        Request {
            method: method.into(),
            path: "/peers/api/proxy/desktop-x/api/session/list".into(),
            raw_query: String::new(),
            query: HashMap::new(),
            headers,
            body: body.to_vec(),
        }
    }

    fn header_lines(head: &[u8]) -> Vec<String> {
        let text = String::from_utf8_lossy(head);
        let end = text.find("\r\n\r\n").expect("request head must end");
        text[..end]
            .split("\r\n")
            .map(|line| line.to_ascii_lowercase())
            .collect()
    }

    /// The proxy must emit exactly one `content-length`. Two of them make Node
    /// answer a headerless `400 Bad Request`, which silently kills every POST
    /// the desktop shell's JSON-RPC uses (session/list, workspace, …).
    #[test]
    fn a_post_body_is_framed_exactly_once() {
        let peers = Peers::new(None);
        let body = br#"{"type":"client-request","method":"session/list"}"#;
        let request = proxy_request("POST", body, Some(body.len()));
        let upstream = build_upstream_request(
            &request,
            "desktop-x",
            "/api/session/list",
            "token",
            false,
            &peers,
        );
        let lines = header_lines(&upstream);
        let framing: Vec<&String> = lines
            .iter()
            .filter(|line| line.starts_with("content-length:"))
            .collect();
        assert_eq!(
            framing,
            vec![&format!("content-length: {}", body.len())],
            "expected exactly one content-length, got {lines:?}"
        );
        let head_end = upstream
            .windows(4)
            .position(|window| window == b"\r\n\r\n")
            .expect("head end")
            + 4;
        assert_eq!(&upstream[head_end..], body, "the body must follow the head");
    }

    /// A bodyless POST still needs `content-length: 0`; a GET must not get one.
    #[test]
    fn a_bodyless_post_is_still_framed() {
        let peers = Peers::new(None);
        let post = build_upstream_request(
            &proxy_request("POST", b"", Some(0)),
            "desktop-x",
            "/api/terminal/close",
            "token",
            false,
            &peers,
        );
        assert!(
            header_lines(&post).iter().any(|line| line == "content-length: 0"),
            "a bodyless POST needs content-length: 0: {post:?}"
        );
        let get = build_upstream_request(
            &proxy_request("GET", b"", None),
            "desktop-x",
            "/open-in-app/apps",
            "token",
            false,
            &peers,
        );
        assert!(
            !header_lines(&get).iter().any(|line| line.starts_with("content-length:")),
            "a GET must not be framed: {get:?}"
        );
    }

    // ------------------------------------------- identity / address keys

    fn named_device(id: &str, name: &str, host: &str, port: u16) -> Found {
        let mut device = found_device(id, host, port);
        device.identity.name = name.into();
        device
    }

    fn temp_peers(label: &str) -> (PathBuf, Peers) {
        let dir = std::env::temp_dir().join(format!("dsh-peers-{label}-{}", now_ms()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        (dir.clone(), Peers::new(Some(&dir)))
    }

    #[test]
    fn extra_targets_are_read_from_the_state_file() {
        let (dir, _) = temp_peers("extra-targets");
        // The fixture must be authored before `Peers::new`; rebuild from it.
        std::fs::write(
            dir.join(EXTRA_TARGETS_FILE),
            "# test rig\n127.0.0.1:17973\n\nnot-a-target\n",
        )
        .unwrap();
        let peers = Peers::new(Some(&dir));
        assert!(
            peers
                .extra_targets
                .contains(&("127.0.0.1".to_string(), 17973)),
            "the forwarded desktop target must be loaded: {:?}",
            peers.extra_targets
        );
        assert_eq!(
            peers
                .extra_targets
                .iter()
                .filter(|(host, port)| host == "127.0.0.1" && *port == SCAN_PORT)
                .count(),
            1,
            "the default loopback fallback must appear once"
        );
        assert_eq!(parse_target("[::1]:17873"), Some(("::1".to_string(), 17873)));
        assert_eq!(parse_target("# comment"), None);
        assert_eq!(parse_target("10.144.0.2"), None);
        drop(peers);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn seed_cache(peers: &Peers, devices: Vec<Found>) {
        let mut cache = peers.cache.lock().unwrap();
        cache.devices = devices;
        cache.scanned_at = Some(Instant::now());
        cache.scanned_at_ms = now_ms();
    }

    /// Two same-named desktops used to advertise one id; both must be listed.
    #[test]
    fn two_devices_with_one_id_at_different_addresses_are_both_listed() {
        let (dir, peers) = temp_peers("identity-conflict");
        seed_cache(
            &peers,
            vec![
                named_device("desktop-yixin-72ac43", "yixin", "10.144.0.2", 17873),
                named_device("desktop-yixin-72ac43", "yixin", "127.0.0.1", 17973),
            ],
        );
        let value = peers.devices(false);
        let rows = value["devices"].as_array().unwrap();
        assert_eq!(rows.len(), 2, "identity conflict collapsed two devices: {value}");
        let keys: HashSet<&str> = rows
            .iter()
            .map(|row| row["addressKey"].as_str().unwrap())
            .collect();
        assert_eq!(
            keys,
            HashSet::from([
                "desktop-yixin-72ac43@10.144.0.2:17873",
                "desktop-yixin-72ac43@127.0.0.1:17973",
            ])
        );
        for row in rows {
            assert_eq!(row["identityConflict"], true, "conflict must be flagged: {row}");
            // The documented row shape keeps every field the panel reads.
            for field in ["id", "name", "host", "port", "paired", "online", "addressKey"] {
                assert!(!row[field].is_null(), "missing {field}: {row}");
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// One id answering on the mesh and on loopback stays one row (no conflict).
    #[test]
    fn one_id_at_one_address_stays_one_row() {
        let (dir, peers) = temp_peers("identity-single");
        seed_cache(
            &peers,
            vec![
                named_device("desktop-a-abc123", "pc", "127.0.0.1", 17873),
                named_device("desktop-a-abc123", "pc", "127.0.0.1", 17873),
            ],
        );
        let value = peers.devices(false);
        let rows = value["devices"].as_array().unwrap();
        assert_eq!(rows.len(), 1, "duplicate address must merge: {value}");
        assert_eq!(rows[0]["identityConflict"], false);
        assert_eq!(rows[0]["addressKey"], "desktop-a-abc123@127.0.0.1:17873");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The old name-derived id is migrated onto the persistent UUID by
    /// name + address, keeping the token so the desktop stays paired.
    #[test]
    fn a_legacy_pair_row_is_migrated_by_name_and_address() {
        let (dir, peers) = temp_peers("identity-migrate");
        {
            let mut pairs = peers.pairs.lock().unwrap();
            pairs.insert(
                "desktop-yixin-72ac43".into(),
                Paired {
                    id: "desktop-yixin-72ac43".into(),
                    name: "yixin".into(),
                    base_url: "http://10.144.0.2:17873".into(),
                    port: 17873,
                    token: "legacy-token".into(),
                    paired_at: 1,
                },
            );
        }
        seed_cache(
            &peers,
            vec![
                named_device("5f0c2a5e-0b7d-4a4e-8f3a-0d8b6f1c2e34", "yixin", "10.144.0.2", 17873),
                named_device("9a1b2c3d-4e5f-4a6b-8c7d-9e0f1a2b3c4d", "yixin", "127.0.0.1", 17973),
            ],
        );
        let value = peers.devices(false);
        let pairs = peers.pairs.lock().unwrap();
        assert!(
            !pairs.contains_key("desktop-yixin-72ac43"),
            "the legacy id must be gone: {value}"
        );
        let migrated = pairs
            .get("5f0c2a5e-0b7d-4a4e-8f3a-0d8b6f1c2e34")
            .expect("row must move to the UUID at the same address");
        assert_eq!(migrated.token, "legacy-token", "the token must survive the migration");
        assert_eq!(migrated.name, "yixin");
        let report = &value["identityMigration"];
        assert_eq!(report["remapped"][0]["from"], "desktop-yixin-72ac43");
        assert_eq!(report["remapped"][0]["to"], "5f0c2a5e-0b7d-4a4e-8f3a-0d8b6f1c2e34");
        // Persisted, so the next start does not need the scan again.
        let text = std::fs::read_to_string(dir.join(PAIRS_FILE)).unwrap();
        assert!(text.contains("legacy-token"));
        assert!(!text.contains("desktop-yixin-72ac43"));
        drop(pairs);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// When the name is live at another address the row cannot be trusted:
    /// report "needs re-pairing" and keep the row (never drop it silently).
    #[test]
    fn an_unmappable_legacy_pair_row_is_reported_not_dropped() {
        let (dir, peers) = temp_peers("identity-needs-repair");
        {
            let mut pairs = peers.pairs.lock().unwrap();
            pairs.insert(
                "desktop-yixin-72ac43".into(),
                Paired {
                    id: "desktop-yixin-72ac43".into(),
                    name: "yixin".into(),
                    base_url: "http://10.144.0.99:17873".into(),
                    port: 17873,
                    token: "old-token".into(),
                    paired_at: 1,
                },
            );
        }
        seed_cache(
            &peers,
            vec![named_device(
                "5f0c2a5e-0b7d-4a4e-8f3a-0d8b6f1c2e34",
                "yixin",
                "10.144.0.2",
                17873,
            )],
        );
        let value = peers.devices(false);
        assert!(value["identityMigration"]["remapped"].as_array().unwrap().is_empty());
        assert_eq!(value["identityMigration"]["needsRepair"][0]["id"], "desktop-yixin-72ac43");
        assert!(
            peers.pairs.lock().unwrap().contains_key("desktop-yixin-72ac43"),
            "an unmappable row must survive for the user to inspect"
        );
        let audit = std::fs::read_to_string(dir.join("peers.log")).unwrap_or_default();
        assert!(audit.contains("needs re-pairing"), "the audit must explain it: {audit}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
