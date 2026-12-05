//! The Host's own **workspace registry** and **notification channels**.
//!
//! Everything the official shell sees in the sidebar is one of three things:
//!
//! - `workspace/follow`: a `baseline` with `{items, archivedSessionIds,
//!   pinnedSessionIds}` and increments (`upsert`, `remove`, `order`,
//!   `archived`, `pinned`);
//! - `session/control`: a `baseline` with one sequenced projection per Session,
//!   then `projection` frames;
//! - `$events`: a `ready` frame and then `emit` frames (`api-session/added`).
//!
//! This module owns the registry and the fan-out; the stream plumbing lives in
//! `streams.rs`, the mux framing in `mux.rs`. Shapes follow the JS reference
//! (`packages/protocol-cli/src/host/state.mjs`) which was captured from the live Host.
//!
//! The registry starts with **one** workspace (the kernel's working directory),
//! so a fresh host already renders a sidebar row a Session can be created in.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};

use dsh_kernel::event::now_ms;
use dsh_kernel::ids::uuid_v4;
use serde_json::{json, Map, Value};

use crate::store::{SessionMeta, Store};

/// One Workspace row (`WorkspaceEntry` on the wire).
#[derive(Debug, Clone)]
pub struct Workspace {
    pub workspace_id: String,
    pub path: String,
    pub title: String,
    pub session_ids: Vec<String>,
    pub created_at: String,
    pub updated_at: String,
}

impl Workspace {
    pub fn to_wire(&self) -> Value {
        json!({
            "workspaceId": self.workspace_id,
            "path": self.path,
            "title": self.title,
            "sessionIds": self.session_ids,
            "createdAt": self.created_at,
            "updatedAt": self.updated_at,
        })
    }
}

#[derive(Debug, Default)]
struct Registry {
    items: Vec<Workspace>,
    archived: Vec<String>,
    pinned: Vec<String>,
}

/// ISO-8601 UTC with milliseconds (`new Date().toISOString()`), without pulling
/// in a date library.
pub fn iso_now() -> String {
    let ms = now_ms();
    let seconds = ms.div_euclid(1000);
    let millis = ms.rem_euclid(1000);
    let days = seconds.div_euclid(86_400);
    let second_of_day = seconds.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{millis:03}Z",
        second_of_day / 3600,
        (second_of_day % 3600) / 60,
        second_of_day % 60
    )
}

/// Howard Hinnant's `civil_from_days` (days since the Unix epoch → y/m/d).
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if month <= 2 { year + 1 } else { year }, month, day)
}

fn basename(path: &str) -> String {
    Path::new(path)
        .file_name()
        .map(|name| name.to_string_lossy().to_string())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| path.to_string())
}

fn resolve_path(path: &str) -> PathBuf {
    match std::fs::canonicalize(path) {
        Ok(resolved) => resolved,
        Err(_) => {
            let candidate = PathBuf::from(path);
            if candidate.is_absolute() {
                candidate
            } else {
                std::env::current_dir()
                    .unwrap_or_else(|_| PathBuf::from("."))
                    .join(candidate)
            }
        }
    }
}

/// The registry plus its three subscriber sets.
pub struct HostState {
    inner: Mutex<Registry>,
    workspace_subs: Mutex<Vec<Sender<Value>>>,
    control_subs: Mutex<Vec<Sender<Value>>>,
    host_subs: Mutex<Vec<Sender<Value>>>,
    /// Local user layer of `settings/*`, keyed by namespace: `(revision, value)`.
    settings: Mutex<HashMap<String, (u64, Value)>>,
    /// Persisted Session metadata, keyed by Session id.
    session_index: Mutex<BTreeMap<String, SessionMeta>>,
    store: Option<Arc<Store>>,
    home: String,
}

impl HostState {
    /// A state with no workspace; [`Self::initialize_default`] adds one.
    pub fn new(home: impl Into<String>) -> Self {
        Self {
            inner: Mutex::new(Registry::default()),
            workspace_subs: Mutex::new(Vec::new()),
            control_subs: Mutex::new(Vec::new()),
            host_subs: Mutex::new(Vec::new()),
            settings: Mutex::new(HashMap::new()),
            session_index: Mutex::new(BTreeMap::new()),
            store: None,
            home: home.into(),
        }
    }

