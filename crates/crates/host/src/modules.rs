//! The **local client-module registry** and the composed shell document.
//!
//! The official Host serves a shell document that a browser can only boot when
//! three things are present:
//!
//! 1. the official `@deepseek-ai/dsh-web-frontend/dist/index.html` (the Vite
//!    entry, styles and vendor chunks);
//! 2. a `__DSH_BOOT__` object listing every client module (`rev`, `release`,
//!    `entries`, `batches`) plus the boot injections around it;
//! 3. `/plugins/??<id>/client.js&rev=…` combo URLs answering each module's
//!    `lib/client.js` from the official install.
//!
//! This module owns all three:
//!
//! - the **module table** (the official `__DSH_BOOT__` shape) is checked in at
//!   `assets/client-modules.json` - it is the official Host's own boot output,
//!   captured once, so no live Host is needed to compose the document;
//! - the **bundles** are read live out of the official install (`app.asar`,
//!   `<id>/lib/client.js` or `lib/client.browser.js`), so a DSH upgrade updates
//!   them automatically; the few profile plugins that are not installed there
//!   are embedded in the table as base64;
//! - the shell document is composed from the official `dist/index.html` plus the
//!   boot injections (`<base>`, the boot background, the `__DSH_*` configs, the
//!   module-loader queue shim, the preload hints, the bootstrap `<script>`, the
//!   `__DSH_BOOT__` object and the `<body>` scripts), in the official order;
//! - `/plugins/??<spec>,<spec>` combo URLs are answered from that registry.
//!
//! Semantics are the JS reference's (`packages/protocol-cli/src/host/modules.mjs`), which
//! byte-compared its composed document against the live Host.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};

use crate::asar::{self, AsarArchive, DistSource};
use crate::crypto::{base64_decode, hex, sha1};

/// The checked-in module table (official Host boot output, `version: 1`).
pub const EMBEDDED_TABLE: &str = include_str!("../assets/client-modules.json");

/// The official boot background, injected into `<head>` so the first paint is
/// already themed (`host-webserver/src/injections.ts`, observed verbatim).
pub const BOOT_STYLE: &str = ":root{color-scheme:light}body{background-color:#fff;--dsh-boot-bg:#fff}@media(prefers-color-scheme:dark){:root{color-scheme:dark}body{background-color:#151517;--dsh-boot-bg:#151517}}";

/// The module-loader queue shim: it collects `window.__ModuleLoader__.load(...)`
/// registrations until the bootstrap module (`dsh-client-modules`) calls
/// `create()`. Byte-compatible with the official injection because the
/// bootstrap module's error messages reference it.
pub const MODULE_LOADER_SHIM: &str = r#"(()=>{
const pendingQueue=[]
window.__ModuleLoader__={
  mode:"queue",
  pendingQueue,
  load(registration){pendingQueue.push(registration)},
  create(options){
    if(this.mode!=="queue")throw new Error("client-modules: window.__ModuleLoader__.create called after module-system boot")
    const index=pendingQueue.findIndex(registration=>registration.id==="@deepseek-ai/dsh-client-modules")
    const registration=pendingQueue[index]
    if(registration===undefined)throw new Error("client-modules: HTML did not preload @deepseek-ai/dsh-client-modules/client.js")
    pendingQueue.splice(index,1)
    const exports=registration.factory(specifier=>{
      throw new Error('client-modules: @deepseek-ai/dsh-client-modules/client.js requested external "'+specifier+'" before the module system existed')
    })
    if(typeof exports!=="object"||exports===null||typeof exports.createClientModuleSystem!=="function"||typeof exports.apply!=="function"){
      throw new Error("client-modules: @deepseek-ai/dsh-client-modules/client.js did not export the bootstrap module face")
    }
    return exports.createClientModuleSystem(this,{id:registration.id,exports},options)
  }
}
})()"#;

