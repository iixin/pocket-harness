//! Cookie jar: one host URL plus the `v1.` browser cookie issued by `/?token=`.

use std::path::{Path, PathBuf};

use serde_json::{json, Value};

#[derive(Debug, Clone)]
pub struct CookieJar {
    pub url: String,
    pub cookie: String,
}

impl CookieJar {
    pub fn to_wire(&self) -> Value {
        json!({ "url": self.url, "cookie": self.cookie })
    }
}

pub fn default_path() -> PathBuf {
    if let Ok(path) = std::env::var("DSH_RUST_COOKIE_JAR") {
        if !path.trim().is_empty() {
            return PathBuf::from(path);
        }
    }
    let home = std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .unwrap_or_else(|_| ".".to_string());
    PathBuf::from(home).join(".dsh-rust").join("cookie.json")
}

pub fn load(path: &Path) -> Option<CookieJar> {
    let raw = std::fs::read_to_string(path).ok()?;
    let value: Value = serde_json::from_str(&raw).ok()?;
    let url = value.get("url")?.as_str()?.to_string();
    let cookie = value.get("cookie")?.as_str()?.to_string();
    (!url.is_empty() && !cookie.is_empty()).then_some(CookieJar { url, cookie })
}

pub fn save(path: &Path, jar: &CookieJar) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let body = serde_json::to_string_pretty(&jar.to_wire()).unwrap_or_default();
    std::fs::write(path, body + "\n")
}
