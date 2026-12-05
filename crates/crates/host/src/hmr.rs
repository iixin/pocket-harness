//! The local HMR channel (`GET /plugins/events`).
//!
//! The official `dsh-client-hmr` module opens this endpoint as an SSE stream and
//! treats a close as an error ("client graph changes stop until the page
//! reloads"), so the hub keeps every stream open with comment heartbeats and
//! broadcasts `{type:'rebuilt',id,rev}` / `{type:'graph',graph}` frames.
//!
//! This round only needs the stream to stay healthy: connect, `retry`, and
//! heartbeats. The broadcast surface is here so a module rebuild can be pushed
//! without a page reload later.

use std::io::{self, Write};
use std::net::TcpStream;
use std::sync::mpsc::{channel, Sender};
use std::sync::Mutex;
use std::time::Duration;

use serde_json::Value;

/// How long an idle SSE stream waits before writing a comment heartbeat.
const HEARTBEAT: Duration = Duration::from_secs(15);

pub struct HmrHub {
    clients: Mutex<Vec<Sender<Value>>>,
}

impl Default for HmrHub {
    fn default() -> Self {
        Self::new()
    }
}

impl HmrHub {
    pub fn new() -> Self {
        Self {
            clients: Mutex::new(Vec::new()),
        }
    }

    pub fn client_count(&self) -> usize {
        self.clients
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .len()
    }

    /// Broadcast one frame to every open stream. Returns how many got it.
    pub fn broadcast(&self, frame: Value) -> usize {
        let mut clients = self.clients.lock().unwrap_or_else(|poison| poison.into_inner());
        clients.retain(|sender| sender.send(frame.clone()).is_ok());
        clients.len()
    }

    /// Serve one `GET /plugins/events` connection (anonymous, like the Host's).
    pub fn serve(&self, mut stream: TcpStream) -> io::Result<()> {
        stream.set_nodelay(true).ok();
        stream.set_write_timeout(Some(Duration::from_secs(10)))?;
        let head = "HTTP/1.1 200 OK\r\n\
             content-type: text/event-stream; charset=utf-8\r\n\
             cache-control: no-cache, no-store\r\n\
             connection: keep-alive\r\n\
             x-accel-buffering: no\r\n\r\n\
             retry: 2000\n\n";
        stream.write_all(head.as_bytes())?;
        stream.flush()?;

        let (sender, receiver) = channel::<Value>();
        self.clients
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .push(sender);

        loop {
            match receiver.recv_timeout(HEARTBEAT) {
                Ok(frame) => {
                    let line = format!("data: {}\n\n", serde_json::to_string(&frame).unwrap_or_default());
                    if stream.write_all(line.as_bytes()).is_err() || stream.flush().is_err() {
                        break;
                    }
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    if stream.write_all(b": heartbeat\n\n").is_err() || stream.flush().is_err() {
                        break;
                    }
                }
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn broadcast_reaches_registered_clients_and_prunes_dead_ones() {
        let hub = HmrHub::new();
        let (sender, receiver) = channel();
        hub.clients
            .lock()
            .unwrap()
            .push(sender);
        assert_eq!(hub.broadcast(serde_json::json!({ "type": "rebuilt", "id": "a", "rev": "1" })), 1);
        assert_eq!(receiver.recv().unwrap()["type"], "rebuilt");
        drop(receiver);
        assert_eq!(hub.broadcast(serde_json::json!({ "type": "graph" })), 0);
        assert_eq!(hub.client_count(), 0);
    }
}