/// The official `<body>` injection: theme preference + the boot-ready promise
/// the shell awaits (observed verbatim).
pub const BODY_SCRIPTS: &str = r#"<script>(() => {
  const preference = "system"
  const systemDark = preference === 'system'
    && typeof matchMedia !== 'undefined'
    && matchMedia('(prefers-color-scheme: dark)').matches
  const dark = preference === 'dark' || systemDark
  document.documentElement.dataset.dsThemeSource = preference
  document.body.toggleAttribute('data-ds-dark-theme', dark)
  document.body.style.setProperty("--dsh-content-font-size", "14px")
  document.body.style.setProperty("--dsh-code-font-size", "11px")
  document.body.style.setProperty("--dsh-terminal-font-size", "13px")
})()</script><script>(globalThis.__DSH_BOOT_READY__ ??= Promise.withResolvers()).resolve()</script>"#;

/// `__DSH_<NAME>__` injections before `__DSH_BOOT__` (official order).
const CONFIG_ORDER: &[(&str, &str)] = &[
    ("contact", "__DSH_CONTACT_CONFIG__"),
    ("accountNotifications", "__DSH_ACCOUNT_NOTIFICATIONS_CONFIG__"),
];

/// Configs injected after `__DSH_BOOT__` (official order).
const TRAILING_CONFIG_ORDER: &[(&str, &str)] = &[
    ("shortcuts", "__DSH_SHORTCUTS_CONFIG__"),
    ("documentPreview", "__DSH_DOCUMENT_PREVIEW_CONFIG__"),
    ("modelsOnboarding", "__DSH_MODELS_ONBOARDING__"),
    ("remoteAccess", "__DSH_REMOTE_ACCESS__"),
    ("connectionRecovery", "__DSH_CONNECTION_RECOVERY__"),
    ("devicesBoot", "__DSH_DEVICES_BOOT__"),
];

/// Where a package's client bundle lives inside the official install.
fn asar_candidates(id: &str) -> [String; 4] {
    [
        format!("dsh/node_modules/{id}/lib/client.js"),
        format!("dsh/node_modules/{id}/lib/client.browser.js"),
        format!("node_modules/{id}/lib/client.js"),
        format!("node_modules/{id}/lib/client.browser.js"),
    ]
}

/// One parsed combo spec (`??<id>/client.js&rev=…,<id>/client.js…`).
#[derive(Debug, Clone, PartialEq)]
pub struct Combo {
    pub ids: Vec<String>,
    pub rev: Option<String>,
}

/// Parse the combo search string (`URL.search`, i.e. starting with `??`).
pub fn parse_combo(search: &str) -> Option<Combo> {
    let rest = search.strip_prefix("??")?;
    let mut ids = Vec::new();
    let mut rev = None;
    for spec in rest.split(',') {
        let spec = spec.trim();
        if spec.is_empty() {
            continue;
        }
        let (path, query) = match spec.split_once('&') {
            Some((path, query)) => (path, Some(query)),
            None => (spec, None),
        };
        let id = path.strip_suffix("/client.js")?;
        if id.is_empty() {
            return None;
        }
        ids.push(id.to_string());
        if let Some(query) = query {
            if let Some(value) = query.strip_prefix("rev=") {
                rev = Some(value.to_string());
            }
        }
    }
    if ids.is_empty() {
        return None;
    }
    Some(Combo { ids, rev })
}

/// Strip the trailing `//# sourceMappingURL=…` comment and re-emit it in the
/// official shape (`??<id>/client.js.map&rev=<rev>`), like the Host's composer.
fn rewrite_source_map(text: &str, id: &str, rev: &str) -> String {
    let stripped = match text.find("//# sourceMappingURL=") {
        Some(at) => {
            let end = text[at..]
                .find('\n')
                .map(|offset| at + offset)
                .unwrap_or(text.len());
            format!("{}{}", &text[..at], &text[end..])
        }
        None => text.to_string(),
    };
    format!("{stripped};\n//# sourceMappingURL=??{id}/client.js.map&rev={rev}\n")
}

fn escape_attribute(value: &str) -> String {
    value.replace('&', "&amp;").replace('"', "&quot;")
}

/// Locate the end (byte index just past `>`) of the first `<name …>` tag.
fn tag_end(html: &str, name: &str) -> Option<usize> {
    let lower = html.to_ascii_lowercase();
    let mut from = 0;
    while let Some(found) = lower[from..].find(&format!("<{name}")) {
        let at = from + found;
        // `<head` must not be `<header`
        let after = lower.as_bytes().get(at + 1 + name.len()).copied();
        let valid = matches!(after, Some(b'>') | Some(b' ') | Some(b'\t') | Some(b'\r') | Some(b'\n'));
        if valid {
            return lower[at..].find('>').map(|offset| at + offset + 1);
        }
        from = at + 1;
    }
    None
}

