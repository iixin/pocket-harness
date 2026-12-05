//! The phone's **single** six-digit pairing code.
//!
//! Before this module there were two independent codes: the legacy `agentd`
//! mesh listener generated an in-memory code (`/api/pair.code`) and the Rust
//! Host persisted a second one in `SettingsStore.rhostCode`. The Settings page
//! showed both and nobody knew which one to type. The Rust Host is now the only
//! signer:
//!
//! * it generates the code, persists it in `<stateDir>/pair-code.json`
//!   (`{version, code, issuedAt, expiresAt}`) and mirrors the plain code to
//!   `pair-code.txt` for the existing `adb ... cat files/rhost/pair-code.txt`
//!   tooling;
//! * it rotates the code when it expires (a background ticker in
//!   `HostServer` plus a check on every verification) and on an explicit
//!   `POST /__host/pair/reset`;
//! * it rate-limits failed verifications per source address, for both the
//!   browser token exchange and the `/dist/bundle.tgz` bearer check.
//!
//! `agentd` never writes this file. It only reads it from
//! `<filesDir>/rhost/pair-code.json`, so there is exactly one writer and one
//! source of truth. Writes are atomic (`*.tmp` + `rename`), which makes a
//! reader either see the previous complete document or the next one, never a
//! torn mix.

use std::collections::{HashMap, VecDeque};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::json;

use crate::crypto::sha256;

/// Lifetime of one generated code. Long enough to type on a desktop, short
/// enough that a leaked screenshot goes stale.
pub const PAIR_CODE_TTL: Duration = Duration::from_secs(30 * 60);
/// Failed verifications allowed from one source inside [`PAIR_ATTEMPT_WINDOW`].
const PAIR_ATTEMPT_LIMIT: usize = 10;
const PAIR_ATTEMPT_WINDOW: Duration = Duration::from_secs(60);
/// File names inside the Host state directory (`files/rhost` on Android).
pub const JSON_FILE: &str = "pair-code.json";
pub const TEXT_FILE: &str = "pair-code.txt";
const SCHEMA_VERSION: u32 = 1;

/// Outcome of one verification attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PairVerdict {
    /// The submitted value is the live code.
    Ok,
    /// Wrong or expired code.
    Denied,
    /// Too many failures from this source in the current window.
    RateLimited,
}

/// One point-in-time view of the code.
#[derive(Debug, Clone)]
pub struct PairCodeSnapshot {
    pub code: String,
    pub issued_at_ms: i64,
    pub expires_at_ms: i64,
}

impl PairCodeSnapshot {
    pub fn is_live(&self, now_ms: i64) -> bool {
        self.expires_at_ms == 0 || now_ms < self.expires_at_ms
    }

    pub fn expires_in_secs(&self, now_ms: i64) -> u64 {
        if self.expires_at_ms <= now_ms {
            0
        } else {
            ((self.expires_at_ms - now_ms) / 1000) as u64
        }
    }
}

struct State {
    code: PairCodeSnapshot,
    /// `None` makes the store memory-only (desktop CLI / unit tests).
    dir: Option<PathBuf>,
    /// `None` disables time-based rotation (desktop CLI `--token`).
    ttl: Option<Duration>,
    last_write_error: Option<String>,
}

/// Process-wide owner of the pairing code. Cheap to clone behind an `Arc`.
pub struct PairCodeStore {
    state: Mutex<State>,
    attempts: Mutex<HashMap<IpAddr, VecDeque<Instant>>>,
}

impl std::fmt::Debug for PairCodeStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PairCodeStore")
            .field("persisted", &self.state.lock().map(|s| s.dir.is_some()).unwrap_or(false))
            .finish_non_exhaustive()
    }
}

