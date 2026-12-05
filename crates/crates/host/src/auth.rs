//! Browser-cookie auth, mirroring `client-connection/src/browser-auth.ts`.
//!
//! * cookie name: `dsh-auth-` + base64url(SHA-256(authority));
//! * cookie value: `v1.<b64url(payload)>.<b64url(HMAC-SHA256(secret, payload))>`
//!   with `payload = {version, authority, issuedAt, expiresAt}`;
//! * `GET /?token=<pairingCode>` exchanges the phone's **single** pairing code
//!   (see [`crate::paircode`]) for that cookie.
//!
//! The cookie-signing secret lives only in memory and dies with the process.
//! The code itself is owned by [`PairCodeStore`], so it can expire, rotate and
//! rate-limit without restarting the Host.

use std::net::IpAddr;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;

use serde_json::json;

use crate::crypto::{base64url_decode, base64url_encode, hmac_sha256, sha256};
use crate::http::Request;
use crate::paircode::{PairCodeSnapshot, PairCodeStore, PairVerdict};

const COOKIE_PREFIX: &str = "dsh-auth-";
const MAX_AGE_MS: i64 = 24 * 60 * 60 * 1000;

pub struct Auth {
    secret: [u8; 32],
    pair_code: Arc<PairCodeStore>,
    /// Cookies issued at or before this instant are rejected. Set by
    /// "unpair all" so rotating the six-digit code also kills browser sessions
    /// that were minted before the click (they are signed with an in-memory
    /// secret and otherwise live for 24 h).
    revoked_before_ms: AtomicI64,
}

impl std::fmt::Debug for Auth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Auth")
            .field("token", &"<pairing-code-store>")
            .finish()
    }
}

impl Auth {
    pub fn new(pair_code: Arc<PairCodeStore>) -> Self {
        Self {
            secret: process_secret(),
            pair_code,
            revoked_before_ms: AtomicI64::new(0),
        }
    }

    /// The current code (rotates first when the TTL elapsed). Never log it.
    pub fn token(&self) -> String {
        self.pair_code.snapshot().code
    }

    pub fn pair_code(&self) -> &Arc<PairCodeStore> {
        &self.pair_code
    }

    /// Rotate the code now and invalidate every cookie issued so far
    /// (`/__host/pair/reset`, the phone's "unpair all").
    pub fn reset_code(&self) -> PairCodeSnapshot {
        self.revoke_sessions();
        self.pair_code.reset()
    }

    /// Invalidate every cookie issued up to now. Idempotent; a cookie minted
    /// after this call carries a later `issuedAt` and verifies normally.
    pub fn revoke_sessions(&self) {
        self.revoked_before_ms.store(now_ms(), Ordering::SeqCst);
    }

    /// Timestamp used by tests/diagnostics; 0 means "nothing revoked".
    pub fn revoked_before_ms(&self) -> i64 {
        self.revoked_before_ms.load(Ordering::SeqCst)
    }

    /// Cookie name bound to the request authority (`Host` header, with port).
    pub fn cookie_name(authority: &str) -> String {
        format!("{COOKIE_PREFIX}{}", base64url_encode(&sha256(authority.as_bytes())))
    }

    pub fn issue_cookie(&self, authority: &str) -> String {
        let now = now_ms();
        let payload = json!({
            "version": 1,
            "authority": authority,
            "issuedAt": now,
            "expiresAt": now + MAX_AGE_MS,
        })
        .to_string();
        let body = base64url_encode(payload.as_bytes());
        let signature = base64url_encode(&hmac_sha256(&self.secret, body.as_bytes()));
        format!("v1.{body}.{signature}")
    }

    pub fn verify_cookie(&self, authority: &str, value: &str) -> bool {
        let mut parts = value.split('.');
        let (Some("v1"), Some(body), Some(signature), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return false;
        };
        let expected = base64url_encode(&hmac_sha256(&self.secret, body.as_bytes()));
        if !constant_time_eq(expected.as_bytes(), signature.as_bytes()) {
            return false;
        }
        let Some(payload) = base64url_decode(body) else {
            return false;
        };
        let Ok(payload) = serde_json::from_slice::<serde_json::Value>(&payload) else {
            return false;
        };
        if payload.get("version").and_then(|value| value.as_i64()) != Some(1) {
            return false;
        }
        if payload.get("authority").and_then(|value| value.as_str()) != Some(authority) {
            return false;
        }
        let now = now_ms();
        let issued_at = payload.get("issuedAt").and_then(|value| value.as_i64()).unwrap_or(0);
        let expires_at = payload.get("expiresAt").and_then(|value| value.as_i64()).unwrap_or(0);
        // `unpair all` revokes every cookie issued at or before the reset. The
        // check is <= so two events in the same millisecond fail closed.
        let revoked_before = self.revoked_before_ms.load(Ordering::SeqCst);
        if revoked_before > 0 && issued_at <= revoked_before {
            return false;
        }
        issued_at <= now && now < expires_at
    }

    pub fn verify_token(&self, source: IpAddr, presented: &str) -> bool {
        self.check_token(source, presented) == PairVerdict::Ok
    }

    /// Verify one code submission, distinguishing "wrong" from "rate limited"
    /// so the HTTP layer can answer 429 instead of a misleading 401.
    pub fn check_token(&self, source: IpAddr, presented: &str) -> PairVerdict {
        self.pair_code.verify(source, presented)
    }