fn insert_after(html: &str, at: usize, fragment: &str) -> String {
    let mut out = String::with_capacity(html.len() + fragment.len());
    out.push_str(&html[..at]);
    out.push_str(fragment);
    out.push_str(&html[at..]);
    out
}

/// MIME table mirrored from `dsh-host-frontend-static/lib/index.js`.
pub fn mime_of(path: &str) -> &'static str {
    let extension = path
        .rsplit_once('.')
        .map(|(_, extension)| extension.to_ascii_lowercase())
        .unwrap_or_default();
    match extension.as_str() {
        "html" => "text/html; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "json" | "map" => "application/json",
        "png" => "image/png",
        "svg" => "image/svg+xml",
        "webmanifest" => "application/manifest+json",
        "ico" => "image/x-icon",
        "woff2" => "font/woff2",
        "woff" => "font/woff",
        "ttf" => "font/ttf",
        "gif" => "image/gif",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "gz" => "application/gzip",
        "wasm" => "application/wasm",
        _ => "application/octet-stream",
    }
}

/// A client-module registry backed by the module table plus the official
/// install's own bundle files.
pub struct ModuleRegistry {
    table: Value,
    available: bool,
    dist: Option<DistSource>,
    archive: Option<Arc<AsarArchive>>,
    /// Install tree on disk (`<root>/dist/**`, `<root>/modules/dsh/node_modules/…`).
    /// Used on Android, where there is no asar.
    install_root: Option<PathBuf>,
    cache: Mutex<HashMap<String, Vec<u8>>>,
    fixture_bundles: HashMap<String, Vec<u8>>,
    table_source: String,
    install: Option<String>,
}

impl ModuleRegistry {
    /// Load the checked-in table and, when the official install is present, its
    /// archive and shell `dist/`.
    pub fn from_install() -> Self {
        match asar::open_install() {
            Some((archive, dist)) => Self::from_parts(
                EMBEDDED_TABLE,
                "embedded",
                Some(archive),
                Some(dist),
            ),
            None => Self::from_parts(EMBEDDED_TABLE, "embedded", None, None),
        }
    }

    /// Load the checked-in table plus an **extracted install tree** on disk.
    ///
    /// Layout produced by the Android app (`assets/official` → files dir):
    ///
    /// ```text
    /// <root>/dist/**                        shell (same files as the asar's dist/)
    /// <root>/modules/dsh/node_modules/**    per client-module client.js + assets
    /// ```
    ///
    /// This is the simplest Android path: the Java side copies the APK assets to
    /// app-private storage once, then hands the directory over as a plain path,
    /// so no `AAssetManager` plumbing is needed in Rust and every read failure is
    /// a normal `None` with a path that can be inspected on the device.
    pub fn from_install_dir(root: impl AsRef<Path>) -> Self {
        let root = root.as_ref().to_path_buf();
        let dist = DistSource::Dir {
            root: root.join("dist"),
        };
        let mut registry =
            Self::from_parts(EMBEDDED_TABLE, "embedded", None, Some(dist));
        registry.install = Some(format!("dir:{}", root.display()));
        registry.install_root = Some(root);
        registry
    }

    /// Load a table from JSON text with no official install (tests).
    pub fn from_table_json(table_json: &str) -> Self {
        Self::from_parts(table_json, "json", None, None)
    }

    /// Load a table from JSON text plus an explicit shell `dist/` source
    /// (tests: the official document without an official install).
    pub fn from_table_with_dist(table_json: &str, dist: DistSource) -> Self {
        Self::from_parts(table_json, "json", None, Some(dist))
    }

