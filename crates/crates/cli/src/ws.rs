//! Minimal RFC 6455 client used for `/api/remote.mux`.
//!
//! Client frames must be masked; the mask key is a time-seeded xorshift (it is
//! obfuscation mandated by the RFC, not a secret).

use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::Value;

use dsh_host::crypto::{base64_encode, sha1};

use crate::http::{parse_url, Target};

pub struct WsClient {
    stream: TcpStream,
    buffer: Vec<u8>,
    target: Target,
}

impl WsClient {
    pub fn connect(url: &str, cookie: &str) -> Result<Self, String> {
        let target = parse_url(url)?;
        let mut stream = TcpStream::connect((target.host.as_str(), target.port))
            .map_err(|cause| format!("cannot connect to {}: {cause}", target.authority()))?;
        stream
            .set_read_timeout(Some(Duration::from_secs(60)))
            .map_err(|cause| cause.to_string())?;
        let key = base64_encode(&random_bytes(16));
        let request = format!(
            "GET /api/remote.mux HTTP/1.1\r\nhost: {}\r\nupgrade: websocket\r\nconnection: Upgrade\r\nsec-websocket-key: {key}\r\nsec-websocket-version: 13\r\ncookie: {cookie}\r\n\r\n",
            target.authority()
        );
        stream
            .write_all(request.as_bytes())
            .and_then(|()| stream.flush())
            .map_err(|cause| format!("handshake write failed: {cause}"))?;
        // Read the handshake response headers.
        let mut raw = Vec::new();
        let mut chunk = [0u8; 1024];
        loop {
            if let Some(position) = find(&raw, b"\r\n\r\n") {
                let leftover = raw[position + 4..].to_vec();
                let head = String::from_utf8_lossy(&raw[..position]).to_string();
                let status: u16 = head
                    .split_whitespace()
                    .nth(1)
                    .and_then(|code| code.parse().ok())
                    .unwrap_or(0);
                if status != 101 {
                    return Err(format!(
                        "websocket upgrade rejected: {status} {}",
                        head.replace("\r\n", " | ")
                    ));
                }
                return Ok(Self {
                    stream,
                    buffer: leftover,
                    target,
                });
            }
            let read = stream
                .read(&mut chunk)
                .map_err(|cause| format!("handshake read failed: {cause}"))?;
            if read == 0 {
                return Err("websocket upgrade closed early".to_string());
            }
            raw.extend_from_slice(&chunk[..read]);
        }
    }

    pub fn target(&self) -> &Target {
        &self.target
    }

    pub fn send_json(&mut self, value: &Value) -> Result<(), String> {
        let text = serde_json::to_string(value).map_err(|cause| cause.to_string())?;
        self.send_frame(0x1, text.as_bytes())
    }

    fn send_frame(&mut self, opcode: u8, payload: &[u8]) -> Result<(), String> {
        let mask = random_bytes(4);
        let mut frame = Vec::with_capacity(payload.len() + 14);
        frame.push(0x80 | opcode);
        let length = payload.len();
        if length < 126 {
            frame.push(0x80 | length as u8);
        } else if length <= u16::MAX as usize {
            frame.push(0x80 | 126);
            frame.extend_from_slice(&(length as u16).to_be_bytes());
        } else {
            frame.push(0x80 | 127);
            frame.extend_from_slice(&(length as u64).to_be_bytes());
        }
        frame.extend_from_slice(&mask);
        for (index, byte) in payload.iter().enumerate() {
            frame.push(byte ^ mask[index % 4]);
        }
        self.stream
            .write_all(&frame)
            .and_then(|()| self.stream.flush())
            .map_err(|cause| format!("websocket write failed: {cause}"))
    }

    pub fn close(&mut self) {
        let _ = self.send_frame(0x8, &[]);
    }

    /// Next text frame as JSON; `None` on timeout.
    pub fn read_json(&mut self, timeout: Duration) -> Result<Option<Value>, String> {
        match self.read_frame(timeout)? {
            None => Ok(None),
            Some(Frame::Text(text)) => serde_json::from_str(&text)
                .map(Some)
                .map_err(|cause| format!("malformed JSON frame ({cause}): {text}")),
            Some(Frame::Close) => Err("websocket closed by the host".to_string()),
            Some(_) => Ok(None),
        }
    }

    fn read_frame(&mut self, timeout: Duration) -> Result<Option<Frame>, String> {
        self.stream
            .set_read_timeout(Some(timeout))
            .map_err(|cause| cause.to_string())?;
        loop {
            if let Some(frame) = parse_frame(&mut self.buffer).map_err(|cause| cause)? {
                return Ok(Some(frame));
            }
            let mut chunk = [0u8; 8192];
            match self.stream.read(&mut chunk) {
                Ok(0) => return Ok(Some(Frame::Close)),
                Ok(read) => self.buffer.extend_from_slice(&chunk[..read]),
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    return Ok(None)
                }
                Err(error) => return Err(format!("websocket read failed: {error}")),
            }
        }
    }
}

pub enum Frame {
    Text(String),
    Close,
    Other,
}

fn parse_frame(buffer: &mut Vec<u8>) -> Result<Option<Frame>, String> {
    if buffer.len() < 2 {
        return Ok(None);
    }
    let b0 = buffer[0];
    let b1 = buffer[1];
    let opcode = b0 & 0x0f;
    let masked = b1 & 0x80 != 0;
    let mut length = (b1 & 0x7f) as usize;
    let mut offset = 2usize;
    if length == 126 {
        if buffer.len() < offset + 2 {
            return Ok(None);
        }
        length = u16::from_be_bytes([buffer[offset], buffer[offset + 1]]) as usize;
        offset += 2;
    } else if length == 127 {
        if buffer.len() < offset + 8 {
            return Ok(None);
        }
        let mut raw = [0u8; 8];
        raw.copy_from_slice(&buffer[offset..offset + 8]);
        length = u64::from_be_bytes(raw) as usize;
        offset += 8;
    }
    let mask = if masked {
        if buffer.len() < offset + 4 {
            return Ok(None);
        }
        let mask = [
            buffer[offset],
            buffer[offset + 1],
            buffer[offset + 2],
            buffer[offset + 3],
        ];
        offset += 4;
        Some(mask)
    } else {
        None
    };
    if buffer.len() < offset + length {
        return Ok(None);
    }
    let mut payload = buffer[offset..offset + length].to_vec();
    if let Some(mask) = mask {
        for (index, byte) in payload.iter_mut().enumerate() {
            *byte ^= mask[index % 4];
        }
    }
    buffer.drain(..offset + length);
    let frame = match opcode {
        0x1 | 0x0 => Frame::Text(String::from_utf8_lossy(&payload).to_string()),
        0x8 => Frame::Close,
        _ => Frame::Other,
    };
    Ok(Some(frame))
}

fn random_bytes(count: usize) -> Vec<u8> {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos() as u64)
        .unwrap_or(0);
    let mut state = nanos ^ ((std::process::id() as u64) << 32) | 1;
    let mut out = Vec::with_capacity(count);
    while out.len() < count {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        out.extend_from_slice(&state.to_be_bytes());
    }
    out.truncate(count);
    out
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

/// Keep the SHA-1 import meaningful for tests: the WebSocket accept key is
/// verified in `dsh_host`, the CLI only needs it for nothing more.
#[allow(dead_code)]
fn accept_key(client_key: &str) -> String {
    let mut material = client_key.as_bytes().to_vec();
    material.extend_from_slice(b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11");
    base64_encode(&sha1(&material))
}
