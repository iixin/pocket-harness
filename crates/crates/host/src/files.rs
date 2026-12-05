//! Read-only `workspaceFiles/*` surface for the official file panel.
//!
//! The official sidebar files page lists one Session's working directory with
//! `remote.workspaceFiles.list(sessionId, absolutePath)` and previews files with
//! `stat` / `read`. Wire args follow the generated Remote descriptor
//! (`@deepseek-ai/dsh-api-workspace-files/lib/typert.host.js`):
//!
//! ```jsonc
//! workspaceFiles/list { workspaceFileScopeId, path }               → { path, entries, truncated }
//! workspaceFiles/stat { workspaceFileScopeId, path }               → { absolutePath, version, bytes? }
//! workspaceFiles/read { workspaceFileScopeId, path, range? }       → stat + { offset, text, lines, eof }
//! ```
//!
//! `workspaceFileScopeId` is the Session id; the Session's `cwd` is the root.
//! `list` stays inside that root (`workspace-file/outside-workspace`); `stat`
//! and `read` accept absolute paths outside it, matching the official service,
//! because this Host runs under `danger-full-access`. Failures use the official
//! `workspace-file/*` codes with typed details.

use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::UNIX_EPOCH;

use serde_json::{json, Value};

use crate::api::{RpcError, CODE_ARGUMENTS_INVALID, CODE_LOOKUP_NOT_FOUND};
use crate::HostContext;

const MAX_LIST_ENTRIES: usize = 2_000;
const DEFAULT_READ_LINES: usize = 400;
const MAX_READ_LINES: usize = 2_000;
const MAX_TEXT_BYTES: u64 = 4 * 1024 * 1024;

const CODE_NOT_FOUND: &str = "workspace-file/not-found";
const CODE_OUTSIDE: &str = "workspace-file/outside-workspace";
const CODE_NOT_TEXT: &str = "workspace-file/not-text";
const CODE_NOT_FILE: &str = "workspace-file/not-regular-file";
const CODE_NOT_DIRECTORY: &str = "workspace-file/not-directory";
const CODE_TOO_LARGE: &str = "workspace-file/too-large";