    fn from_parts(
        table_json: &str,
        source: &str,
        archive: Option<Arc<AsarArchive>>,
        dist: Option<DistSource>,
    ) -> Self {
        let table: Value = serde_json::from_str(table_json).unwrap_or(Value::Null);
        let available = table.get("version").and_then(Value::as_u64) == Some(1)
            && table.get("boot").map(Value::is_object).unwrap_or(false)
            && table
                .get("boot")
                .and_then(|boot| boot.get("entries"))
                .map(Value::is_array)
                .unwrap_or(false)
            && table
                .get("boot")
                .and_then(|boot| boot.get("batches"))
                .map(Value::is_array)
                .unwrap_or(false);
        let mut fixture_bundles = HashMap::new();
        if let Some(bundles) = table.get("bundles").and_then(Value::as_object) {
            for (id, encoded) in bundles {
                if let Some(text) = encoded.as_str() {
                    if let Some(bytes) = base64_decode(text) {
                        fixture_bundles.insert(id.clone(), bytes);
                    }
                }
            }
        }
        let install_label = archive
            .as_ref()
            .map(|archive| archive.path().display().to_string());
        Self {
            table,
            available,
            dist,
            archive,
            install_root: None,
            cache: Mutex::new(HashMap::new()),
            fixture_bundles,
            table_source: source.to_string(),
            install: install_label,
        }
    }

    /// An unavailable registry: every consumer degrades instead of panicking.
    pub fn unavailable() -> Self {
        Self::from_parts("{}", "none", None, None)
    }

    pub fn available(&self) -> bool {
        self.available
    }

    pub fn dist_available(&self) -> bool {
        self.dist.is_some() && self.available
    }

    /// The module table served as `__DSH_BOOT__`.
    pub fn boot(&self) -> Value {
        self.table
            .get("boot")
            .cloned()
            .unwrap_or_else(|| json!({ "rev": "local", "entries": [], "batches": [] }))
    }

    pub fn boot_rev(&self) -> String {
        self.boot()
            .get("rev")
            .and_then(Value::as_str)
            .unwrap_or("local")
            .to_string()
    }