impl PairCodeStore {
    /// Android Host: persist beside the rest of the Host state and rotate every
    /// [`PAIR_CODE_TTL`]. `seed` is the legacy `SettingsStore.rhostCode`, used
    /// only when no `pair-code.json` exists yet, so an upgrade does not silently
    /// change the code the user already has.
    pub fn persisted(state_dir: &Path, seed: &str) -> Self {
        let _ = fs::create_dir_all(state_dir);
        let dir = state_dir.to_path_buf();
        let ttl = Some(PAIR_CODE_TTL);
        let now = now_ms();
        let mut state = State {
            code: initial_snapshot(&dir, seed, now),
            dir: Some(dir),
            ttl,
            last_write_error: None,
        };
        if !state.code.is_live(now) {
            rotate_locked(&mut state, now);
        } else {
            persist_locked(&mut state);
        }
        Self {
            state: Mutex::new(state),
            attempts: Mutex::new(HashMap::new()),
        }
    }

    /// Desktop CLI / tests: an in-memory code, no rotation, no files. A supplied
    /// token is used verbatim (the CLI's `--token` is not necessarily six
    /// digits); `None` generates a fresh six-digit code.
    pub fn fixed(token: Option<&str>) -> Self {
        let code = token
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
            .unwrap_or_else(random_code);
        let now = now_ms();
        Self {
            state: Mutex::new(State {
                code: PairCodeSnapshot {
                    code,
                    issued_at_ms: now,
                    expires_at_ms: 0,
                },
                dir: None,
                ttl: None,
                last_write_error: None,
            }),
            attempts: Mutex::new(HashMap::new()),
        }
    }

    /// Current code, rotating first when the TTL elapsed.
    pub fn snapshot(&self) -> PairCodeSnapshot {
        let mut state = self.lock_state();
        ensure_live_locked(&mut state);
        state.code.clone()
    }

    /// Verify one submitted value from `source`, applying the failure limit.
    pub fn verify(&self, source: IpAddr, presented: &str) -> PairVerdict {
        if self.rate_limited(source) {
            return PairVerdict::RateLimited;
        }
        let current = self.snapshot();
        if constant_time_eq(current.code.as_bytes(), presented.trim().as_bytes()) {
            self.clear_attempts(source);
            return PairVerdict::Ok;
        }
        self.record_attempt(source);
        PairVerdict::Denied
    }

    /// Rotate now (explicit "unpair all"). Returns the new snapshot. The file is
    /// rewritten before the response so `agentd` and the Settings page see the
    /// new code immediately.
    pub fn reset(&self) -> PairCodeSnapshot {
        let mut state = self.lock_state();
        rotate_locked(&mut state, now_ms());
        self.clear_attempts_all();
        state.code.clone()
    }

    /// Rotate only if the current code has expired. Used by the Host ticker so
    /// the Settings page never shows a stale code while the Host is idle.
    pub fn ensure_current(&self) -> PairCodeSnapshot {
        self.snapshot()
    }

    /// Last filesystem error from persisting the code, for diagnostics. The
    /// value never contains a code or token.
    pub fn last_write_error(&self) -> Option<String> {
        self.state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .last_write_error
            .clone()
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|poison| poison.into_inner())
    }

    fn rate_limited(&self, source: IpAddr) -> bool {
        let mut attempts = self
            .attempts
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let now = Instant::now();
        let bucket = attempts.entry(source).or_default();
        while let Some(front) = bucket.front() {
            if now.duration_since(*front) > PAIR_ATTEMPT_WINDOW {
                bucket.pop_front();
            } else {
                break;
            }
        }
        bucket.len() >= PAIR_ATTEMPT_LIMIT
    }

    fn record_attempt(&self, source: IpAddr) {
        let mut attempts = self
            .attempts
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        attempts
            .entry(source)
            .or_default()
            .push_back(Instant::now());
    }

    fn clear_attempts(&self, source: IpAddr) {
        self.attempts
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .remove(&source);
    }

    fn clear_attempts_all(&self) {
        self.attempts
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .clear();
    }
}

fn initial_snapshot(dir: &Path, seed: &str, now: i64) -> PairCodeSnapshot {
    if let Some(snapshot) = read_persisted(dir) {
        return snapshot;
    }
    let code = seed
        .trim()
        .to_string();
    let code = if is_six_digits(&code) { code } else { random_code() };
    PairCodeSnapshot {
        code,
        issued_at_ms: now,
        expires_at_ms: now + PAIR_CODE_TTL.as_millis() as i64,
    }
}

