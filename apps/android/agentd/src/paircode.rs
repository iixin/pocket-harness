//! Read-only view of the Rust Host's pairing code.
//!
//! `agentd` no longer invents a code. The in-process Rust Host is the single
//! signer and persists it in `<filesDir>/rhost/pair-code.json` (see
//! `dsh-rust/crates/host/src/paircode.rs`). Both run inside the app's `:agent`
//! process, so `agentd` can read the same app-private file directly:
//!
//! * one writer (the Rust Host), many readers (`agentd`, the Settings page);
//! * the Host replaces the file atomically, so a reader sees either the old or
//!   the new complete document;
//! * the expiry is part of the document, so `agentd` rejects an expired code
//!   instead of silently accepting one the Host no longer honours.
//!
//! Nothing here writes the file or logs the code.

use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

const JSON_FILE: &str = "pair-code.json";
const TEXT_FILE: &str = "pair-code.txt";

/// One read of the shared code.
#[derive(Debug, Clone)]
pub struct SharedCode {
    pub code: String,
    /// Epoch milliseconds; `0` means "no expiry known" (legacy text fallback).
    pub expires_at_ms: i64,
}

impl SharedCode {
    pub fn is_live(&self) -> bool {
        self.expires_at_ms == 0 || now_ms() < self.expires_at_ms
    }

    pub fn expires_in_secs(&self) -> u64 {
        let now = now_ms();
        if self.expires_at_ms <= now {
            0
        } else {
            ((self.expires_at_ms - now) / 1000) as u64
        }
    }
}

/// Resolves the Host state file and reads it on demand (a cheap small-file
/// read; every pairing request and the 3 s status tick call it).
#[derive(Debug, Clone)]
pub struct SharedPairCode {
    root: PathBuf,
}

impl SharedPairCode {
    pub fn new(rhost_dir: PathBuf) -> Self {
        Self { root: rhost_dir }
    }

    /// `Some` when a six-digit code is available, including an expired one so
    /// callers can tell "expired" from "Host never wrote a code".
    pub fn read(&self) -> Option<SharedCode> {
        self.read_json().or_else(|| self.read_text())
    }

    fn read_json(&self) -> Option<SharedCode> {
        let text = fs::read_to_string(self.root.join(JSON_FILE)).ok()?;
        let value: serde_json::Value = serde_json::from_str(&text).ok()?;
        let code = value.get("code").and_then(|value| value.as_str())?.trim();
        if !is_six_digits(code) {
            return None;
        }
        let expires_at_ms = value
            .get("expiresAt")
            .and_then(|value| value.as_i64())
            .or_else(|| {
                value
                    .get("expiresAt")
                    .and_then(|value| value.as_u64())
                    .map(|value| value as i64)
            })
            .unwrap_or(0);
        Some(SharedCode {
            code: code.to_string(),
            expires_at_ms,
        })
    }

    /// Compatibility for a state directory written by an older Host: the plain
    /// six-digit mirror has no expiry, so it is treated as live.
    fn read_text(&self) -> Option<SharedCode> {
        let text = fs::read_to_string(self.root.join(TEXT_FILE)).ok()?;
        let code = text.trim();
        if !is_six_digits(code) {
            return None;
        }
        Some(SharedCode {
            code: code.to_string(),
            expires_at_ms: 0,
        })
    }
}

fn is_six_digits(value: &str) -> bool {
    value.len() == 6 && value.bytes().all(|byte| byte.is_ascii_digit())
}

pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "agentd-paircode-{tag}-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn reads_the_host_json_and_its_expiry() {
        let dir = temp_dir("json");
        let expires = now_ms() + 60_000;
        fs::write(
            dir.join(JSON_FILE),
            format!(r#"{{"version":1,"code":"123456","issuedAt":0,"expiresAt":{expires}}}"#),
        )
        .unwrap();
        let code = SharedPairCode::new(dir).read().unwrap();
        assert_eq!(code.code, "123456");
        assert!(code.is_live());
        assert!(code.expires_in_secs() > 0);
    }

    #[test]
    fn an_expired_document_is_reported_as_expired() {
        let dir = temp_dir("expired");
        fs::write(
            dir.join(JSON_FILE),
            r#"{"version":1,"code":"123456","issuedAt":0,"expiresAt":1}"#,
        )
        .unwrap();
        let code = SharedPairCode::new(dir).read().unwrap();
        assert!(!code.is_live());
        assert_eq!(code.expires_in_secs(), 0);
    }

    #[test]
    fn falls_back_to_the_plain_text_mirror() {
        let dir = temp_dir("text");
        fs::write(dir.join(TEXT_FILE), "654321").unwrap();
        let code = SharedPairCode::new(dir).read().unwrap();
        assert_eq!(code.code, "654321");
        assert!(code.is_live());
    }

    #[test]
    fn a_missing_or_malformed_document_reads_as_none() {
        let dir = temp_dir("missing");
        assert!(SharedPairCode::new(dir.clone()).read().is_none());
        fs::write(dir.join(JSON_FILE), "{not json").unwrap();
        assert!(SharedPairCode::new(dir).read().is_none());
    }
}