    pub fn entry_ids(&self) -> Vec<String> {
        self.boot()
            .get("entries")
            .and_then(Value::as_array)
            .map(|entries| {
                entries
                    .iter()
                    .filter_map(|entry| entry.get("id").and_then(Value::as_str))
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default()
    }

    fn entry_rev(&self, id: &str) -> String {
        self.boot()
            .get("entries")
            .and_then(Value::as_array)
            .and_then(|entries| {
                entries
                    .iter()
                    .find(|entry| entry.get("id").and_then(Value::as_str) == Some(id))
            })
            .and_then(|entry| entry.get("rev"))
            .and_then(Value::as_str)
            .unwrap_or("local")
            .to_string()
    }

    /// Where module files live below the install root (asar paths are at the
    /// archive root; the extracted Android tree keeps them under `modules/`).
    fn install_prefix(&self) -> &'static str {
        if self.install_root.is_some() {
            "modules/"
        } else {
            ""
        }
    }

    fn install_has(&self, relative: &str) -> bool {
        if let Some(root) = &self.install_root {
            return root
                .join(format!("{}{relative}", self.install_prefix()))
                .is_file();
        }
        self.archive
            .as_ref()
            .map(|archive| archive.has(relative))
            .unwrap_or(false)
    }

    fn install_read(&self, relative: &str) -> Option<Vec<u8>> {
        if let Some(root) = &self.install_root {
            return asar::read_within(root, &format!("{}{relative}", self.install_prefix()));
        }
        self.archive.as_ref()?.read(relative)
    }

    fn asar_file(&self, id: &str) -> Option<String> {
        if self.install_root.is_none() && self.archive.is_none() {
            return None;
        }
        if let Some(file) = self
            .table
            .get("entries")
            .and_then(|entries| entries.get(id))
            .and_then(|meta| meta.get("file"))
            .and_then(Value::as_str)
        {
            if self.install_has(file) {
                return Some(file.to_string());
            }
        }
        asar_candidates(id)
            .into_iter()
            .find(|candidate| self.install_has(candidate))
    }

    /// The bundle bytes for one module id (source-map URL normalised).
    pub fn module_body(&self, id: &str) -> Option<Vec<u8>> {
        if let Some(cached) = self
            .cache
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .get(id)
            .cloned()
        {
            return Some(cached);
        }
        let rev = self.entry_rev(id);
        let body = self
            .asar_file(id)
            .and_then(|file| self.install_read(&file))
            .map(|raw| rewrite_source_map(&String::from_utf8_lossy(&raw), id, &rev).into_bytes())
            .or_else(|| self.fixture_bundles.get(id).cloned())?;
        self.cache
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .insert(id.to_string(), body.clone());
        Some(body)
    }

    /// Answer one combo request. `None` = not a combo, or a module is unknown.
    pub fn combo(&self, search: &str) -> Option<(Vec<u8>, Vec<String>)> {
        let combo = parse_combo(search)?;
        let mut body = Vec::new();
        for id in &combo.ids {
            body.extend_from_slice(&self.module_body(id)?);
        }
        Some((body, combo.ids))
    }

    /// Read one shell `dist/` asset.
    pub fn dist_asset(&self, relative: &str) -> Option<Vec<u8>> {
        self.dist.as_ref()?.read(relative)
    }

    /// Read one **client-module asset** (`/plugins/<id>/assets/<file>`), e.g. the
    /// composer's whale animation (`require.asset('plugins/<id>/assets/…')`).
    /// `relative` is the path after `/plugins/`.
    pub fn module_asset(&self, relative: &str) -> Option<Vec<u8>> {
        if self.install_root.is_none() && self.archive.is_none() {
            return None;
        }
        let mut segments = relative.splitn(2, '/');
        let first = segments.next()?;
        let (id, rest) = if first.starts_with('@') {
            let rest = segments.next()?;
            let mut parts = rest.splitn(2, '/');
            let second = parts.next()?;
            (format!("{first}/{second}"), parts.next()?)
        } else {
            (first.to_string(), segments.next()?)
        };
        if rest.split('/').any(|segment| segment == ".." || segment == ".") {
            return None;
        }
        for candidate in [
            format!("dsh/node_modules/{id}/lib/{rest}"),
            format!("dsh/node_modules/{id}/{rest}"),
            format!("node_modules/{id}/lib/{rest}"),
            format!("node_modules/{id}/{rest}"),
        ] {
            if let Some(bytes) = self.install_read(&candidate) {
                return Some(bytes);
            }
        }
        None
    }

    /// The composed shell document: official `dist/index.html` plus the boot
    /// injections, in the official order.
    pub fn compose_index(&self) -> Option<String> {
        if !self.available {
            return None;
        }
        let html = String::from_utf8(self.dist_asset("index.html")?).ok()?;
        self.compose(&html)
    }

    /// Compose a given `dist/index.html` text (testable without an install).
    pub fn compose(&self, dist_html: &str) -> Option<String> {
        if !self.available {
            return None;
        }
        let boot = self.boot();
        let configs = self.table.get("configs").cloned().unwrap_or_else(|| json!({}));
        let mut head = String::new();
        head.push_str("<base href=\"./\">");
        head.push_str(&format!("<style>{BOOT_STYLE}</style>"));
        for (key, name) in CONFIG_ORDER {
            if let Some(value) = configs.get(*key) {
                head.push_str(&format!(
                    "<script>globalThis[\"{name}\"] = {}</script>",
                    serde_json::to_string(value).unwrap_or_else(|_| "null".into())
                ));
            }
        }
        head.push_str(&format!("<script>{MODULE_LOADER_SHIM}</script>"));
        let batches = boot
            .get("batches")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        for batch in &batches {
            if batch.get("phase").and_then(Value::as_str) != Some("application") {
                continue;
            }
            if let Some(url) = batch.get("url").and_then(Value::as_str) {
                head.push_str(&format!(
                    "<link rel=\"preload\" as=\"script\" href=\"{}\">",
                    escape_attribute(url)
                ));
            }
        }
        for batch in &batches {
            if batch.get("phase").and_then(Value::as_str) != Some("bootstrap") {
                continue;
            }
            if let Some(url) = batch.get("url").and_then(Value::as_str) {
                head.push_str(&format!("<script src=\"{}\"></script>", escape_attribute(url)));
            }
        }
        head.push_str(&format!(
            "<script>globalThis[\"__DSH_BOOT__\"] = {}</script>",
            serde_json::to_string(&boot).unwrap_or_else(|_| "{}".into())
        ));
        for (key, name) in TRAILING_CONFIG_ORDER {
            if let Some(value) = configs.get(*key) {
                head.push_str(&format!(
                    "<script>globalThis[\"{name}\"] = {}</script>",
                    serde_json::to_string(value).unwrap_or_else(|_| "null".into())
                ));
            }
        }
        let head_at = tag_end(dist_html, "head")?;
        let mut html = insert_after(dist_html, head_at, &head);
        if let Some(body_at) = tag_end(&html, "body") {
            html = insert_after(&html, body_at, BODY_SCRIPTS);
        }
        Some(html)
    }

    /// The plugin inventory rows the settings panel renders.
    pub fn plugin_entries(&self) -> Vec<Value> {
        let mut entries = vec![json!({
            "entryId": "include",
            "moduleName": "cordis:include",
            "enabled": true,
            "fiberPhase": "active",
            "readOnlyReason": "unaddressable",
        })];
        for id in self.entry_ids() {
            let short = id
                .strip_prefix("@deepseek-ai/")
                .unwrap_or(id.as_str())
                .to_string();
            entries.push(json!({
                "entryId": format!("include:{short}"),
                "moduleName": id,
                "enabled": true,
                "fiberPhase": "active",
                "readOnlyReason": "management-required",
            }));
        }
        entries
    }

    /// `pluginInventory/list` value.
    pub fn plugin_inventory(&self) -> Value {
        json!({
            "entries": self.plugin_entries(),
            "agentPresets": [],
            "managementAvailable": true,
        })
    }

    /// `pluginManager/listBundles` value.
    pub fn plugin_bundles(&self) -> Value {
        let release = self.boot().get("release").cloned().unwrap_or(Value::Null);
        let version = release
            .get("version")
            .and_then(Value::as_str)
            .unwrap_or("local");
        let rows: Vec<Value> = self
            .plugin_entries()
            .into_iter()
            .filter(|entry| {
                entry
                    .get("moduleName")
                    .and_then(Value::as_str)
                    .map(|name| name.starts_with("@deepseek-ai/"))
                    .unwrap_or(false)
            })
            .map(|entry| {
                let row_id = entry
                    .get("entryId")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim_start_matches("include:")
                    .to_string();
                json!({
                    "rowId": row_id,
                    "moduleName": entry.get("moduleName").cloned().unwrap_or(Value::Null),
                    "entryId": entry.get("entryId").cloned().unwrap_or(Value::Null),
                })
            })
            .collect();
        json!([{
            "name": "rust-host/local-client-modules",
            "official": false,
            "availability": "installation",
            "version": version,
            "description": "Local client-module registry composed by the Rust host (assets/client-modules.json)",
            "meta": {
                "title": "rust-host/local-client-modules",
                "description": "Local client-module registry composed by the Rust host",
            },
            "enabled": true,
            "installed": true,
            "optional": false,
            "removable": false,
            "readOnlyReason": "management-required",
            "rows": rows,
        }])
    }

    /// Health/debug snapshot (`GET /__host/modules`).
    pub fn snapshot(&self) -> Value {
        let entries = self.entry_ids();
        let mut from_asar = 0;
        let mut from_fixture = 0;
        let mut missing = 0;
        for id in &entries {
            if self.asar_file(id).is_some() {
                from_asar += 1;
            } else if self.fixture_bundles.contains_key(id) {
                from_fixture += 1;
            } else {
                missing += 1;
            }
        }
        json!({
            "available": self.available,
            "table": self.table_source,
            "install": self.install,
            "dist": self.dist.as_ref().map(DistSource::describe),
            "bootRev": self.boot_rev(),
            "modules": entries.len(),
            "batches": self
                .boot()
                .get("batches")
                .and_then(Value::as_array)
                .map(Vec::len)
                .unwrap_or(0),
            "asar": from_asar,
            "fixtureBundles": from_fixture,
            "missing": missing,
            "release": self.boot().get("release").cloned().unwrap_or(Value::Null),
        })
    }

    /// Recompute one module's revision from its bytes (dev rebuild support).
    pub fn rebuild(&self, id: &str) -> Option<String> {
        if !self.available {
            return None;
        }
        let bytes = self
            .asar_file(id)
            .and_then(|file| self.install_read(&file))
            .or_else(|| self.fixture_bundles.get(id).cloned())?;
        let rev = hex(&sha1(&bytes))[..12].to_string();
        self.cache
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .remove(id);
        Some(rev)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn registry() -> ModuleRegistry {
        // A table shaped like the checked-in one, with an in-memory bundle so
        // the combo path works without the official install.
        let table = json!({
            "version": 1,
            "boot": {
                "rev": "testrev",
                "release": { "version": "0.0.0-test" },
                "entries": [
                    { "id": "@deepseek-ai/dsh-client-modules", "rev": "aaa", "url": "plugins/??@deepseek-ai/dsh-client-modules/client.js&rev=aaa" },
                    { "id": "@deepseek-ai/dsh-client-ui-chat", "rev": "bbb", "url": "plugins/??@deepseek-ai/dsh-client-ui-chat/client.js&rev=bbb" },
                ],
                "batches": [
                    { "phase": "bootstrap", "url": "plugins/??@deepseek-ai/dsh-client-modules/client.js&rev=aaa", "rev": "aaa", "entries": ["@deepseek-ai/dsh-client-modules"] },
                    { "phase": "application", "url": "plugins/??@deepseek-ai/dsh-client-ui-chat/client.js&rev=bbb", "rev": "bbb", "entries": ["@deepseek-ai/dsh-client-ui-chat"] },
                ],
            },
            "configs": { "contact": { "contactFormUrl": "x" }, "shortcuts": { "stopSequenceMs": 500 } },
            "entries": {},
            "bundles": {
                "@deepseek-ai/dsh-client-modules": crate::crypto::base64_encode(b"register(bootstrap)"),
                "@deepseek-ai/dsh-client-ui-chat": crate::crypto::base64_encode(b"register(chat)"),
            },
        });
        ModuleRegistry::from_table_json(&table.to_string())
    }

    #[test]
    fn an_extracted_install_directory_serves_dist_and_modules() {
        // The Android shape: the APK's assets are copied to a plain directory
        // (dist/ + modules/dsh/node_modules/…) and the Host reads it directly.
        let root = std::env::temp_dir().join(format!(
            "dsh-install-dir-{}-{}",
            std::process::id(),
            &hex(&sha1(b"install-dir-test"))[..12]
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("dist/assets")).unwrap();
        std::fs::write(
            root.join("dist/index.html"),
            "<html><head></head><body></body></html>",
        )
        .unwrap();
        std::fs::write(root.join("dist/assets/index-test.js"), "console.log(1)").unwrap();
        let module_dir = root.join(
            "modules/dsh/node_modules/@deepseek-ai/dsh-client-modules/lib",
        );
        std::fs::create_dir_all(&module_dir).unwrap();
        std::fs::write(
            module_dir.join("client.js"),
            "window.__ModuleLoader__.load({id:`@deepseek-ai/dsh-client-modules`,factory:()=>{}});\n//# sourceMappingURL=client.js.map\n",
        )
        .unwrap();

        let registry = ModuleRegistry::from_install_dir(&root);
        assert!(registry.available());
        assert!(registry.dist_available());
        assert_eq!(
            registry.dist_asset("index.html").as_deref(),
            Some(&b"<html><head></head><body></body></html>"[..])
        );
        assert!(registry.compose_index().is_some());
        assert_eq!(
            registry.dist_asset("assets/index-test.js").as_deref(),
            Some(&b"console.log(1)"[..])
        );

        let body = registry
            .module_body("@deepseek-ai/dsh-client-modules")
            .expect("module body from the install dir");
        let text = String::from_utf8_lossy(&body);
        assert!(text.contains("__ModuleLoader__"), "{text}");
        assert!(
            text.contains(
                "sourceMappingURL=??@deepseek-ai/dsh-client-modules/client.js.map&rev="
            ),
            "{text}"
        );

        let snapshot = registry.snapshot();
        assert!(snapshot["dist"]
            .as_str()
            .unwrap_or_default()
            .starts_with("dir:"));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn parses_the_official_combo_search_string() {
        let combo = parse_combo("??@deepseek-ai/dsh-client-modules/client.js&rev=9a53").unwrap();
        assert_eq!(combo.ids, ["@deepseek-ai/dsh-client-modules"]);
        assert_eq!(combo.rev.as_deref(), Some("9a53"));

        let combo = parse_combo("??a/client.js&rev=1,b/client.js&rev=1").unwrap();
        assert_eq!(combo.ids, ["a", "b"]);
        assert!(parse_combo("/plugins/??a/client.js").is_none());
        assert!(parse_combo("??a/other.js").is_none());
        assert!(parse_combo("??").is_none());
    }

    #[test]
    fn composes_the_official_boot_injections_in_order() {
        let registry = registry();
        let html = registry
            .compose("<!doctype html><html><head>\n<title>DeepSeek Harness</title></head><body><div id=\"root\"></div></body></html>")
            .expect("composed");
        assert!(html.contains("<base href=\"./\">"), "{html}");
        assert!(html.contains(BOOT_STYLE));
        assert!(html.contains("__DSH_CONTACT_CONFIG__"));
        assert!(html.contains("__DSH_SHORTCUTS_CONFIG__"));
        assert!(html.contains("__ModuleLoader__"));
        assert!(html.contains("<link rel=\"preload\" as=\"script\" href=\"plugins/??@deepseek-ai/dsh-client-ui-chat/client.js&amp;rev=bbb\">"));
        assert!(html.contains("<script src=\"plugins/??@deepseek-ai/dsh-client-modules/client.js&amp;rev=aaa\"></script>"));
        assert!(html.contains("globalThis[\"__DSH_BOOT__\"] = {"));
        assert!(html.contains("\"rev\":\"testrev\""));
        assert!(html.contains("__DSH_BOOT_READY__"));
        // Order: base → style → configs → shim → preload → bootstrap → boot → trailing configs.
        let index = |needle: &str| html.find(needle).unwrap_or_else(|| panic!("missing {needle}"));
        assert!(index("<base href=\"./\">") < index("<style>"));
        assert!(index("__DSH_CONTACT_CONFIG__") < index("__ModuleLoader__"));
        assert!(index("__ModuleLoader__") < index("rel=\"preload\""));
        assert!(index("rel=\"preload\"") < index("<script src="));
        assert!(index("<script src=") < index("__DSH_BOOT__"));
        assert!(index("__DSH_BOOT__") < index("__DSH_SHORTCUTS_CONFIG__"));
        assert!(index("__DSH_SHORTCUTS_CONFIG__") < index("__DSH_BOOT_READY__"));
        // Body insert must stay inside <body>.
        assert!(html.contains("<body><script>"));
    }

    #[test]
    fn serves_combos_from_the_module_table() {
        let registry = registry();
        let (body, ids) = registry
            .combo("??@deepseek-ai/dsh-client-modules/client.js&rev=aaa,@deepseek-ai/dsh-client-ui-chat/client.js&rev=bbb")
            .expect("combo");
        let text = String::from_utf8(body).unwrap();
        assert_eq!(ids.len(), 2);
        assert!(text.starts_with("register(bootstrap)"));
        assert!(text.contains("register(chat)"));
        assert!(registry.combo("??nope/client.js").is_none());
        assert!(!registry.available() || registry.dist_asset("index.html").is_none());
    }

    #[test]
    fn the_embedded_table_is_usable() {
        let registry = ModuleRegistry::from_parts(EMBEDDED_TABLE, "embedded", None, None);
        assert!(registry.available());
        // The live table carries 83 entries (the fixture bundles added the
        // `dsh-plugin-*` profile modules); `/__host/stats` reports the same.
        assert_eq!(registry.entry_ids().len(), 83);
        let batches = registry.boot()["batches"].as_array().unwrap().len();
        assert_eq!(batches, 3);
        // The phone-side profile plugins are embedded as base64 and must decode.
        assert!(registry.module_body("dsh-plugin-peers").is_some());
        assert!(registry.module_body("dsh-plugin-voice-stream").is_some());
        assert!(registry.module_body("@deepseek-ai/dsh-client-ui-chat").is_none());
    }

    #[test]
    fn source_maps_are_rewritten_in_the_official_shape() {
        let text = "code();\n//# sourceMappingURL=data:application/json;base64,xx\n";
        let rewritten = rewrite_source_map(text, "a/b", "rev1");
        assert!(rewritten.starts_with("code();\n"));
        assert!(rewritten.ends_with(";\n//# sourceMappingURL=??a/b/client.js.map&rev=rev1\n"));
        assert!(!rewritten.contains("data:application/json"));
    }
}