fn string_arg(request: &Value, key: &str) -> Option<String> {
    request
        .get(key)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

/// Resolve the Session the `workspaceFileScope` lookup names.
fn scope(context: &HostContext, request: &Value) -> Result<Arc<dsh_kernel::Session>, RpcError> {
    let session_id = string_arg(request, "workspaceFileScopeId")
        .or_else(|| string_arg(request, "sessionId"))
        .ok_or_else(|| {
            RpcError::new(
                CODE_ARGUMENTS_INVALID,
                "workspaceFileScopeId (a Session id) is required",
            )
        })?;
    context.kernel.get(&session_id).ok_or_else(|| {
        RpcError::with_details(
            CODE_LOOKUP_NOT_FOUND,
            format!("no Session for workspaceFileScopeId {session_id}"),
            json!({ "workspaceFileScopeId": session_id }),
        )
    })
}

fn workspace_root(session: &dsh_kernel::Session) -> PathBuf {
    fs::canonicalize(&session.cwd).unwrap_or_else(|_| session.cwd.clone())
}

/// Resolve a workspace path against the root and normalize `..` lexically.
fn resolve(root: &Path, raw: &str) -> PathBuf {
    let trimmed = raw.trim();
    let candidate = if trimmed.is_empty() || trimmed == "." {
        root.to_path_buf()
    } else {
        let path = Path::new(trimmed);
        if path.is_absolute() {
            path.to_path_buf()
        } else {
            root.join(path)
        }
    };
    let mut normalised = PathBuf::new();
    for component in candidate.components() {
        match component {
            Component::ParentDir => {
                normalised.pop();
            }
            Component::CurDir => {}
            other => normalised.push(other.as_os_str()),
        }
    }
    normalised
}

fn path_arg(request: &Value) -> Result<String, RpcError> {
    match request.get("path") {
        None | Some(Value::Null) => Ok(String::new()),
        Some(Value::String(text)) => Ok(text.clone()),
        Some(_) => Err(RpcError::new(
            CODE_ARGUMENTS_INVALID,
            "path must be a string",
        )),
    }
}

fn slash_path(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

fn workspace_path(root: &Path, target: &Path) -> String {
    match target.strip_prefix(root) {
        Ok(relative) if relative.as_os_str().is_empty() => String::new(),
        Ok(relative) => slash_path(relative),
        Err(_) => slash_path(target),
    }
}

fn version_of(metadata: &fs::Metadata) -> String {
    let stamp = metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    format!("{stamp}-{}", metadata.len())
}

fn file_error(
    code: &'static str,
    message: String,
    path: &str,
    kind: Option<&str>,
) -> RpcError {
    let mut details = json!({ "path": path });
    if let Some(kind) = kind {
        details["kind"] = json!(kind);
    }
    RpcError::with_details(code, message, details)
}

fn not_found(path: &str, cause: &std::io::Error) -> RpcError {
    file_error(
        CODE_NOT_FOUND,
        format!("no entry at \"{path}\": {cause}"),
        path,
        None,
    )
}

/// Locate one regular file (final symlinks are refused, like the official
/// `lstat` + `stat` re-check) and return its canonical path + metadata.
fn locate_file(root: &Path, raw: &str) -> Result<(PathBuf, fs::Metadata), RpcError> {
    if raw.trim().is_empty() {
        return Err(RpcError::new(CODE_ARGUMENTS_INVALID, "path is required"));
    }
    let target = resolve(root, raw);
    let link = fs::symlink_metadata(&target).map_err(|cause| not_found(raw, &cause))?;
    if link.file_type().is_symlink() {
        return Err(file_error(
            CODE_NOT_FILE,
            format!("\"{raw}\" is a symlink"),
            raw,
            Some("symlink"),
        ));
    }
    let metadata = fs::metadata(&target).map_err(|cause| not_found(raw, &cause))?;
    if metadata.is_dir() {
        return Err(file_error(
            CODE_NOT_FILE,
            format!("\"{raw}\" is a directory"),
            raw,
            Some("directory"),
        ));
    }
    if !metadata.is_file() {
        return Err(file_error(
            CODE_NOT_FILE,
            format!("\"{raw}\" is not a regular file"),
            raw,
            Some("other"),
        ));
    }
    let canonical = fs::canonicalize(&target).unwrap_or(target);
    Ok((canonical, metadata))
}

// ---------------------------------------------------------------------------
// workspaceFiles/list
// ---------------------------------------------------------------------------

pub fn list(context: &Arc<HostContext>, request: &Value) -> Result<Value, RpcError> {
    let session = scope(context, request)?;
    let raw = path_arg(request)?;
    let root = workspace_root(&session);
    let target = resolve(&root, &raw);
    let canonical = fs::canonicalize(&target).map_err(|cause| not_found(&raw, &cause))?;
    if !canonical.starts_with(&root) {
        return Err(file_error(
            CODE_OUTSIDE,
            format!("\"{raw}\" is outside the workspace"),
            &raw,
            None,
        ));
    }
    let metadata = fs::metadata(&canonical).map_err(|cause| not_found(&raw, &cause))?;
    if !metadata.is_dir() {
        let kind = if metadata.is_file() { "file" } else { "other" };
        return Err(file_error(
            CODE_NOT_DIRECTORY,
            format!("\"{raw}\" is a {kind}"),
            &raw,
            Some(kind),
        ));
    }
    let mut entries: Vec<Value> = Vec::new();
    let reader = fs::read_dir(&canonical).map_err(|cause| not_found(&raw, &cause))?;
    for entry in reader.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        let path = entry.path();
        let metadata = match fs::metadata(&path) {
            Ok(metadata) => metadata,
            Err(_) => continue,
        };
        let kind = if metadata.is_dir() {
            "directory"
        } else if metadata.is_file() {
            "file"
        } else {
            "other"
        };
        let mut entry_value = json!({ "name": name, "type": kind });
        if metadata.is_file() {
            entry_value["size"] = json!(metadata.len());
        }
        entries.push(entry_value);
    }
    entries.sort_by(|left, right| {
        left.get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .cmp(right.get("name").and_then(Value::as_str).unwrap_or(""))
    });
    let total = entries.len();
    entries.truncate(MAX_LIST_ENTRIES);
    Ok(json!({
        "path": workspace_path(&root, &canonical),
        "entries": entries,
        "truncated": total > MAX_LIST_ENTRIES,
    }))
}

// ---------------------------------------------------------------------------
// workspaceFiles/stat
// ---------------------------------------------------------------------------

pub fn stat(context: &Arc<HostContext>, request: &Value) -> Result<Value, RpcError> {
    let session = scope(context, request)?;
    let raw = path_arg(request)?;
    let root = workspace_root(&session);
    let (path, metadata) = locate_file(&root, &raw)?;
    Ok(json!({
        "absolutePath": slash_path(&path),
        "version": version_of(&metadata),
        "bytes": metadata.len(),
    }))
}

// ---------------------------------------------------------------------------
// workspaceFiles/read
// ---------------------------------------------------------------------------

pub fn read(context: &Arc<HostContext>, request: &Value) -> Result<Value, RpcError> {
    let session = scope(context, request)?;
    let raw = path_arg(request)?;
    let root = workspace_root(&session);
    let (path, metadata) = locate_file(&root, &raw)?;
    if metadata.len() > MAX_TEXT_BYTES {
        return Err(file_error(
            CODE_TOO_LARGE,
            format!("\"{raw}\" exceeds the {MAX_TEXT_BYTES} byte text cap"),
            &raw,
            None,
        ));
    }
    let bytes = fs::read(&path).map_err(|cause| not_found(&raw, &cause))?;
    if bytes.contains(&0) {
        return Err(file_error(
            CODE_NOT_TEXT,
            format!("\"{raw}\" contains NUL bytes"),
            &raw,
            None,
        ));
    }
    let text = String::from_utf8(bytes).map_err(|_| {
        file_error(
            CODE_NOT_TEXT,
            format!("\"{raw}\" is not UTF-8 text"),
            &raw,
            None,
        )
    })?;

    let range = request
        .get("range")
        .filter(|value| value.is_object())
        .cloned()
        .unwrap_or_else(|| json!({}));
    let offset = range
        .get("offset")
        .and_then(Value::as_u64)
        .filter(|value| *value >= 1)
        .unwrap_or(1) as usize;
    let limit = range
        .get("limit")
        .and_then(Value::as_u64)
        .filter(|value| *value >= 1)
        .unwrap_or(DEFAULT_READ_LINES as u64) as usize;
    let limit = limit.min(MAX_READ_LINES);

    let mut lines: Vec<&str> = text.split('\n').collect();
    if lines.last() == Some(&"") {
        lines.pop();
    }
    let lines: Vec<&str> = lines
        .into_iter()
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
        .collect();
    let total = lines.len();
    let start = (offset - 1).min(total);
    let end = (start + limit).min(total);
    let page = lines[start..end].join("\n");
    Ok(json!({
        "absolutePath": slash_path(&path),
        "version": version_of(&metadata),
        "bytes": metadata.len(),
        "offset": offset,
        "text": page,
        "lines": end - start,
        "eof": end >= total,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_normalises_parent_components() {
        let root = Path::new("/work");
        assert_eq!(resolve(root, "a/../b.txt"), PathBuf::from("/work/b.txt"));
        assert_eq!(resolve(root, ""), PathBuf::from("/work"));
        assert_eq!(resolve(root, "/etc/passwd"), PathBuf::from("/etc/passwd"));
    }

    #[test]
    fn version_tokens_change_with_the_metadata() {
        let dir = std::env::temp_dir().join(format!("dsh-files-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let path = dir.join("a.txt");
        fs::write(&path, "one\ntwo\n").unwrap();
        let first = version_of(&fs::metadata(&path).unwrap());
        assert!(first.contains('-'));
        fs::write(&path, "one\ntwo\nthree\n").unwrap();
        let second = version_of(&fs::metadata(&path).unwrap());
        assert_ne!(first, second);
        let _ = fs::remove_dir_all(&dir);
    }
}