    /// Rehydrate the registry, settings overlay and Session index from disk.
    /// The kernel has already been restored; this only re-links the index rows
    /// to their workspace entries.
    pub fn restore(
        home: impl Into<String>,
        store: Arc<Store>,
        registry: Option<Value>,
        settings: Option<Value>,
        sessions: Vec<SessionMeta>,
    ) -> Self {
        let registry = registry
            .as_ref()
            .map(registry_from_value)
            .unwrap_or_default();
        let settings = settings
            .as_ref()
            .map(settings_from_value)
            .unwrap_or_default();
        let mut index = BTreeMap::new();
        for meta in sessions {
            index.insert(meta.session_id.clone(), meta);
        }
        let state = Self {
            inner: Mutex::new(registry),
            workspace_subs: Mutex::new(Vec::new()),
            control_subs: Mutex::new(Vec::new()),
            host_subs: Mutex::new(Vec::new()),
            settings: Mutex::new(settings),
            session_index: Mutex::new(index),
            store: Some(store),
            home: home.into(),
        };
        // Re-link restored Sessions to their workspace rows without waiting for
        // the UI to notice they are missing from the sidebar.
        state.relink_sessions();
        state
    }

    pub fn home(&self) -> &str {
        &self.home
    }

    pub fn store(&self) -> Option<&Arc<Store>> {
        self.store.as_ref()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Registry> {
        self.inner
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    /// Write the registry snapshot (a no-op for in-memory states).
    fn persist_registry(&self) {
        if let Some(store) = &self.store {
            store.save_registry(&self.registry_value());
        }
    }

    /// Write the settings overlay snapshot (a no-op for in-memory states).
    fn persist_settings(&self) {
        let Some(store) = &self.store else {
            return;
        };
        let settings = self
            .settings
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let mut namespaces = Map::new();
        for (ns, (revision, value)) in settings.iter() {
            namespaces.insert(
                ns.clone(),
                json!({ "revision": revision, "value": value }),
            );
        }
        drop(settings);
        store.save_settings(&json!({ "namespaces": namespaces }));
    }

    // ------------------------------------------------------------ session index

    /// Record/update one Session's metadata and persist the whole index.
    pub fn record_session(&self, meta: SessionMeta) {
        self.record_sessions(vec![meta]);
    }

    /// Bulk version of [`Self::record_session`] (one disk write).
    pub fn record_sessions(&self, metas: Vec<SessionMeta>) {
        if metas.is_empty() {
            return;
        }
        let snapshot: Vec<SessionMeta> = {
            let mut index = self
                .session_index
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            for meta in metas {
                index.insert(meta.session_id.clone(), meta);
            }
            index.values().cloned().collect()
        };
        if let Some(store) = &self.store {
            store.save_session_index(&snapshot);
        }
    }

    /// Add every indexed Session to the workspace its metadata names, when the
    /// workspace does not list it yet. Sessions whose workspace id is gone (or
    /// absent) fall back to the first workspace, so a restored Session never
    /// disappears from the sidebar because its registry entry was lost.
    /// Used once at startup (restored state).
    pub fn relink_sessions(&self) {
        let links: Vec<(String, String)> = {
            let meta_index = self
                .session_index
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            let registry = self.inner.lock().unwrap_or_else(|poison| poison.into_inner());
            let default_workspace = registry
                .items
                .first()
                .map(|workspace| workspace.workspace_id.clone());
            meta_index
                .values()
                .filter_map(|meta| {
                    let workspace_id = meta
                        .workspace_id
                        .clone()
                        .filter(|id| registry.items.iter().any(|item| &item.workspace_id == id))
                        .or_else(|| default_workspace.clone())?;
                    let workspace = registry
                        .items
                        .iter()
                        .find(|item| item.workspace_id == workspace_id)?;
                    (!workspace.session_ids.iter().any(|id| id == &meta.session_id))
                        .then(|| (workspace_id, meta.session_id.clone()))
                })
                .collect()
        };
        if links.is_empty() {
            return;
        }
        {
            let mut registry = self.inner.lock().unwrap_or_else(|poison| poison.into_inner());
            for (workspace_id, session_id) in links {
                if let Some(workspace) = registry
                    .items
                    .iter_mut()
                    .find(|item| item.workspace_id == workspace_id)
                {
                    workspace.session_ids.insert(0, session_id);
                    workspace.updated_at = iso_now();
                }
            }
        }
        self.persist_registry();
    }

    pub fn session_meta(&self, session_id: &str) -> Option<SessionMeta> {
        self.session_index
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .get(session_id)
            .cloned()
    }

    pub fn session_metas(&self) -> Vec<SessionMeta> {
        self.session_index
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .values()
            .cloned()
            .collect()
    }

    // ------------------------------------------------------------ subscribers

    pub fn subscribe_workspace(&self, sender: Sender<Value>) {
        self.workspace_subs
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .push(sender);
    }

    pub fn subscribe_control(&self, sender: Sender<Value>) {
        self.control_subs
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .push(sender);
    }

    pub fn subscribe_host(&self, sender: Sender<Value>) {
        self.host_subs
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .push(sender);
    }

    fn broadcast(set: &Mutex<Vec<Sender<Value>>>, frame: &Value) {
        let mut subscribers = set.lock().unwrap_or_else(|poison| poison.into_inner());
        subscribers.retain(|sender| sender.send(frame.clone()).is_ok());
    }

    pub fn emit_workspace(&self, frame: Value) {
        Self::broadcast(&self.workspace_subs, &frame);
    }

    pub fn emit_control(&self, frame: Value) {
        Self::broadcast(&self.control_subs, &frame);
    }

    pub fn emit_host(&self, frame: Value) {
        Self::broadcast(&self.host_subs, &frame);
    }

    /// `$events` `api-session/*` notification.
    pub fn emit_session_notification(&self, kind: &str, summary: &Value) {
        self.emit_host(json!({ "type": "emit", "event": kind, "args": [summary] }));
    }

    // --------------------------------------------------------------- baseline

    pub fn registry_value(&self) -> Value {
        let registry = self.lock();
        json!({
            "items": registry.items.iter().map(Workspace::to_wire).collect::<Vec<Value>>(),
            "archivedSessionIds": registry.archived,
            "pinnedSessionIds": registry.pinned,
        })
    }

    pub fn baseline_frame(&self) -> Value {
        json!({ "type": "baseline", "value": self.registry_value() })
    }

    pub fn workspace_ids(&self) -> Vec<String> {
        self.lock()
            .items
            .iter()
            .map(|item| item.workspace_id.clone())
            .collect()
    }

    pub fn workspace(&self, workspace_id: &str) -> Option<Workspace> {
        self.lock()
            .items
            .iter()
            .find(|item| item.workspace_id == workspace_id)
            .cloned()
    }

    // ----------------------------------------------------------------- writes

    /// Ensure at least one workspace exists (the host's own working directory).
    /// Returns the created workspace when one was added.
    pub fn initialize_default(&self, path: &str) -> Option<Workspace> {
        if !self.lock().items.is_empty() {
            return None;
        }
        let created = self.create_workspace(path, None).ok()?.0;
        Some(created)
    }

    /// `workspace/create` → `(workspace, created)`.
    pub fn create_workspace(
        &self,
        path: &str,
        title: Option<&str>,
    ) -> Result<(Workspace, bool), String> {
        if path.trim().is_empty() {
            return Err("workspace path is required".into());
        }
        let absolute = resolve_path(path);
        if !absolute.is_dir() {
            return Err(format!(
                "workspace path is not a directory: {}",
                absolute.display()
            ));
        }
        let absolute = absolute.to_string_lossy().to_string();
        let mut registry = self.lock();
        if let Some(existing) = registry.items.iter().find(|item| item.path == absolute) {
            return Ok((existing.clone(), false));
        }
        let now = iso_now();
        let workspace = Workspace {
            workspace_id: uuid_v4(),
            title: title
                .map(str::trim)
                .filter(|title| !title.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| basename(&absolute)),
            path: absolute,
            session_ids: Vec::new(),
            created_at: now.clone(),
            updated_at: now,
        };
        registry.items.insert(0, workspace.clone());
        drop(registry);
        self.emit_workspace(json!({ "type": "upsert", "workspace": workspace.to_wire() }));
        self.persist_registry();
        Ok((workspace, true))
    }

    pub fn rename_workspace(&self, workspace_id: &str, title: &str) -> Option<Value> {
        let updated = {
            let mut registry = self.lock();
            let workspace = registry
                .items
                .iter_mut()
                .find(|item| item.workspace_id == workspace_id)?;
            workspace.title = title.to_string();
            workspace.updated_at = iso_now();
            workspace.clone()
        };
        self.emit_workspace(json!({ "type": "upsert", "workspace": updated.to_wire() }));
        self.persist_registry();
        Some(json!({ "workspace": updated.to_wire() }))
    }

    pub fn delete_workspace(&self, workspace_id: &str) -> bool {
        let removed = {
            let mut registry = self.lock();
            let before = registry.items.len();
            registry.items.retain(|item| item.workspace_id != workspace_id);
            registry.items.len() != before
        };
        if removed {
            self.emit_workspace(json!({ "type": "remove", "workspaceId": workspace_id }));
            self.persist_registry();
        }
        removed
    }

    pub fn insert_workspace_before(
        &self,
        workspace_id: &str,
        before: Option<&str>,
    ) -> Option<Value> {
        let ids = {
            let mut registry = self.lock();
            let index = registry
                .items
                .iter()
                .position(|item| item.workspace_id == workspace_id)?;
            let workspace = registry.items.remove(index);
            let insert_at = match before {
                Some(before) => match registry
                    .items
                    .iter()
                    .position(|item| item.workspace_id == before)
                {
                    Some(position) => position,
                    None => registry.items.len(),
                },
                None => 0,
            };
            registry.items.insert(insert_at, workspace);
            registry
                .items
                .iter()
                .map(|item| item.workspace_id.clone())
                .collect::<Vec<String>>()
        };
        self.emit_workspace(json!({ "type": "order", "workspaceIds": ids }));
        self.persist_registry();
        Some(json!({ "workspaceIds": ids }))
    }

    pub fn insert_session_before(
        &self,
        workspace_id: &str,
        session_id: &str,
        before: Option<&str>,
    ) -> Option<Value> {
        let updated = {
            let mut registry = self.lock();
            let workspace = registry
                .items
                .iter_mut()
                .find(|item| item.workspace_id == workspace_id)?;
            workspace.session_ids.retain(|id| id != session_id);
            let insert_at = match before {
                Some(before) => workspace
                    .session_ids
                    .iter()
                    .position(|id| id == before)
                    .unwrap_or(workspace.session_ids.len()),
                None => 0,
            };
            workspace.session_ids.insert(insert_at, session_id.to_string());
            workspace.updated_at = iso_now();
            workspace.clone()
        };
        self.emit_workspace(json!({ "type": "upsert", "workspace": updated.to_wire() }));
        self.persist_registry();
        Some(json!({ "workspace": updated.to_wire() }))
    }

    /// Ensure a Session id is a member of a Workspace (`session/create`),
    /// emitting `upsert`.
    pub fn add_session_to_workspace(&self, workspace_id: &str, session_id: &str) -> Option<Workspace> {
        let updated = {
            let mut registry = self.lock();
            let workspace = registry
                .items
                .iter_mut()
                .find(|item| item.workspace_id == workspace_id)?;
            if !workspace.session_ids.iter().any(|id| id == session_id) {
                workspace.session_ids.insert(0, session_id.to_string());
            }
            workspace.updated_at = iso_now();
            workspace.clone()
        };
        self.emit_workspace(json!({ "type": "upsert", "workspace": updated.to_wire() }));
        self.persist_registry();
        Some(updated)
    }

    pub fn archive_session(&self, session_id: &str, stop_activity: bool) -> Value {
        let current = {
            let mut registry = self.lock();
            if !registry.archived.iter().any(|id| id == session_id) {
                registry.archived.push(session_id.to_string());
            }
            registry.archived.clone()
        };
        self.emit_workspace(json!({ "type": "archived", "archivedSessionIds": current }));
        self.persist_registry();
        let _ = stop_activity;
        json!({ "archivedSessionIds": current })
    }

    pub fn unarchive_session(&self, session_id: &str) -> Value {
        let current = {
            let mut registry = self.lock();
            registry.archived.retain(|id| id != session_id);
            registry.archived.clone()
        };
        self.emit_workspace(json!({ "type": "archived", "archivedSessionIds": current }));
        self.persist_registry();
        json!({ "archivedSessionIds": current })
    }

    pub fn pin_session(&self, session_id: &str) -> Value {
        let current = {
            let mut registry = self.lock();
            if !registry.pinned.iter().any(|id| id == session_id) {
                registry.pinned.push(session_id.to_string());
            }
            registry.pinned.clone()
        };
        self.emit_workspace(json!({ "type": "pinned", "pinnedSessionIds": current }));
        self.persist_registry();
        json!({ "pinnedSessionIds": current })
    }

    pub fn unpin_session(&self, session_id: &str) -> Value {
        let current = {
            let mut registry = self.lock();
            registry.pinned.retain(|id| id != session_id);
            registry.pinned.clone()
        };
        self.emit_workspace(json!({ "type": "pinned", "pinnedSessionIds": current }));
        self.persist_registry();
        json!({ "pinnedSessionIds": current })
    }

    /// `settings/describe` value: the local user layer per namespace.
    pub fn settings_describe(&self) -> Value {
        let settings = self.settings.lock().unwrap_or_else(|poison| poison.into_inner());
        let mut namespaces: Vec<Value> = settings
            .iter()
            .map(|(ns, (revision, value))| settings_view(ns, *revision, value))
            .collect();
        namespaces.sort_by(|left, right| {
            left.get("ns")
                .and_then(Value::as_str)
                .unwrap_or("")
                .cmp(right.get("ns").and_then(Value::as_str).unwrap_or(""))
        });
        json!({
            "writable": true,
            "hasDocument": true,
            "namespaces": namespaces,
        })
    }

    /// `settings/mutate {ns, ops}` (path-addressed `set`/`unset`).
    pub fn settings_mutate(&self, ns: &str, ops: &[Value]) -> Value {
        let mut settings = self.settings.lock().unwrap_or_else(|poison| poison.into_inner());
        let (revision, current) = settings.get(ns).cloned().unwrap_or((0, json!({})));
        let next = apply_ops(&current, ops);
        settings.insert(ns.to_string(), (revision + 1, next.clone()));
        drop(settings);
        self.persist_settings();
        settings_view(ns, revision + 1, &next)
    }

    /// `settings/update {ns, patch}` (deep merge).
    pub fn settings_update(&self, ns: &str, patch: &Value) -> Value {
        let mut settings = self.settings.lock().unwrap_or_else(|poison| poison.into_inner());
        let (revision, current) = settings.get(ns).cloned().unwrap_or((0, json!({})));
        let next = merge(&current, patch);
        settings.insert(ns.to_string(), (revision + 1, next.clone()));
        drop(settings);
        self.persist_settings();
        settings_view(ns, revision + 1, &next)
    }

    /// `settings/replace {ns, value}`.
    pub fn settings_replace(&self, ns: &str, value: &Value) -> Value {
        let mut settings = self.settings.lock().unwrap_or_else(|poison| poison.into_inner());
        let (revision, _) = settings.get(ns).cloned().unwrap_or((0, json!({})));
        let next = if value.is_object() { value.clone() } else { json!({}) };
        settings.insert(ns.to_string(), (revision + 1, next.clone()));
        drop(settings);
        self.persist_settings();
        settings_view(ns, revision + 1, &next)
    }
}

fn settings_view(ns: &str, revision: u64, section: &Value) -> Value {
    json!({
        "autoGenerate": false,
        "ns": ns,
        "schema": { "type": "object", "dict": {} },
        "value": section,
        "base": {},
        "user": section,
        "applies": "live",
        "secrets": [],
        "revision": revision,
    })
}

/// Rebuild the registry from its persisted wire value.
fn registry_from_value(value: &Value) -> Registry {
    let mut registry = Registry::default();
    if let Some(items) = value.get("items").and_then(Value::as_array) {
        for item in items {
            let Some(workspace_id) = item.get("workspaceId").and_then(Value::as_str) else {
                continue;
            };
            let path = item
                .get("path")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let title = item
                .get("title")
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(|| basename(&path));
            let session_ids = item
                .get("sessionIds")
                .and_then(Value::as_array)
                .map(|ids| {
                    ids.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default();
            let now = iso_now();
            registry.items.push(Workspace {
                workspace_id: workspace_id.to_string(),
                path,
                title,
                session_ids,
                created_at: item
                    .get("createdAt")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .unwrap_or_else(|| now.clone()),
                updated_at: item
                    .get("updatedAt")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .unwrap_or(now),
            });
        }
    }
    registry.archived = string_list(value.get("archivedSessionIds"));
    registry.pinned = string_list(value.get("pinnedSessionIds"));
    registry
}

fn string_list(value: Option<&Value>) -> Vec<String> {
    value
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

/// Rebuild the settings overlay from its persisted value
/// (`{namespaces: {ns: {revision, value}}}`).
fn settings_from_value(value: &Value) -> HashMap<String, (u64, Value)> {
    let mut settings = HashMap::new();
    let Some(namespaces) = value.get("namespaces").and_then(Value::as_object) else {
        eprintln!("[store] settings overlay has no namespaces object; starting empty");
        return settings;
    };
    for (ns, entry) in namespaces {
        let revision = entry
            .get("revision")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let section = entry
            .get("value")
            .filter(|value| value.is_object())
            .cloned()
            .unwrap_or_else(|| json!({}));
        settings.insert(ns.clone(), (revision, section));
    }
    settings
}

fn merge(base: &Value, patch: &Value) -> Value {
    match (base, patch) {
        (Value::Object(left), Value::Object(right)) => {
            let mut out = left.clone();
            for (key, value) in right {
                let merged = match out.get(key) {
                    Some(existing) if existing.is_object() && value.is_object() => merge(existing, value),
                    _ => value.clone(),
                };
                out.insert(key.clone(), merged);
            }
            Value::Object(out)
        }
        _ => patch.clone(),
    }
}

fn set_path(node: &mut Value, path: &[String], value: Value) {
    if path.len() == 1 {
        if let Value::Object(map) = node {
            map.insert(path[0].clone(), value);
        }
        return;
    }
    if let Value::Object(map) = node {
        if !map.get(&path[0]).map(Value::is_object).unwrap_or(false) {
            map.insert(path[0].clone(), json!({}));
        }
        if let Some(child) = map.get_mut(&path[0]) {
            set_path(child, &path[1..], value);
        }
    }
}

fn unset_path(node: &mut Value, path: &[String]) {
    if path.len() == 1 {
        if let Value::Object(map) = node {
            map.remove(&path[0]);
        }
        return;
    }
    if let Value::Object(map) = node {
        if map.get(&path[0]).map(Value::is_object).unwrap_or(false) {
            if let Some(child) = map.get_mut(&path[0]) {
                unset_path(child, &path[1..]);
            }
        }
    }
}

fn apply_ops(section: &Value, ops: &[Value]) -> Value {
    let mut current = if section.is_object() {
        section.clone()
    } else {
        json!({})
    };
    for op in ops {
        let path: Vec<String> = op
            .get("path")
            .and_then(Value::as_array)
            .map(|path| {
                path.iter()
                    .map(|part| match part {
                        Value::String(text) => text.clone(),
                        other => other.to_string(),
                    })
                    .collect()
            })
            .unwrap_or_default();
        if path.is_empty() {
            continue;
        }
        match op.get("op").and_then(Value::as_str).unwrap_or_default() {
            "unset" => unset_path(&mut current, &path),
            "set" => set_path(
                &mut current,
                &path,
                op.get("value").cloned().unwrap_or(Value::Null),
            ),
            _ => {}
        }
    }
    current
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("dsh-host-state-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn iso_timestamps_are_utc_with_millis() {
        let stamp = iso_now();
        assert_eq!(stamp.len(), 24, "{stamp}");
        assert!(stamp.ends_with('Z'), "{stamp}");
        assert_eq!(&stamp[4..5], "-");
        assert_eq!(&stamp[10..11], "T");
    }

    #[test]
    fn a_default_workspace_is_created_once() {
        let dir = temp_dir("default");
        let state = HostState::new("/home/test");
        assert!(state.workspace_ids().is_empty());
        let created = state.initialize_default(&dir.to_string_lossy()).expect("created");
        assert_eq!(state.workspace_ids(), vec![created.workspace_id.clone()]);
        assert!(state.initialize_default(&dir.to_string_lossy()).is_none());
        let baseline = state.baseline_frame();
        assert_eq!(baseline["type"], "baseline");
        assert_eq!(baseline["value"]["items"].as_array().unwrap().len(), 1);
        assert_eq!(
            baseline["value"]["items"][0]["path"],
            dir.canonicalize().unwrap().to_string_lossy().to_string()
        );
    }

    #[test]
    fn workspace_writes_emit_increment_frames() {
        let dir = temp_dir("increments");
        let state = HostState::new("/home/test");
        let (sender, receiver) = std::sync::mpsc::channel();
        state.subscribe_workspace(sender);

        let (workspace, created) = state.create_workspace(&dir.to_string_lossy(), Some("W")).unwrap();
        assert!(created);
        let frame = receiver.recv_timeout(std::time::Duration::from_secs(1)).unwrap();
        assert_eq!(frame["type"], "upsert");
        assert_eq!(frame["workspace"]["workspaceId"], workspace.workspace_id);
        assert_eq!(frame["workspace"]["title"], "W");

        state
            .add_session_to_workspace(&workspace.workspace_id, "session-1")
            .unwrap();
        let frame = receiver.recv_timeout(std::time::Duration::from_secs(1)).unwrap();
        assert_eq!(frame["workspace"]["sessionIds"][0], "session-1");

        state.archive_session("session-1", false);
        let frame = receiver.recv_timeout(std::time::Duration::from_secs(1)).unwrap();
        assert_eq!(frame["type"], "archived");
        assert_eq!(frame["archivedSessionIds"][0], "session-1");

        assert!(state.delete_workspace(&workspace.workspace_id));
        let frame = receiver.recv_timeout(std::time::Duration::from_secs(1)).unwrap();
        assert_eq!(frame["type"], "remove");
    }

    #[test]
    fn a_restored_session_falls_back_to_the_only_workspace() {
        let dir = temp_dir("relink");
        let state = HostState::new("/home/test");
        state.record_session(SessionMeta {
            session_id: "session-orphan".into(),
            cwd: dir.to_string_lossy().to_string(),
            agent_preset: "standard".into(),
            workspace_id: Some("workspace-gone".into()),
            title: None,
            created_at: 1,
            updated_at: 2,
            last_prompt_at: None,
            blank: false,
            turn: 1,
        });
        state.initialize_default(&dir.to_string_lossy());
        state.relink_sessions();
        let baseline = state.baseline_frame();
        assert_eq!(
            baseline["value"]["items"][0]["sessionIds"][0],
            "session-orphan",
            "a Session whose workspace vanished must still reach the sidebar: {baseline}"
        );
    }

    #[test]
    fn a_missing_directory_is_rejected() {
        let state = HostState::new("/home/test");
        let error = state
            .create_workspace("/definitely/not/here/for/dsh", None)
            .unwrap_err();
        assert!(error.contains("not a directory"), "{error}");
    }
}
