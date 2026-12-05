//! Staged file / image uploads for the official composer.
//!
//! The official browser uploads with `POST /api/session/uploadFileBinary`
//! (`@deepseek-ai/dsh-client-file-upload/src/http-route.ts`): the body is the
//! raw bytes, `sessionId` is required, `mediaType` selects image admission and
//! `name` is the display name. The reply is always HTTP 200 and carries
//! `{ ok: true, value: { receiptId, image } }` (or `{ ok: false, error }`) —
//! shapes copied from `lib/types.ts` + `src/client/runtime.ts` of that package.
//!
//! A staged receipt is authority for exactly one Session: a later
//! `session/prompt` part `{ type: "file", receiptId }` is replaced by the
//! durable image / file reference before the kernel sees it
//! (`@deepseek-ai/dsh-api-session-controller/src/commands.ts`
//! `resolvePromptFileReceipts`).
//!
//! Objects live under `<stateDir>/uploads/`: `<sha256>.<ext>` for the bytes and
//! `<sha256>.json` for the reference, so a restart keeps history images readable
//! while receipts stay process-local (matching the official Host, whose receipts
//! are in-memory too).

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};

use crate::api::RpcError;
use crate::crypto::{base64_decode, base64_encode, sha256};
use dsh_kernel::AttachmentReader;

/// One image must fit the per-image cap (the composer's copy interpolates this).
pub const MAX_IMAGE_BYTES: u64 = 5 * 1024 * 1024;
/// One prompt's images together must fit this cap.
pub const MAX_MESSAGE_IMAGE_BYTES: u64 = 10 * 1024 * 1024;
pub const MAX_IMAGES_PER_MESSAGE: usize = 4;
pub const MAX_IMAGE_PIXELS: u64 = 40_000_000;
pub const MAX_IMAGE_DIMENSION: u32 = 16_384;
/// Verbatim (non-image) files have their own, larger cap.
pub const MAX_FILE_BYTES: usize = 15 * 1024 * 1024;

/// Accepted raster media types, exactly the official v1 set.
pub const IMAGE_MEDIA_TYPES: [&str; 4] = ["image/png", "image/jpeg", "image/webp", "image/gif"];

/// The browser's raw-byte upload route
/// (`dsh-client-file-upload/src/protocol.ts` `FILE_UPLOAD_PATH`).
pub const UPLOAD_PATH: &str = "/api/session/uploadFileBinary";

const CODE_INVALID: &str = "session/attachment-invalid";

/// One durable normalized image reference (`ImageAttachmentRef` on the wire).
#[derive(Debug, Clone)]
pub struct ImageRef {
    pub attachment_id: String,
    pub media_type: String,
    pub bytes: u64,
    pub width: u32,
    pub height: u32,
    pub name: Option<String>,
}

impl ImageRef {
    pub fn to_wire(&self) -> Value {
        let mut value = json!({
            "attachmentId": self.attachment_id,
            "mediaType": self.media_type,
            "bytes": self.bytes,
            "width": self.width,
            "height": self.height,
        });
        if let Some(name) = &self.name {
            value["name"] = json!(name);
        }
        value
    }

    fn to_meta(&self) -> Value {
        json!({
            "attachmentId": self.attachment_id,
            "mediaType": self.media_type,
            "bytes": self.bytes,
            "width": self.width,
            "height": self.height,
            "name": self.name,
        })
    }
}

/// One durable verbatim file reference (`FileAttachmentRef` on the wire).
#[derive(Debug, Clone)]
pub struct FileRef {
    pub attachment_id: String,
    pub name: String,
    pub bytes: u64,
}

impl FileRef {
    pub fn to_wire(&self) -> Value {
        json!({
            "attachmentId": self.attachment_id,
            "name": self.name,
            "bytes": self.bytes,
        })
    }

    fn to_meta(&self) -> Value {
        json!({
            "attachmentId": self.attachment_id,
            "name": self.name,
            "bytes": self.bytes,
        })
    }
}

/// What one staged receipt names.
#[derive(Debug, Clone)]
pub enum Staged {
    Image(ImageRef),
    File(FileRef),
}

