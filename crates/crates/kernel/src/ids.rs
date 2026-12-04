//! Id generation without pulling in `uuid`/`getrandom`.
//!
//! These ids are session/message/call identifiers, not secrets: a time+pid
//! seeded xorshift is enough and keeps the dependency surface tiny.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn seed() -> u64 {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let counter = COUNTER
        .fetch_add(1, Ordering::Relaxed)
        .wrapping_mul(0x9E37_79B9_7F4A_7C15);
    nanos ^ ((std::process::id() as u64) << 32) ^ counter
}

fn xorshift(state: &mut u64) -> u64 {
    let mut x = *state;
    x ^= x << 13;
    x ^= x >> 7;
    x ^= x << 17;
    *state = x;
    x
}

/// A random-looking RFC 4122 v4 formatted id (not cryptographically random).
pub fn uuid_v4() -> String {
    let mut state = seed();
    let mut bytes = [0u8; 16];
    let hi = xorshift(&mut state).to_be_bytes();
    let lo = xorshift(&mut state).to_be_bytes();
    bytes[..8].copy_from_slice(&hi);
    bytes[8..].copy_from_slice(&lo);
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let mut out = String::with_capacity(36);
    for (index, byte) in bytes.iter().enumerate() {
        if matches!(index, 4 | 6 | 8 | 10) {
            out.push('-');
        }
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

/// `prefix-<uuid>` — the DSH id idiom (`session-…`, `msg-…`, `call-…`).
pub fn new_id(prefix: &str) -> String {
    format!("{prefix}-{}", uuid_v4())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn ids_are_unique_and_formatted() {
        let ids: HashSet<String> = (0..100).map(|_| new_id("session")).collect();
        assert_eq!(ids.len(), 100);
        for id in &ids {
            assert!(id.starts_with("session-"));
            assert_eq!(id.len(), "session-".len() + 36);
        }
    }
}
