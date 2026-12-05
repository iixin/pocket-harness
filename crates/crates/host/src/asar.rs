//! Read-only access to the official Electron install (`app.asar`) and to its
//! built Web shell (`@deepseek-ai/dsh-web-frontend/dist`).
//!
//! The official Host serves the shell out of
//! `<install>/resources/app.asar!dsh/node_modules/@deepseek-ai/dsh-web-frontend/dist/`
//! and the client modules out of
//! `<install>/resources/app.asar!dsh/node_modules/<id>/lib/client.js`. On
//! Windows the whole checkout lives inside the asar archive, so this module
//! parses the archive header once and reads file **bytes straight out of the
//! archive** - no extraction, no copy, and the install directory is never
//! modified.
//!
//! Layout (`app.asar` = Chromium "pickle"):
//!
//! ```text
//! [0x00] u32le  4                       size of the next field
//! [0x04] u32le  headerSize              pickle payload size (4 + json length)
//! [0x08] u32le  jsonLength
//! [0x0c]        json bytes (the file tree)
//! [8 + headerSize] file data
//! ```
//!
//! The JS reference (`packages/protocol-cli/src/host/dist.mjs::AsarArchive`) scans for the
//! JSON end inside an 8 MiB window; here the exact length is read from the
//! pickle header, which is what the format actually promises.

use std::collections::HashMap;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::Value;

/// One file inside the archive.
#[derive(Debug, Clone)]
pub struct AsarEntry {
    pub size: u64,
    pub offset: u64,
    pub unpacked: bool,
}

/// A parsed asar header. The file handle is opened per read, so the archive is
/// `Send + Sync` without a lock.
pub struct AsarArchive {
    file: PathBuf,
    entries: HashMap<String, AsarEntry>,
    base_offset: u64,
}

impl AsarArchive {
    pub fn open(path: impl AsRef<Path>) -> io::Result<Self> {
        let file = path.as_ref().to_path_buf();
        let mut handle = File::open(&file)?;
        // Pickle prefix (verified against the official 209 MB archive):
        //   [0]  u32le = 4                 size of the size field
        //   [4]  u32le = headerSize        pickle payload size (JSON + padding + 8)
        //   [8]  u32le = headerSize - 4
        //   [12] u32le = jsonLength
        //   [16]        JSON bytes, padded to 4-byte alignment
        //   [8 + headerSize] file data
        let mut head = [0u8; 16];
        handle.read_exact(&mut head)?;
        let field_size = u32::from_le_bytes([head[0], head[1], head[2], head[3]]);
        if field_size != 4 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("asar: unexpected header field size {field_size}"),
            ));
        }
        let header_size = u32::from_le_bytes([head[4], head[5], head[6], head[7]]) as u64;
        if !(16..=64 * 1024 * 1024).contains(&header_size) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("asar: implausible header size {header_size}"),
            ));
        }
        let json_len = u32::from_le_bytes([head[12], head[13], head[14], head[15]]) as usize;
        if json_len < 2 || json_len as u64 + 8 > header_size {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "asar: header JSON length {json_len} does not fit header size {header_size}"
                ),
            ));
        }
        handle.seek(SeekFrom::Start(16))?;
        let mut buffer = vec![0u8; json_len];
        handle.read_exact(&mut buffer)?;
        let header: Value = serde_json::from_slice(&buffer).map_err(|cause| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("asar: header is not JSON: {cause}"),
            )
        })?;
        let mut entries = HashMap::new();
        walk(&header, "", &mut entries);
        Ok(Self {
            file,
            entries,
            base_offset: 8 + header_size,
        })
    }

    pub fn path(&self) -> &Path {
        &self.file
    }

    pub fn has(&self, entry_path: &str) -> bool {
        self.entries.contains_key(entry_path)
    }

    pub fn entries(&self) -> impl Iterator<Item = (&String, &AsarEntry)> {
        self.entries.iter()
    }

    pub fn paths(&self) -> impl Iterator<Item = &String> {
        self.entries.keys()
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Read one entry into memory. `None` when the path is unknown or the read
    /// failed (a missing optional asset must not take the host down).
    pub fn read(&self, entry_path: &str) -> Option<Vec<u8>> {
        let entry = self.entries.get(entry_path)?;
        if entry.unpacked {
            let unpacked = self
                .file
                .parent()
                .map(|parent| parent.join("app.asar.unpacked"))
                .unwrap_or_else(|| PathBuf::from("app.asar.unpacked"));
            return std::fs::read(unpacked.join(entry_path)).ok();
        }
        let mut handle = File::open(&self.file).ok()?;
        handle.seek(SeekFrom::Start(self.base_offset + entry.offset)).ok()?;
        let mut buffer = vec![0u8; entry.size as usize];
        handle.read_exact(&mut buffer).ok()?;
        Some(buffer)
    }
}

