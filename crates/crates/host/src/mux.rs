//! `/api/remote.mux`: the single WebSocket that multiplexes logical streams.
//!
//! Wire frames follow `api-gateway/src/stream-protocol.ts` (contract §4):
//!
//! ```text
//! C→S  { type:'open', streamId, endpoint, payload:{args:{...}} }
//! C→S  { type:'item'|'end'|'cancel', streamId }
//! S→C  { type:'item', streamId, value }
//! S→C  { type:'error', streamId, error:{code,message,details} }
//! S→C  { type:'end', streamId }
//! ```
//!
//! One browser socket carries many logical streams keyed by the **browser's**
//! `streamId`. Which endpoint produces which frames is `streams.rs`; this module
//! is only the relay (open → pump → item/error, cancel → abort).
//!
//! Local streams have no uplink payload, so browser `item` frames are dropped
//! (the contract has no uplink for them), exactly like the JS reference
//! (`packages/protocol-cli/src/host/mux-relay.mjs`).

use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use serde_json::{json, Value};

use crate::api::{CODE_METHOD_UNAVAILABLE, CODE_SESSION_NOT_FOUND};
use crate::crypto::{base64_encode, sha1};
use crate::http::Request;
use crate::streams;
use crate::HostContext;

const WS_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";

pub fn accept_key(client_key: &str) -> String {
    let mut material = Vec::new();
    material.extend_from_slice(client_key.as_bytes());
    material.extend_from_slice(WS_GUID.as_bytes());
    base64_encode(&sha1(&material))
}

#[derive(Debug)]
pub enum Frame {
    Text(String),
    Binary(Vec<u8>),
    Ping(Vec<u8>),
    Pong,
    Close,
    Other,
}

pub struct WsConn {
    stream: TcpStream,
    buffer: Vec<u8>,
}

impl WsConn {
    pub fn new(stream: TcpStream) -> Self {
        Self {
            stream,
            buffer: Vec::new(),
        }
    }

    pub fn write_handshake(&mut self, client_key: &str) -> io::Result<()> {
        let response = format!(
            "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {}\r\n\r\n",
            accept_key(client_key)
        );
        self.stream.write_all(response.as_bytes())?;
        self.stream.flush()
    }

    pub fn send_json(&mut self, value: &Value) -> io::Result<()> {
        let text = serde_json::to_string(value).unwrap_or_else(|_| "{}".to_string());
        self.send_frame(0x1, text.as_bytes())
    }

    pub fn send_text(&mut self, text: &str) -> io::Result<()> {
        self.send_frame(0x1, text.as_bytes())
    }

    pub fn send_pong(&mut self, payload: &[u8]) -> io::Result<()> {
        self.send_frame(0xA, payload)
    }

    fn send_frame(&mut self, opcode: u8, payload: &[u8]) -> io::Result<()> {
        let frame = encode_frame(opcode, payload, None);
        self.stream.write_all(&frame)?;
        self.stream.flush()
    }

    /// Read one frame. `Ok(None)` means the timeout elapsed with no complete frame.
    pub fn read_frame(&mut self, timeout: Duration) -> io::Result<Option<Frame>> {
        self.stream.set_read_timeout(Some(timeout))?;
        loop {
            if let Some(parsed) = parse_frame(&mut self.buffer) {
                return parsed.map(Some);
            }
            let mut chunk = [0u8; 8192];
            match self.stream.read(&mut chunk) {
                Ok(0) => return Ok(Some(Frame::Close)),
                Ok(read) => self.buffer.extend_from_slice(&chunk[..read]),
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) =>
                {
                    return Ok(None)
                }
                Err(error) => return Err(error),
            }
        }
    }
}