impl Staged {
    pub fn to_wire(&self) -> Value {
        match self {
            Staged::Image(image) => json!({ "type": "image", "attachment": image.to_wire() }),
            Staged::File(file) => json!({ "type": "file", "attachment": file.to_wire() }),
        }
    }
}

/// A caller-correctable failure: mapped onto the official
/// `session/attachment-invalid` code with a `details.reason` the composer turns
/// into localized copy (`dsh-client-ui-conversation/src/client/image-labels.ts`).
#[derive(Debug, Clone)]
pub struct Failure {
    pub reason: &'static str,
    pub message: String,
}

impl Failure {
    pub fn new(reason: &'static str, message: impl Into<String>) -> Self {
        Self {
            reason,
            message: message.into(),
        }
    }

    pub fn to_error(&self) -> RpcError {
        RpcError::with_details(
            CODE_INVALID,
            self.message.clone(),
            json!({ "reason": self.reason }),
        )
    }
}

impl From<std::io::Error> for Failure {
    fn from(cause: std::io::Error) -> Self {
        Failure::new(
            "ATTACHMENT_WRITE_FAILED",
            format!("cannot store the attachment: {cause}"),
        )
    }
}

/// Detected image facts, from the encoded header only.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProbedImage {
    pub media_type: &'static str,
    pub width: u32,
    pub height: u32,
}

/// Staged receipts and the content-addressed object directory.
pub struct UploadStore {
    dir: Option<PathBuf>,
    /// `sessionId` → `receiptId` → staged attachment.
    staged: Mutex<HashMap<String, HashMap<String, Staged>>>,
    counter: AtomicU64,
}

impl UploadStore {
    /// Open the store under `<stateDir>/uploads` (memory-only when the Host has
    /// no state directory).
    pub fn new(state_root: Option<&Path>) -> Self {
        let dir = state_root.map(|root| root.join("uploads"));
        let dir = match dir {
            Some(dir) => match fs::create_dir_all(&dir) {
                Ok(()) => Some(dir),
                Err(cause) => {
                    eprintln!(
                        "[uploads] cannot create {} ({cause}); uploads stay in memory",
                        dir.display()
                    );
                    None
                }
            },
            None => None,
        };
        Self {
            dir,
            staged: Mutex::new(HashMap::new()),
            counter: AtomicU64::new(0),
        }
    }

    pub fn dir(&self) -> Option<&Path> {
        self.dir.as_deref()
    }

    /// The reader the kernel installs for history replay.
    pub fn reader(self: &Arc<Self>) -> AttachmentReader {
        let store = Arc::clone(self);
        Arc::new(move |attachment_id: &str| {
            let (image, data) = store.read_image(attachment_id).ok()?;
            Some((image.media_type, base64_encode(&data)))
        })
    }

    /// Admit one image: detect the format from its bytes, apply the deployment
    /// limits, and store it content-addressed.
    pub fn store_image(
        &self,
        data: &[u8],
        declared: Option<&str>,
        name: Option<&str>,
    ) -> Result<ImageRef, Failure> {
        if data.is_empty() {
            return Err(Failure::new("INVALID_IMAGE", "the image upload is empty"));
        }
        if data.len() as u64 > MAX_IMAGE_BYTES {
            return Err(Failure::new(
                "IMAGE_TOO_LARGE",
                format!(
                    "image is {} bytes; this host accepts at most {} bytes",
                    data.len(),
                    MAX_IMAGE_BYTES
                ),
            ));
        }
        if let Some(declared) = declared {
            if !IMAGE_MEDIA_TYPES.contains(&declared) {
                return Err(Failure::new(
                    "UNSUPPORTED_IMAGE_TYPE",
                    format!("image type {declared} is not accepted by this deployment"),
                ));
            }
        }
        let probed = probe_image(data).ok_or_else(|| {
            Failure::new(
                "INVALID_IMAGE",
                "unsupported or malformed image data (png, jpeg, webp, gif only)",
            )
        })?;
        if let Some(declared) = declared {
            if declared != probed.media_type {
                return Err(Failure::new(
                    "IMAGE_TYPE_MISMATCH",
                    format!(
                        "declared {declared} but the bytes are {}",
                        probed.media_type
                    ),
                ));
            }
        }
        let pixels = probed.width as u64 * probed.height as u64;
        if pixels > MAX_IMAGE_PIXELS {
            return Err(Failure::new(
                "IMAGE_TOO_MANY_PIXELS",
                format!("image is {pixels} pixels; the limit is {MAX_IMAGE_PIXELS}"),
            ));
        }
        if probed.width.max(probed.height) > MAX_IMAGE_DIMENSION {
            return Err(Failure::new(
                "IMAGE_DIMENSION_TOO_LARGE",
                format!(
                    "image side {} px exceeds the {} px limit",
                    probed.width.max(probed.height),
                    MAX_IMAGE_DIMENSION
                ),
            ));
        }
        let image = ImageRef {
            attachment_id: hex_digest(data),
            media_type: probed.media_type.to_string(),
            bytes: data.len() as u64,
            width: probed.width,
            height: probed.height,
            name: name.map(sanitize_name).filter(|name| !name.is_empty()),
        };
        self.write_object(&image.attachment_id, extension_of(&image.media_type), data, image.to_meta())?;
        Ok(image)
    }