fn read_persisted(dir: &Path) -> Option<PairCodeSnapshot> {
    let text = fs::read_to_string(dir.join(JSON_FILE)).ok()?;
    let value: serde_json::Value = serde_json::from_str(&text).ok()?;
    if value.get("version").and_then(|value| value.as_u64()) != Some(SCHEMA_VERSION as u64) {
        return None;
    }
    let code = value.get("code").and_then(|value| value.as_str())?.trim();
    if !is_six_digits(code) {
        return None;
    }
    let issued_at_ms = value
        .get("issuedAt")
        .and_then(|value| value.as_i64())
        .or_else(|| value.get("issuedAt").and_then(|value| value.as_u64()).map(|v| v as i64))
        .unwrap_or(0);
    let expires_at_ms = value
        .get("expiresAt")
        .and_then(|value| value.as_i64())
        .or_else(|| value.get("expiresAt").and_then(|value| value.as_u64()).map(|v| v as i64))
        .unwrap_or(0);
    if expires_at_ms <= 0 {
        return None;
    }
    Some(PairCodeSnapshot {
        code: code.to_string(),
        issued_at_ms,
        expires_at_ms,
    })
}

fn ensure_live_locked(state: &mut State) {
    let now = now_ms();
    if state.ttl.is_some() && !state.code.is_live(now) {
        rotate_locked(state, now);
    }
}

fn rotate_locked(state: &mut State, now: i64) {
    let ttl = state.ttl.unwrap_or(PAIR_CODE_TTL);
    let previous = state.code.code.clone();
    let mut code = random_code();
    while code == previous {
        code = random_code();
    }
    state.code = PairCodeSnapshot {
        code,
        issued_at_ms: now,
        expires_at_ms: now + ttl.as_millis() as i64,
    };
    persist_locked(state);
}

fn persist_locked(state: &mut State) {
    let Some(dir) = state.dir.as_ref() else {
        return;
    };
    let document = json!({
        "version": SCHEMA_VERSION,
        "code": state.code.code.as_str(),
        "issuedAt": state.code.issued_at_ms,
        "expiresAt": state.code.expires_at_ms,
    })
    .to_string();
    if let Err(error) = atomic_write(&dir.join(JSON_FILE), document.as_bytes()) {
        state.last_write_error = Some(format!("{JSON_FILE}: {error}"));
        return;
    }
    // Compat mirror for the existing scripts / `readPairCode` fallback. A
    // failure here is not fatal: the JSON document is authoritative.
    let _ = atomic_write(&dir.join(TEXT_FILE), state.code.code.as_bytes());
    state.last_write_error = None;
}

/// Atomic same-directory replacement: write a sibling `*.tmp`, fsync, rename.
/// Readers therefore never observe a half-written file (POSIX rename is atomic
/// and `agentd` shares the app's UID when both run in the `:agent` process).
pub(crate) fn atomic_write(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut temporary = path.as_os_str().to_os_string();
    temporary.push(".tmp");
    let temporary = PathBuf::from(temporary);
    {
        let mut options = OpenOptions::new();
        options.create(true).write(true).truncate(true);
        // The directory is app-private (0700 on Android), but the code file is
        // the one secret in it; make it owner-only where the OS supports modes.
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temporary)?;
        file.write_all(bytes)?;
        file.sync_all()?;
    }
    fs::rename(&temporary, path)
}

fn random_code() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos() as u128)
        .unwrap_or(0);
    let mut material = Vec::with_capacity(24);
    material.extend_from_slice(&now.to_le_bytes());
    material.extend_from_slice(&std::process::id().to_le_bytes());
    material.extend_from_slice(&COUNTER.fetch_add(1, Ordering::Relaxed).to_le_bytes());
    let digest = sha256(&material);
    let value = u32::from_le_bytes([digest[0], digest[1], digest[2], digest[3]]) % 1_000_000;
    format!("{value:06}")
}

fn is_six_digits(value: &str) -> bool {
    value.len() == 6 && value.bytes().all(|byte| byte.is_ascii_digit())
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut difference = 0u8;
    for (a, b) in left.iter().zip(right.iter()) {
        difference |= a ^ b;
    }
    difference == 0
}

pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0)
}

/// Test-only helper: rewrite the persisted document with an explicit expiry so
/// the rotation path can be exercised without waiting 30 minutes.
#[cfg(test)]
fn expire_now(store: &PairCodeStore) {
    {
        let mut state = store.lock_state();
        state.code.expires_at_ms = now_ms() - 1;
        persist_locked(&mut state);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "dsh-paircode-{tag}-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_persisted_code_survives_a_restart_and_uses_the_legacy_seed_once() {
        let dir = temp_dir("restart");
        let first = PairCodeStore::persisted(&dir, "123456");
        let snapshot = first.snapshot();
        assert_eq!(snapshot.code, "123456", "the legacy seed must migrate");
        assert!(snapshot.expires_in_secs(now_ms()) > 0);

        // A second store over the same directory keeps the code even when the
        // seed differs: the file is authoritative.
        let second = PairCodeStore::persisted(&dir, "654321");
        assert_eq!(second.snapshot().code, snapshot.code);

        let document = fs::read_to_string(dir.join(JSON_FILE)).unwrap();
        assert!(document.contains("\"code\":\"123456\""));
        assert!(!document.contains("pair-token"));
        assert_eq!(fs::read_to_string(dir.join(TEXT_FILE)).unwrap(), "123456");
    }

    #[test]
    fn an_expired_code_rotates_to_a_different_six_digit_code() {
        let dir = temp_dir("rotate");
        let store = PairCodeStore::persisted(&dir, "123456");
        let before = store.snapshot().code;
        expire_now(&store);
        let after = store.snapshot();
        assert_ne!(after.code, before);
        assert_eq!(after.code.len(), 6);
        assert!(after.code.bytes().all(|byte| byte.is_ascii_digit()));
        assert!(after.expires_in_secs(now_ms()) > 0);
        // Persisted, so another process/restart sees the rotated code.
        assert_eq!(PairCodeStore::persisted(&dir, "123456").snapshot().code, after.code);
    }

    #[test]
    fn reset_rotates_immediately_and_invalidates_the_old_code() {
        let dir = temp_dir("reset");
        let store = PairCodeStore::persisted(&dir, "123456");
        let source = "10.144.0.9".parse().unwrap();
        let old = store.snapshot().code;
        assert_eq!(store.verify(source, &old), PairVerdict::Ok);
        let new = store.reset();
        assert_ne!(new.code, old);
        assert_eq!(store.verify(source, &old), PairVerdict::Denied);
        assert_eq!(store.verify(source, &new.code), PairVerdict::Ok);
    }

    #[test]
    fn failed_verifications_are_rate_limited_per_source() {
        let store = PairCodeStore::fixed(Some("123456"));
        let noisy: IpAddr = "10.144.0.7".parse().unwrap();
        let other: IpAddr = "10.144.0.8".parse().unwrap();
        for _ in 0..PAIR_ATTEMPT_LIMIT {
            assert_eq!(store.verify(noisy, "000000"), PairVerdict::Denied);
        }
        assert_eq!(store.verify(noisy, "123456"), PairVerdict::RateLimited);
        // A different source is unaffected.
        assert_eq!(store.verify(other, "123456"), PairVerdict::Ok);
    }

    #[test]
    fn fixed_store_never_rotates_or_touches_the_filesystem() {
        let store = PairCodeStore::fixed(Some("launch-token"));
        assert_eq!(store.verify("127.0.0.1".parse().unwrap(), "launch-token"), PairVerdict::Ok);
        assert_eq!(store.snapshot().expires_at_ms, 0);
        assert!(store.last_write_error().is_none());
    }

    #[test]
    fn an_atomic_write_leaves_no_temp_file_behind() {
        let dir = temp_dir("atomic");
        let store = PairCodeStore::persisted(&dir, "123456");
        store.reset();
        let leftovers: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.file_name().to_string_lossy().to_string())
            .filter(|name| name.ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "temp files left: {leftovers:?}");
    }
}