/// Encode one RFC6455 frame. Server→browser and browser→server frames are
/// unmasked; a **client** (the voice-stream bridge talking to DashScope) must
/// mask, so the mask is an explicit option here.
pub(crate) fn encode_frame(opcode: u8, payload: &[u8], mask: Option<[u8; 4]>) -> Vec<u8> {
    let mut frame = Vec::with_capacity(payload.len() + 14);
    frame.push(0x80 | opcode);
    let mask_bit = if mask.is_some() { 0x80 } else { 0x00 };
    let length = payload.len();
    if length < 126 {
        frame.push(mask_bit | length as u8);
    } else if length <= u16::MAX as usize {
        frame.push(mask_bit | 126);
        frame.extend_from_slice(&(length as u16).to_be_bytes());
    } else {
        frame.push(mask_bit | 127);
        frame.extend_from_slice(&(length as u64).to_be_bytes());
    }
    match mask {
        Some(key) => {
            frame.extend_from_slice(&key);
            frame.extend(payload.iter().enumerate().map(|(index, byte)| byte ^ key[index % 4]));
        }
        None => frame.extend_from_slice(payload),
    }
    frame
}

/// Parse one frame out of the front of `buffer`, draining what it consumes.
pub(crate) fn parse_frame(buffer: &mut Vec<u8>) -> Option<io::Result<Frame>> {
    if buffer.len() < 2 {
        return None;
    }
    let b0 = buffer[0];
    let b1 = buffer[1];
    let opcode = b0 & 0x0f;
    let masked = b1 & 0x80 != 0;
    let mut length = (b1 & 0x7f) as usize;
    let mut offset = 2usize;
    if length == 126 {
        if buffer.len() < offset + 2 {
            return None;
        }
        length = u16::from_be_bytes([buffer[offset], buffer[offset + 1]]) as usize;
        offset += 2;
    } else if length == 127 {
        if buffer.len() < offset + 8 {
            return None;
        }
        let mut raw = [0u8; 8];
        raw.copy_from_slice(&buffer[offset..offset + 8]);
        length = u64::from_be_bytes(raw) as usize;
        offset += 8;
    }
    let mask = if masked {
        if buffer.len() < offset + 4 {
            return None;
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
        return None;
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
        0x2 => Frame::Binary(payload),
        0x8 => Frame::Close,
        0x9 => Frame::Ping(payload),
        0xA => Frame::Pong,
        _ => Frame::Other,
    };
    Some(Ok(frame))
}

struct OpenStream {
    stream_id: Value,
    stop: Arc<AtomicBool>,
}

pub fn serve(stream: TcpStream, request: &Request, context: Arc<HostContext>) -> io::Result<()> {
    let client_key = request
        .header("sec-websocket-key")
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "missing sec-websocket-key"))?;
    stream.set_nodelay(true).ok();
    let mut conn = WsConn::new(stream);
    conn.write_handshake(client_key)?;

    let (frame_sender, frame_receiver) = mpsc::channel::<(String, Value)>();
    let mut streams: HashMap<String, OpenStream> = HashMap::new();
    loop {
        // 1. Push whatever the stream producers emitted.
        loop {
            match frame_receiver.try_recv() {
                Ok((key, value)) => {
                    if let Some(open) = streams.get(&key) {
                        if conn
                            .send_json(&json!({
                                "type": "item",
                                "streamId": open.stream_id,
                                "value": value,
                            }))
                            .is_err()
                        {
                            return Ok(());
                        }
                    }
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => return Ok(()),
            }
        }

        // 2. Read client control frames.
        match conn.read_frame(Duration::from_millis(25)) {
            Ok(None) => continue,
            Ok(Some(Frame::Close)) | Err(_) => break,
            Ok(Some(Frame::Ping(payload))) => {
                conn.send_pong(&payload)?;
            }
            Ok(Some(Frame::Text(text))) => {
                handle_client_frame(
                    &mut conn,
                    &mut streams,
                    &context,
                    &frame_sender,
                    &text,
                )?;
            }
            Ok(Some(_)) => {}
        }
    }
    for open in streams.values() {
        open.stop.store(true, Ordering::SeqCst);
    }
    Ok(())
}