    /// Admit one verbatim file (byte-for-byte, content-addressed).
    pub fn store_file(&self, data: &[u8], name: Option<&str>) -> Result<FileRef, Failure> {
        if data.is_empty() {
            return Err(Failure::new("INVALID_FILE_BASE64", "the file upload is empty"));
        }
        if data.len() > MAX_FILE_BYTES {
            return Err(Failure::new(
                "ATTACHMENT_WRITE_FAILED",
                format!(
                    "file is {} bytes; this host accepts at most {} bytes",
                    data.len(),
                    MAX_FILE_BYTES
                ),
            ));
        }
        let file = FileRef {
            attachment_id: hex_digest(data),
            name: name
                .map(sanitize_name)
                .filter(|name| !name.is_empty())
                .unwrap_or_else(|| "file".to_string()),
            bytes: data.len() as u64,
        };
        self.write_object(&file.attachment_id, "bin", data, file.to_meta())?;
        Ok(file)
    }

    /// Stage one stored attachment for a Session and mint its receipt.
    pub fn stage(&self, session_id: &str, staged: Staged) -> String {
        let receipt_id = format!(
            "receipt-{}-{}",
            std::process::id(),
            self.counter.fetch_add(1, Ordering::Relaxed)
        );
        let mut staged_map = self
            .staged
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        staged_map
            .entry(session_id.to_string())
            .or_default()
            .insert(receipt_id.clone(), staged);
        receipt_id
    }

    /// Resolve one staged receipt for exactly this Session.
    pub fn resolve(&self, session_id: &str, receipt_id: &str) -> Option<Staged> {
        self.staged
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .get(session_id)
            .and_then(|staged| staged.get(receipt_id))
            .cloned()
    }