fn walk(node: &Value, prefix: &str, entries: &mut HashMap<String, AsarEntry>) {
    let Some(files) = node.get("files").and_then(Value::as_object) else {
        return;
    };
    for (name, value) in files {
        let entry_path = if prefix.is_empty() {
            name.clone()
        } else {
            format!("{prefix}/{name}")
        };
        if value.get("files").is_some() {
            walk(value, &entry_path, entries);
            continue;
        }
        entries.insert(
            entry_path,
            AsarEntry {
                size: value.get("size").and_then(Value::as_u64).unwrap_or(0),
                offset: value.get("offset").and_then(Value::as_str)
                    .and_then(|raw| raw.parse().ok())
                    .or_else(|| value.get("offset").and_then(Value::as_u64))
                    .unwrap_or(0),
                unpacked: value.get("unpacked").and_then(Value::as_bool).unwrap_or(false),
            },
        );
    }
}

/// Candidate `resources/app.asar` locations, most specific first.
pub fn candidate_asar_paths() -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    if let Ok(explicit) = std::env::var("DSH_ASAR") {
        if !explicit.trim().is_empty() {
            candidates.push(PathBuf::from(explicit));
        }
    }
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        candidates.push(
            PathBuf::from(local)
                .join("Programs")
                .join("DeepSeek Harness")
                .join("resources")
                .join("app.asar"),
        );
    }
    for key in ["ProgramFiles", "ProgramFiles(x86)"] {
        if let Ok(base) = std::env::var(key) {
            candidates.push(
                PathBuf::from(base)
                    .join("DeepSeek Harness")
                    .join("resources")
                    .join("app.asar"),
            );
        }
    }
    candidates.push(
        PathBuf::from("C:\\Program Files")
            .join("DeepSeek Harness")
            .join("resources")
            .join("app.asar"),
    );
    candidates
}

/// The package prefix of the official Web shell inside the archive
/// (`.../@deepseek-ai/dsh-web-frontend/dist/`), preferring the shortest match.
pub fn find_dist_prefix(archive: &AsarArchive) -> Option<String> {
    let suffix = "@deepseek-ai/dsh-web-frontend/dist/index.html";
    let mut best: Option<String> = None;
    for path in archive.paths() {
        if !path.ends_with(suffix) {
            continue;
        }
        let index = path.find("/dist/index.html")?;
        let prefix = format!("{}/", &path[..index + "/dist".len()]);
        if best.as_ref().map(|current| prefix.len() < current.len()).unwrap_or(true) {
            best = Some(prefix);
        }
    }
    best
}

/// Where the shell's built `dist/` files come from.
pub enum DistSource {
    /// A subtree of the official asar.
    Asar {
        archive: Arc<AsarArchive>,
        prefix: String,
    },
    /// A plain directory on disk (the Android APK's `assets/official/dist`,
    /// extracted into the app's files dir by the Java side).
    Dir { root: PathBuf },
    /// An in-memory map (tests, or `DSH_WEB_DIST_DIR`-less checkouts).
    Memory(HashMap<String, Vec<u8>>),
}