fn handle_client_frame(
    conn: &mut WsConn,
    streams: &mut HashMap<String, OpenStream>,
    context: &Arc<HostContext>,
    frame_sender: &mpsc::Sender<(String, Value)>,
    text: &str,
) -> io::Result<()> {
    let frame: Value = match serde_json::from_str(text) {
        Ok(value) => value,
        Err(_) => return send_error(conn, Value::Null, "gateway/protocol", "malformed frame"),
    };
    let kind = frame.get("type").and_then(Value::as_str).unwrap_or_default();
    let stream_id = frame.get("streamId").cloned().unwrap_or(Value::Null);
    let key = stream_id.to_string();
    match kind {
        "open" => {
            if streams.contains_key(&key) {
                return send_error(
                    conn,
                    stream_id,
                    "gateway/protocol",
                    "a stream with this streamId is already open",
                );
            }
            let endpoint = frame
                .get("endpoint")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let args = frame
                .get("payload")
                .and_then(|payload| payload.get("args"))
                .cloned()
                .unwrap_or_else(|| json!({}));
            if endpoint == "session/follow" && streams::session_id_of(&args).is_none() {
                return send_error(
                    conn,
                    stream_id,
                    "gateway/arguments-invalid",
                    "session/follow requires payload.args.request.address.sessionId",
                );
            }
            let stop = Arc::new(AtomicBool::new(false));
            match streams::open(&endpoint, &args, context, Arc::clone(&stop)) {
                Ok(receiver) => {
                    context.record_stream_open(&endpoint);
                    pump(frame_sender.clone(), key.clone(), receiver, Arc::clone(&stop));
                    streams.insert(key, OpenStream { stream_id, stop });
                    Ok(())
                }
                Err(error) => send_error(conn, stream_id, error.code, error.message),
            }
        }
        "cancel" => {
            if let Some(open) = streams.remove(&key) {
                open.stop.store(true, Ordering::SeqCst);
            }
            Ok(())
        }
        // Local streams own their own state; the contract has no uplink payload
        // for them, so a client `item`/`end` is acknowledged by being dropped.
        "item" | "end" => Ok(()),
        other => send_error(
            conn,
            stream_id,
            "gateway/protocol",
            format!("unknown frame type {other}"),
        ),
    }
}

fn pump(
    sender: mpsc::Sender<(String, Value)>,
    key: String,
    receiver: Receiver<Value>,
    stop: Arc<AtomicBool>,
) {
    thread::Builder::new()
        .name("dsh-mux-pump".into())
        .spawn(move || {
            for value in receiver {
                if stop.load(Ordering::SeqCst) {
                    return;
                }
                if sender.send((key.clone(), value)).is_err() {
                    return;
                }
            }
        })
        .ok();
}

fn send_error(
    conn: &mut WsConn,
    stream_id: Value,
    code: &str,
    message: impl Into<String>,
) -> io::Result<()> {
    conn.send_json(&json!({
        "type": "error",
        "streamId": stream_id,
        "error": { "code": code, "message": message.into(), "details": {} },
    }))
}

/// Re-exported for the unary layer (`session/follow` details codes).
pub fn not_found_code() -> &'static str {
    CODE_SESSION_NOT_FOUND
}

pub fn unavailable_code() -> &'static str {
    CODE_METHOD_UNAVAILABLE
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accept_key_matches_rfc6455() {
        assert_eq!(
            accept_key("dGhlIHNhbXBsZSBub25jZQ=="),
            "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
        );
    }

    #[test]
    fn client_frames_are_unmasked() {
        // "hello" masked with key [1,2,3,4]
        let mask = [1u8, 2, 3, 4];
        let payload: Vec<u8> = b"hello"
            .iter()
            .enumerate()
            .map(|(index, byte)| byte ^ mask[index % 4])
            .collect();
        let mut frame = vec![0x81, 0x80 | payload.len() as u8];
        frame.extend_from_slice(&mask);
        frame.extend_from_slice(&payload);
        let mut buffer = frame;
        match parse_frame(&mut buffer).unwrap().unwrap() {
            Frame::Text(text) => assert_eq!(text, "hello"),
            other => panic!("unexpected frame: {other:?}"),
        }
        assert!(buffer.is_empty());
    }

    #[test]
    fn incomplete_frames_wait_for_more_bytes() {
        let mut buffer = vec![0x81];
        assert!(parse_frame(&mut buffer).is_none());
        buffer.push(0x03);
        buffer.extend_from_slice(b"abc");
        match parse_frame(&mut buffer).unwrap().unwrap() {
            Frame::Text(text) => assert_eq!(text, "abc"),
            other => panic!("unexpected frame: {other:?}"),
        }
    }
}