    pub fn cookie_value(request: &Request) -> Option<String> {
        let authority = request.host();
        let name = Self::cookie_name(&authority);
        let header = request.header("cookie")?;
        for pair in header.split(';') {
            let pair = pair.trim();
            let Some((key, value)) = pair.split_once('=') else {
                continue;
            };
            if key.trim() == name {
                return Some(value.trim().to_string());
            }
        }
        None
    }

    pub fn is_authenticated(&self, request: &Request) -> bool {
        let authority = request.host();
        match Self::cookie_value(request) {
            Some(value) => self.verify_cookie(&authority, &value),
            None => false,
        }
    }

    /// `Set-Cookie` header value for a successful token exchange.
    pub fn set_cookie_header(&self, authority: &str, cookie: &str) -> String {
        format!(
            "{}={cookie}; Max-Age={}; Path=/; HttpOnly; SameSite=Strict",
            Self::cookie_name(authority),
            MAX_AGE_MS / 1000
        )
    }
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0)
}

fn process_secret() -> [u8; 32] {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos() as u64)
        .unwrap_or(0);
    let mut material = Vec::new();
    material.extend_from_slice(&nanos.to_be_bytes());
    material.extend_from_slice(&std::process::id().to_be_bytes());
    material.extend_from_slice(format!("{:?}", std::thread::current().id()).as_bytes());
    sha256(&material)
}

/// Constant-time comparison for the cookie signature.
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn request_with(host: &str, cookie: Option<&str>) -> Request {
        let mut headers = HashMap::new();
        headers.insert("host".to_string(), host.to_string());
        if let Some(cookie) = cookie {
            headers.insert("cookie".to_string(), cookie.to_string());
        }
        Request {
            method: "GET".into(),
            path: "/".into(),
            raw_query: String::new(),
            query: HashMap::new(),
            headers,
            body: Vec::new(),
        }
    }

    #[test]
    fn cookie_name_is_derived_from_the_authority() {
        let name = Auth::cookie_name("127.0.0.1:14856");
        assert!(name.starts_with("dsh-auth-"));
        assert_ne!(name, Auth::cookie_name("127.0.0.1:14857"));
        // base64url only, no padding
        assert!(!name.contains('='));
        assert!(!name.contains('+'));
        assert!(!name.contains('/'));
    }

    #[test]
    fn issued_cookie_verifies_only_for_its_authority() {
        let auth = Auth::new(Arc::new(PairCodeStore::fixed(None)));
        let cookie = auth.issue_cookie("127.0.0.1:8080");
        assert!(auth.verify_cookie("127.0.0.1:8080", &cookie));
        assert!(!auth.verify_cookie("127.0.0.1:8081", &cookie));
        assert!(!auth.verify_cookie("127.0.0.1:8080", "v1.bad.signature"));
        assert!(!auth.verify_cookie("127.0.0.1:8080", "v2.a.b"));
    }

    #[test]
    fn request_authentication_reads_the_named_cookie() {
        let auth = Auth::new(Arc::new(PairCodeStore::fixed(Some("launch-token"))));
        let cookie = auth.issue_cookie("localhost:9");
        let header = format!("{}={cookie}", Auth::cookie_name("localhost:9"));
        assert!(auth.is_authenticated(&request_with("localhost:9", Some(&header))));
        assert!(!auth.is_authenticated(&request_with("localhost:9", None)));
        assert!(!auth.is_authenticated(&request_with(
            "localhost:9",
            Some("dsh-auth-other=whatever")
        )));
    }

    #[test]
    fn token_comparison_is_exact() {
        let auth = Auth::new(Arc::new(PairCodeStore::fixed(Some("abc"))));
        let source: IpAddr = "127.0.0.1".parse().unwrap();
        assert!(auth.verify_token(source, "abc"));
        assert!(!auth.verify_token(source, "abd"));
        assert!(!auth.verify_token(source, ""));
    }

    #[test]
    fn revoking_sessions_rejects_old_cookies_and_accepts_new_ones() {
        let auth = Auth::new(Arc::new(PairCodeStore::fixed(Some("123456"))));
        let old = auth.issue_cookie("127.0.0.1:9");
        assert!(auth.verify_cookie("127.0.0.1:9", &old));

        auth.revoke_sessions();
        assert!(!auth.verify_cookie("127.0.0.1:9", &old));
        assert!(auth.revoked_before_ms() > 0);

        // A cookie minted afterwards has a strictly later issuedAt.
        std::thread::sleep(std::time::Duration::from_millis(2));
        let fresh = auth.issue_cookie("127.0.0.1:9");
        assert!(auth.verify_cookie("127.0.0.1:9", &fresh));
    }

    #[test]
    fn reset_code_rotates_the_code_and_revokes_old_cookies() {
        let auth = Auth::new(Arc::new(PairCodeStore::fixed(Some("123456"))));
        let source: IpAddr = "10.144.0.9".parse().unwrap();
        let cookie = auth.issue_cookie("10.144.0.9:18080");
        let old_code = auth.token();
        let snapshot = auth.reset_code();
        assert_ne!(snapshot.code, old_code);
        assert_eq!(auth.check_token(source, &old_code), PairVerdict::Denied);
        assert_eq!(auth.check_token(source, &snapshot.code), PairVerdict::Ok);
        assert!(!auth.verify_cookie("10.144.0.9:18080", &cookie));
    }
}