impl DistSource {
    /// Read one dist-relative path (`index.html`, `assets/index-….js`).
    pub fn read(&self, relative: &str) -> Option<Vec<u8>> {
        match self {
            Self::Asar { archive, prefix } => archive.read(&format!("{prefix}{relative}")),
            Self::Dir { root } => read_within(root, relative),
            Self::Memory(files) => files.get(relative).cloned(),
        }
    }

    pub fn describe(&self) -> String {
        match self {
            Self::Asar { archive, prefix } => format!("{}!{prefix}", archive.path().display()),
            Self::Dir { root } => format!("dir:{}", root.display()),
            Self::Memory(_) => "memory".to_string(),
        }
    }
}

/// Read `root/relative`, refusing any component that could escape `root`.
/// The callers already reject `..`, but an install dir is untrusted input too.
pub fn read_within(root: &Path, relative: &str) -> Option<Vec<u8>> {
    use std::path::Component;
    if relative.is_empty() {
        return None;
    }
    let candidate = Path::new(relative);
    if candidate.is_absolute()
        || candidate
            .components()
            .any(|part| !matches!(part, Component::Normal(_)))
    {
        return None;
    }
    std::fs::read(root.join(candidate)).ok()
}

/// Open the official install: the asar plus the shell's `dist/` subtree.
pub fn open_install() -> Option<(Arc<AsarArchive>, DistSource)> {
    for candidate in candidate_asar_paths() {
        if !candidate.is_file() {
            continue;
        }
        let Ok(archive) = AsarArchive::open(&candidate) else {
            continue;
        };
        let Some(prefix) = find_dist_prefix(&archive) else {
            continue;
        };
        let archive = Arc::new(archive);
        return Some((
            Arc::clone(&archive),
            DistSource::Asar {
                archive,
                prefix,
            },
        ));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn walking_a_header_yields_file_paths() {
        let header = json!({
            "files": {
                "dsh": { "files": {
                    "node_modules": { "files": {
                        "@x/y": { "files": { "lib": { "files": {
                            "client.js": { "size": 3, "offset": "0" }
                        } } } }
                    } }
                } }
            }
        });
        let mut entries = HashMap::new();
        walk(&header, "", &mut entries);
        assert!(entries.contains_key("dsh/node_modules/@x/y/lib/client.js"));
        assert_eq!(entries["dsh/node_modules/@x/y/lib/client.js"].size, 3);
    }

    #[test]
    fn numeric_offsets_are_accepted() {
        let header = json!({ "files": { "a.js": { "size": 1, "offset": 7 } } });
        let mut entries = HashMap::new();
        walk(&header, "", &mut entries);
        assert_eq!(entries["a.js"].offset, 7);
    }

    #[test]
    fn reads_a_synthetic_pickle_archive() {
        let json = br#"{"files":{"a.txt":{"size":5,"offset":"0"},"dir":{"files":{"b.bin":{"size":3,"offset":"5"}}}}}"#;
        let json_len = json.len();
        let pad = (4 - (json_len % 4)) % 4;
        let header_size = 8 + json_len + pad;
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&4u32.to_le_bytes());
        bytes.extend_from_slice(&(header_size as u32).to_le_bytes());
        bytes.extend_from_slice(&((header_size - 4) as u32).to_le_bytes());
        bytes.extend_from_slice(&(json_len as u32).to_le_bytes());
        bytes.extend_from_slice(json);
        bytes.extend(std::iter::repeat(0u8).take(pad));
        bytes.extend_from_slice(b"helloabc");

        let path = std::env::temp_dir().join(format!("dsh-asar-{}.bin", std::process::id()));
        std::fs::write(&path, &bytes).unwrap();
        let archive = AsarArchive::open(&path).expect("archive");
        assert_eq!(archive.read("a.txt").as_deref(), Some(&b"hello"[..]));
        assert_eq!(archive.read("dir/b.bin").as_deref(), Some(&b"abc"[..]));
        assert!(archive.read("missing").is_none());
        assert!(archive.has("a.txt"));
        assert_eq!(archive.len(), 2);
        let _ = std::fs::remove_file(&path);
    }
}