    /// Read one stored image back and verify its digest.
    pub fn read_image(&self, attachment_id: &str) -> Result<(ImageRef, Vec<u8>), Failure> {
        if !is_attachment_id(attachment_id) {
            return Err(Failure::new(
                "INVALID_ATTACHMENT_REF",
                "attachmentId must be a sha256 hex digest",
            ));
        }
        let dir = self
            .dir
            .as_deref()
            .ok_or_else(|| Failure::new("ATTACHMENT_NOT_FOUND", "this host has no upload storage"))?;
        let meta_path = dir.join(format!("{attachment_id}.json"));
        let meta: Value = fs::read(&meta_path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .ok_or_else(|| {
                Failure::new(
                    "ATTACHMENT_NOT_FOUND",
                    format!("no stored attachment {attachment_id}"),
                )
            })?;
        let media_type = meta
            .get("mediaType")
            .and_then(Value::as_str)
            .ok_or_else(|| Failure::new("ATTACHMENT_CORRUPT", "attachment metadata is incomplete"))?
            .to_string();
        for extension in [extension_of(&media_type), "bin"] {
            let path = dir.join(format!("{attachment_id}.{extension}"));
            let Ok(bytes) = fs::read(&path) else {
                continue;
            };
            if hex_digest(&bytes) != attachment_id {
                return Err(Failure::new(
                    "ATTACHMENT_CORRUPT",
                    format!("stored bytes of {attachment_id} do not match its digest"),
                ));
            }
            let image = ImageRef {
                attachment_id: attachment_id.to_string(),
                media_type,
                bytes: bytes.len() as u64,
                width: meta.get("width").and_then(Value::as_u64).unwrap_or(0) as u32,
                height: meta.get("height").and_then(Value::as_u64).unwrap_or(0) as u32,
                name: meta
                    .get("name")
                    .and_then(Value::as_str)
                    .map(str::to_string),
            };
            return Ok((image, bytes));
        }
        Err(Failure::new(
            "ATTACHMENT_NOT_FOUND",
            format!("no stored bytes for attachment {attachment_id}"),
        ))
    }

    /// Read one stored image as base64 for a prompt `source` block.
    pub fn image_source(&self, image: &ImageRef) -> Result<Value, Failure> {
        let (_, data) = self.read_image(&image.attachment_id)?;
        Ok(json!({
            "type": "base64",
            "media_type": image.media_type,
            "data": base64_encode(&data),
        }))
    }

    /// Build the prompt content block for one image: durable reference for the
    /// UI plus inline `source` so the kernel can call the model this turn even
    /// if its reader is not installed yet.
    pub fn image_prompt_block(&self, image: &ImageRef) -> Result<Value, Failure> {
        Ok(json!({
            "type": "image",
            "attachment": image.to_wire(),
            "source": self.image_source(image)?,
        }))
    }

    fn write_object(
        &self,
        attachment_id: &str,
        extension: &str,
        data: &[u8],
        meta: Value,
    ) -> Result<(), Failure> {
        let Some(dir) = &self.dir else {
            // Memory-only Host (tests, `--state-dir` unavailable): the bytes
            // cannot be read back, so history images will not load. Still admit
            // the prompt so the current turn works from the inline source.
            return Ok(());
        };
        let object = dir.join(format!("{attachment_id}.{extension}"));
        if !object.is_file() {
            let temporary = dir.join(format!(
                "{attachment_id}.{extension}.tmp-{}",
                self.counter.load(Ordering::Relaxed)
            ));
            fs::write(&temporary, data).map_err(|cause| {
                Failure::new(
                    "ATTACHMENT_WRITE_FAILED",
                    format!("cannot write the attachment (disk full?): {cause}"),
                )
            })?;
            fs::rename(&temporary, &object).map_err(|cause| {
                let _ = fs::remove_file(&temporary);
                Failure::new(
                    "ATTACHMENT_WRITE_FAILED",
                    format!("cannot commit the attachment: {cause}"),
                )
            })?;
        }
        let meta_path = dir.join(format!("{attachment_id}.json"));
        if !meta_path.is_file() {
            fs::write(&meta_path, serde_json::to_vec(&meta).unwrap_or_default()).map_err(|cause| {
                Failure::new(
                    "ATTACHMENT_WRITE_FAILED",
                    format!("cannot write the attachment metadata: {cause}"),
                )
            })?;
        }
        Ok(())
    }
}

/// Parse one raw upload into a prompt image or a verbatim file without staging.
/// `media_type` is the query parameter: present → image admission, absent →
/// verbatim file (the official `uploadStream` branch).
pub fn admit_body(
    store: &UploadStore,
    body: &[u8],
    media_type: Option<&str>,
    name: Option<&str>,
) -> Result<Staged, Failure> {
    match media_type {
        Some(media_type) => {
            if !IMAGE_MEDIA_TYPES.contains(&media_type) {
                return Err(Failure::new(
                    "UNSUPPORTED_IMAGE_TYPE",
                    format!("image type {media_type} is not accepted by this deployment"),
                ));
            }
            Ok(Staged::Image(store.store_image(
                body,
                Some(media_type),
                name,
            )?))
        }
        None => Ok(Staged::File(store.store_file(body, name)?)),
    }
}

/// The `receiptId` + attachment shape the client parses (`imageUploadValue` /
/// `fileUploadValue` in `dsh-client-file-upload/src/client/runtime.ts`).
pub fn upload_value(receipt_id: &str, staged: &Staged) -> Value {
    match staged {
        Staged::Image(image) => json!({
            "receiptId": receipt_id,
            "image": image.to_wire(),
        }),
        Staged::File(file) => json!({
            "receiptId": receipt_id,
            "file": file.to_wire(),
        }),
    }
}

/// Decode one canonical base64 upload (`fileUploads/upload`, the Remote
/// fallback the browser uses for a `Uint8Array` body).
pub fn decode_base64(data: &str) -> Result<Vec<u8>, Failure> {
    base64_decode(data).ok_or_else(|| Failure::new("INVALID_FILE_BASE64", "upload data is not valid base64"))
}

fn hex_digest(data: &[u8]) -> String {
    crate::crypto::hex(&sha256(data))
}

fn is_attachment_id(id: &str) -> bool {
    id.len() == 64 && id.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn extension_of(media_type: &str) -> &'static str {
    match media_type {
        "image/png" => "png",
        "image/jpeg" => "jpg",
        "image/webp" => "webp",
        "image/gif" => "gif",
        _ => "bin",
    }
}

/// The display name is never a path: drop separators and control characters.
fn sanitize_name(raw: &str) -> String {
    let leaf = raw
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(raw)
        .trim()
        .trim_matches('.');
    let cleaned: String = leaf
        .chars()
        .filter(|character| !character.is_control() && *character != '\0')
        .take(120)
        .collect();
    cleaned.trim().to_string()
}

/// Detect one supported raster's media type and intrinsic dimensions from its
/// header (no full decode: the platform has no image decoder here).
pub fn probe_image(data: &[u8]) -> Option<ProbedImage> {
    probe_png(data).or_else(|| probe_gif(data)).or_else(|| probe_jpeg(data)).or_else(|| probe_webp(data))
}

fn probe_png(data: &[u8]) -> Option<ProbedImage> {
    if data.len() < 33 || &data[..8] != b"\x89PNG\r\n\x1a\n" || &data[12..16] != b"IHDR" {
        return None;
    }
    let width = u32::from_be_bytes([data[16], data[17], data[18], data[19]]);
    let height = u32::from_be_bytes([data[20], data[21], data[22], data[23]]);
    dimensions("image/png", width, height)
}

fn probe_gif(data: &[u8]) -> Option<ProbedImage> {
    if data.len() < 10 || &data[..4] != b"GIF8" || (data[4] != b'7' && data[4] != b'9') || data[5] != b'a' {
        return None;
    }
    let width = u16::from_le_bytes([data[6], data[7]]) as u32;
    let height = u16::from_le_bytes([data[8], data[9]]) as u32;
    dimensions("image/gif", width, height)
}

fn probe_jpeg(data: &[u8]) -> Option<ProbedImage> {
    if data.len() < 4 || data[0] != 0xFF || data[1] != 0xD8 {
        return None;
    }
    let mut index = 2usize;
    while index + 4 <= data.len() {
        if data[index] != 0xFF {
            index += 1;
            continue;
        }
        while index + 1 < data.len() && data[index + 1] == 0xFF {
            index += 1;
        }
        if index + 1 >= data.len() {
            return None;
        }
        let marker = data[index + 1];
        if marker == 0xD8 || marker == 0x01 || (0xD0..=0xD7).contains(&marker) {
            index += 2;
            continue;
        }
        if marker == 0xD9 || marker == 0xDA {
            return None;
        }
        if index + 4 > data.len() {
            return None;
        }
        let length = u16::from_be_bytes([data[index + 2], data[index + 3]]) as usize;
        let is_sof = matches!(
            marker,
            0xC0..=0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF
        );
        if is_sof {
            if index + 9 > data.len() {
                return None;
            }
            let height = u16::from_be_bytes([data[index + 5], data[index + 6]]) as u32;
            let width = u16::from_be_bytes([data[index + 7], data[index + 8]]) as u32;
            return dimensions("image/jpeg", width, height);
        }
        if length < 2 {
            return None;
        }
        index += 2 + length;
    }
    None
}

fn probe_webp(data: &[u8]) -> Option<ProbedImage> {
    if data.len() < 30 || &data[..4] != b"RIFF" || &data[8..12] != b"WEBP" {
        return None;
    }
    match &data[12..16] {
        b"VP8 " => {
            if data.len() < 30 || data[23] != 0x9D || data[24] != 0x01 || data[25] != 0x2A {
                return None;
            }
            let width = u16::from_le_bytes([data[26], data[27]]) as u32 & 0x3FFF;
            let height = u16::from_le_bytes([data[28], data[29]]) as u32 & 0x3FFF;
            dimensions("image/webp", width, height)
        }
        b"VP8L" => {
            if data.len() < 25 || data[20] != 0x2F {
                return None;
            }
            let bits = u32::from_le_bytes([data[21], data[22], data[23], data[24]]);
            let width = (bits & 0x3FFF) + 1;
            let height = ((bits >> 14) & 0x3FFF) + 1;
            dimensions("image/webp", width, height)
        }
        b"VP8X" => {
            if data.len() < 30 {
                return None;
            }
            let width = 1 + u32::from_le_bytes([data[24], data[25], data[26], 0]);
            let height = 1 + u32::from_le_bytes([data[27], data[28], data[29], 0]);
            dimensions("image/webp", width, height)
        }
        _ => None,
    }
}

fn dimensions(media_type: &'static str, width: u32, height: u32) -> Option<ProbedImage> {
    if width == 0 || height == 0 {
        return None;
    }
    Some(ProbedImage {
        media_type,
        width,
        height,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn png(width: u32, height: u32) -> Vec<u8> {
        let mut bytes = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
        bytes.extend_from_slice(&width.to_be_bytes());
        bytes.extend_from_slice(&height.to_be_bytes());
        bytes.extend_from_slice(&[8, 6, 0, 0, 0]);
        bytes.extend_from_slice(&[0, 0, 0, 0]);
        bytes
    }

    fn jpeg(width: u16, height: u16) -> Vec<u8> {
        let mut bytes = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10];
        bytes.extend_from_slice(&[0x4A, 0x46, 0x49, 0x46, 0, 1, 1, 0, 0, 1, 0, 1, 0, 0]);
        bytes.extend_from_slice(&[0xFF, 0xC0, 0x00, 0x11, 0x08]);
        bytes.extend_from_slice(&height.to_be_bytes());
        bytes.extend_from_slice(&width.to_be_bytes());
        bytes.extend_from_slice(&[0x03, 1, 0x22, 0, 2, 0x11, 1, 3, 0x11, 1]);
        bytes
    }

    fn gif(width: u16, height: u16) -> Vec<u8> {
        let mut bytes = b"GIF89a".to_vec();
        bytes.extend_from_slice(&width.to_le_bytes());
        bytes.extend_from_slice(&height.to_le_bytes());
        bytes.extend_from_slice(&[0, 0, 0]);
        bytes
    }

    #[test]
    fn probes_the_four_accepted_formats() {
        assert_eq!(
            probe_image(&png(512, 300)),
            Some(ProbedImage { media_type: "image/png", width: 512, height: 300 })
        );
        assert_eq!(
            probe_image(&jpeg(640, 480)),
            Some(ProbedImage { media_type: "image/jpeg", width: 640, height: 480 })
        );
        assert_eq!(
            probe_image(&gif(32, 16)),
            Some(ProbedImage { media_type: "image/gif", width: 32, height: 16 })
        );
        // Lossy WebP: chunk size, 3-byte frame tag, start code 0x9D 0x01 0x2A,
        // then the 14-bit width/height.
        let mut webp = b"RIFF\0\0\0\0WEBPVP8 ".to_vec();
        webp.extend_from_slice(&[0x1E, 0, 0, 0]);
        webp.extend_from_slice(&[0x00, 0x00, 0x00, 0x9D, 0x01, 0x2A]);
        webp.extend_from_slice(&256u16.to_le_bytes());
        webp.extend_from_slice(&128u16.to_le_bytes());
        assert_eq!(
            probe_image(&webp),
            Some(ProbedImage { media_type: "image/webp", width: 256, height: 128 })
        );
        assert_eq!(probe_image(b"not an image"), None);
    }

    #[test]
    fn rejects_oversize_and_mismatched_declared_types() {
        let store = UploadStore::new(None);
        let oversized = vec![0u8; (MAX_IMAGE_BYTES + 1) as usize];
        assert_eq!(
            store.store_image(&oversized, Some("image/png"), None).unwrap_err().reason,
            "IMAGE_TOO_LARGE"
        );
        assert_eq!(
            store
                .store_image(&png(1, 1), Some("image/jpeg"), None)
                .unwrap_err()
                .reason,
            "IMAGE_TYPE_MISMATCH"
        );
        assert_eq!(
            store
                .store_image(&png(1, 1), Some("image/bmp"), None)
                .unwrap_err()
                .reason,
            "UNSUPPORTED_IMAGE_TYPE"
        );
        assert_eq!(
            store
                .store_image(b"garbage", Some("image/png"), None)
                .unwrap_err()
                .reason,
            "INVALID_IMAGE"
        );
    }

    #[test]
    fn stages_receipts_per_session_and_sanitises_names() {
        let store = UploadStore::new(None);
        let image = store.store_image(&png(4, 4), Some("image/png"), Some("../../a b.png")).unwrap();
        assert_eq!(image.name.as_deref(), Some("a b.png"));
        assert_eq!(image.bytes, png(4, 4).len() as u64);
        let receipt = store.stage("session-a", Staged::Image(image.clone()));
        assert!(store.resolve("session-a", &receipt).is_some());
        assert!(store.resolve("session-b", &receipt).is_none());
        assert!(store.resolve("session-a", "nope").is_none());
    }

    #[test]
    fn stores_and_reads_objects_from_disk() {
        let dir = std::env::temp_dir().join(format!("dsh-uploads-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let store = UploadStore::new(Some(&dir));
        let image = store.store_image(&png(8, 6), Some("image/png"), None).unwrap();
        let (read, bytes) = store.read_image(&image.attachment_id).unwrap();
        assert_eq!(read.width, 8);
        assert_eq!(bytes, png(8, 6));
        assert_eq!(store.image_source(&image).unwrap()["media_type"], "image/png");
        assert!(store.store_image(&jpeg(10, 10), Some("image/jpeg"), None).is_ok());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn attachment_ids_must_be_digests() {
        let store = UploadStore::new(None);
        assert_eq!(
            store.read_image("../../etc/passwd").unwrap_err().reason,
            "INVALID_ATTACHMENT_REF"
        );
    }

    #[test]
    fn upload_values_match_the_client_parser() {
        let store = UploadStore::new(None);
        let image = Staged::Image(
            store
                .store_image(&png(2, 3), Some("image/png"), Some("photo.png"))
                .unwrap(),
        );
        let receipt = store.stage("session-a", image.clone());
        let value = upload_value(&receipt, &image);
        assert!(value["receiptId"].as_str().unwrap().starts_with("receipt-"));
        assert_eq!(value["image"]["mediaType"], "image/png");
        assert_eq!(value["image"]["width"], 2);
        assert_eq!(value["image"]["height"], 3);
        assert_eq!(value["image"]["name"], "photo.png");
        assert!(value["file"].is_null());

        let file = Staged::File(store.store_file(b"hello", Some("a.txt")).unwrap());
        let value = upload_value(&store.stage("session-a", file.clone()), &file);
        assert_eq!(value["file"]["name"], "a.txt");
        assert_eq!(value["file"]["bytes"], 5);
        assert!(value["image"].is_null());
    }

    #[test]
    fn prompt_blocks_carry_reference_and_source() {
        let dir = std::env::temp_dir().join(format!("dsh-uploads-block-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let store = UploadStore::new(Some(&dir));
        let image = store.store_image(&png(5, 5), Some("image/png"), None).unwrap();
        let block = store.image_prompt_block(&image).unwrap();
        assert_eq!(block["type"], "image");
        assert_eq!(block["attachment"]["attachmentId"], image.attachment_id);
        assert_eq!(block["source"]["type"], "base64");
        assert_eq!(block["source"]["media_type"], "image/png");
        let _ = fs::remove_dir_all(&dir);
    }
}
