//! Phone-side distribution endpoint: serve the `dsh-mobile-bridge` bundle that
//! is packed into the APK's `assets/dist/`.
//!
//! The APK build copies three files into `files/rhost/dist/` (see
//! `DistAssets.java`):
//!
//! ```text
//! manifest.json   name/version/sha256/size, supported DSH range, pairing method
//! bundle.tgz      the `dsh-mobile-bridge` package (npm pack layout)
//! install.md      the human install guide ({{BASE_URL}} is filled per request)
//! ```
//!
//! Routes:
//!
//! | route | auth | behaviour |
//! |---|---|---|
//! | `GET /` | none | a small page listing the three resources |
//! | `GET /llms.txt` | none | the agent-facing index (plain text, host-derived URLs) |
//! | `GET /dist/manifest.json` | none | the manifest, plus the runtime `baseUrl` |
//! | `GET /dist/install.md` | none | the guide with this request's origin filled in |
//! | `GET /dist/bundle.tgz` | `Authorization: Bearer <pairing code>` | the package |
//!
//! The listener binds all interfaces (`0.0.0.0`, override with `DSH_DIST_BIND`)
//! so a mesh peer can reach it; only the bundle is protected because the
//! manifest and the guide contain no secret. The bearer is the same live code
//! as the Host's `GET /?token=` exchange (`crate::paircode`), compared in
//! constant time, never logged, and rate-limited per source.

use std::io::{self, Read, Write};
use std::net::{IpAddr, SocketAddr, TcpListener, TcpStream};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use serde_json::Value;

use crate::http::{self, Request, Response};
use crate::paircode::{PairCodeStore, PairVerdict};

/// Default distribution port (distinct from the Host's 18080 and mesh 17873).
pub const DEFAULT_PORT: u16 = 17875;
/// All interfaces: on Android this includes the EasyTier mesh address.
const DEFAULT_BIND: &str = "0.0.0.0";
/// Refuse an implausibly large bundle instead of holding it in memory.
const MAX_BUNDLE_BYTES: u64 = 32 * 1024 * 1024;

/// One live distribution listener.
pub struct DistServer {
    pub addr: SocketAddr,
    pair_code: Arc<PairCodeStore>,
    bundle: Arc<Vec<u8>>,
    stop: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

impl DistServer {
    /// Start from `<stateRoot>/dist/`; returns `Ok(None)` when the APK had no
    /// distribution assets (an older install), so the Host still starts.
    pub fn start(state_root: &Path, pair_code: Arc<PairCodeStore>) -> io::Result<Option<Self>> {
        let dir = state_root.join("dist");
        if !dir.join("manifest.json").is_file() {
            return Ok(None);
        }
        let bind = std::env::var("DSH_DIST_BIND")
            .ok()
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| format!("{DEFAULT_BIND}:{DEFAULT_PORT}"));
        Self::start_with_bind(&dir, pair_code, &bind).map(Some)
    }

    /// Explicit bind, for tests and non-default deployments.
    pub fn start_with_bind(
        dir: &Path,
        pair_code: Arc<PairCodeStore>,
        bind: &str,
    ) -> io::Result<Self> {
        let manifest_text = std::fs::read(dir.join("manifest.json"))?;
        let manifest: Value = serde_json::from_slice(&manifest_text).map_err(|error| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("dist/manifest.json is not JSON: {error}"),
            )
        })?;
        let bundle_path = dir.join("bundle.tgz");
        let size = std::fs::metadata(&bundle_path)?.len();
        if size == 0 || size > MAX_BUNDLE_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("dist/bundle.tgz has an unusable size: {size}"),
            ));
        }
        let bundle = std::fs::read(&bundle_path)?;
        let install = std::fs::read_to_string(dir.join("install.md")).unwrap_or_else(|_| {
            "# dsh-mobile-bridge\n\nBundle download: `/dist/bundle.tgz`\n".to_string()
        });
        let listener = TcpListener::bind(bind)?;
        let addr = listener.local_addr()?;
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = Arc::clone(&stop);
        let manifest = Arc::new(manifest);
        let bundle = Arc::new(bundle);
        let install = Arc::new(install);
        let runtime = Arc::new(Runtime {
            pair_code: Arc::clone(&pair_code),
            manifest: Arc::clone(&manifest),
            bundle: Arc::clone(&bundle),
            install: Arc::clone(&install),
        });
        let join = thread::Builder::new()
            .name("dsh-dist-accept".into())
            .spawn(move || {
                for incoming in listener.incoming() {
                    if thread_stop.load(Ordering::SeqCst) {
                        break;
                    }
                    if let Ok(stream) = incoming {
                        let runtime = Arc::clone(&runtime);
                        thread::spawn(move || {
                            let _ = handle(stream, &runtime);
                        });
                    }
                }
            })?;
        Ok(Self {
            addr,
            pair_code,
            bundle,
            stop,
            join: Some(join),
        })
    }

    pub fn base_url(&self) -> String {
        format!("http://{}", self.addr)
    }

    pub fn token(&self) -> String {
        self.pair_code.snapshot().code
    }

    pub fn bundle_len(&self) -> usize {
        self.bundle.len()
    }

    pub fn shutdown(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(self.addr);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

impl Drop for DistServer {
    fn drop(&mut self) {
        if self.join.is_some() {
            self.shutdown();
        }
    }
}

struct Runtime {
    pair_code: Arc<PairCodeStore>,
    manifest: Arc<Value>,
    bundle: Arc<Vec<u8>>,
    install: Arc<String>,
}

fn handle(mut stream: TcpStream, runtime: &Runtime) -> io::Result<()> {
    stream.set_nodelay(true).ok();
    stream.set_read_timeout(Some(Duration::from_secs(15)))?;
    stream.set_write_timeout(Some(Duration::from_secs(15)))?;
    let source = stream
        .peer_addr()
        .map(|addr| addr.ip())
        .unwrap_or_else(|_| IpAddr::from([127, 0, 0, 1]));
    let request = match http::read_request(&mut stream) {
        Ok(Some(request)) => request,
        Ok(None) => return Ok(()),
        Err(cause) => {
            return http::write_response(
                &mut stream,
                &Response::text(400, "Bad Request", format!("bad request: {cause}\n")),
            )
        }
    };
    let head_only = request.method == "HEAD";
    let host = safe_host(&request);
    match (request.method.as_str(), request.path.as_str()) {
        ("GET" | "HEAD", "/") | ("GET" | "HEAD", "/index.html") => {
            write_body(&mut stream, &index_page(&host), "text/html; charset=utf-8", head_only)
        }
        ("GET" | "HEAD", "/llms.txt") => {
            write_body(
                &mut stream,
                llms_txt(&host).as_bytes(),
                "text/plain; charset=utf-8",
                head_only,
            )
        }
        ("GET" | "HEAD", "/dist/manifest.json") => {
            let mut value = (*runtime.manifest).clone();
            if let Some(object) = value.as_object_mut() {
                object.insert("baseUrl".into(), Value::String(format!("http://{host}")));
                object.insert(
                    "endpoints".into(),
                    serde_json::json!({
                        "manifest": "/dist/manifest.json",
                        "install": "/dist/install.md",
                        "bundle": "/dist/bundle.tgz",
                    }),
                );
            }
            write_body(
                &mut stream,
                &serde_json::to_vec(&value).unwrap_or_default(),
                "application/json; charset=utf-8",
                head_only,
            )
        }
        ("GET" | "HEAD", "/dist/install.md") => {
            let base = format!("http://{host}");
            let body = runtime.install.replace("{{BASE_URL}}", &base);
            write_body(&mut stream, body.as_bytes(), "text/markdown; charset=utf-8", head_only)
        }
        ("GET" | "HEAD", "/dist/bundle.tgz") => {
            match authorized(&request, source, &runtime.pair_code) {
                PairVerdict::Ok => {}
                PairVerdict::RateLimited => {
                    return http::write_response(
                        &mut stream,
                        &Response::text(
                            429,
                            "Too Many Requests",
                            "too many pairing attempts; wait a minute\n",
                        )
                        .with_header("retry-after", "60")
                        .with_header("cache-control", "no-store"),
                    );
                }
                PairVerdict::Denied => {
                    let body = "401 pairing required\n\n\
                        GET /dist/bundle.tgz requires the phone's 6-digit pairing code:\n\
                        \n  curl -fL -H \"Authorization: Bearer <code>\" http://<phone>:17875/dist/bundle.tgz\n\n\
                        /dist/manifest.json and /dist/install.md stay available without pairing.\n";
                    return http::write_response(
                        &mut stream,
                        &Response::text(401, "Unauthorized", body)
                            .with_header("www-authenticate", "Bearer realm=\"dsh-mobile-bridge\"")
                            .with_header("cache-control", "no-store"),
                    );
                }
            }
            let sha = runtime
                .manifest
                .get("bundle")
                .and_then(|bundle| bundle.get("sha256"))
                .and_then(Value::as_str)
                .unwrap_or("");
            write_headers(
                &mut stream,
                200,
                "OK",
                &[
                    ("content-type".into(), "application/gzip".into()),
                    ("content-disposition".into(), "attachment; filename=\"dsh-mobile-bridge.tgz\"".into()),
                    ("cache-control".into(), "no-store".into()),
                    ("x-bundle-sha256".into(), sha.to_string()),
                ],
                runtime.bundle.len(),
                head_only,
                &runtime.bundle,
            )
        }
        ("GET" | "HEAD", "/__host/health") => {
            write_body(&mut stream, br#"{"ok":true,"service":"dist"}"#, "application/json", head_only)
        }
        (_, path) if path.starts_with("/dist/") => http::write_response(
            &mut stream,
            &Response::text(404, "Not Found", format!("dist route not found: {path}\n")),
        ),
        _ => http::write_response(
            &mut stream,
            &Response::text(404, "Not Found", "not found\n"),
        ),
    }
}

/// Bearer check against the Host's one live code (constant time, rate limited).
fn authorized(request: &Request, source: IpAddr, pair_code: &PairCodeStore) -> PairVerdict {
    let Some(value) = request.header("authorization") else {
        return PairVerdict::Denied;
    };
    let Some(presented) = value
        .strip_prefix("Bearer ")
        .or_else(|| value.strip_prefix("bearer "))
    else {
        return PairVerdict::Denied;
    };
    pair_code.verify(source, presented.trim())
}

/// The `Host` header, restricted to characters that cannot break the HTML or
/// the URLs the page prints. Falls back to the loopback authority.
fn safe_host(request: &Request) -> String {
    let host = request.header("host").unwrap_or("127.0.0.1");
    if !host.is_empty()
        && host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | ':' | '-' | '[' | ']'))
    {
        host.to_string()
    } else {
        "127.0.0.1".to_string()
    }
}

/// `GET /llms.txt`: the llms.txt convention (`# title`, an intro paragraph,
/// then `- [name](URL): one line`), with every URL derived from this request's
/// Host so it works over the mesh as well as through `adb forward`.
fn llms_txt(host: &str) -> String {
    let base = format!("http://{host}");
    format!(
        "# dsh-mobile-bridge 手机分发源\n\n\
         这是手机上的 DSH 分发源：桌面插件包 dsh-mobile-bridge 由这台手机的 Rust Host 直接提供，不需要联网。\
         安装需要 6 位配对码（在手机 设置 → 本机 Host 查看）；清单和安装指南公开，只有插件包需要 `Authorization: Bearer <配对码>`。\n\n\
         - [清单 manifest.json]({base}/dist/manifest.json): 名称、版本、sha256、大小、支持的 DSH 范围与配对方式（无需配对码）。\n\
         - [安装指南 install.md]({base}/dist/install.md): 一步步安装与一条命令（无需配对码）。\n\
         - [插件包 bundle.tgz]({base}/dist/bundle.tgz): dsh-mobile-bridge 本体，安装需要 6 位配对码（Bearer）。\n\
         - [索引页 /]({base}/): 浏览器打开的资源列表页。\n"
    )
}

fn index_page(host: &str) -> Vec<u8> {
    let html = format!(
        r#"<!doctype html>
<html lang="zh">
<head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1">
<title>dsh-mobile-bridge distribution</title>
<style>
 body {{ font: 15px/1.55 ui-monospace,SFMono-Regular,Menlo,monospace; margin: 2.5rem auto; max-width: 52rem; padding: 0 1rem; color: #e6e6e6; background: #14161a; }}
 h1 {{ font-size: 1.25rem; color: #8ab4f8; }}
 a {{ color: #7ee787; }}
 code, pre {{ color: #ffd479; }}
 pre {{ background: #0d1015; padding: .8rem; overflow-x: auto; border-radius: .4rem; }}
 li {{ margin: .35rem 0; }}
</style></head>
<body>
<h1>dsh-mobile-bridge · 手机即分发源</h1>
<p>这台手机的 DSH Host 直接提供桌面插件包，不需要联网。</p>
<ul>
  <li><a href="/dist/manifest.json">/dist/manifest.json</a> — 名称、版本、sha256、大小、DSH 范围、配对方式</li>
  <li><a href="/dist/install.md">/dist/install.md</a> — 安装指南（含一条命令）</li>
  <li><a href="/dist/bundle.tgz">/dist/bundle.tgz</a> — bundle 本体（需要 <code>Authorization: Bearer &lt;配对码&gt;</code>）</li>
</ul>
<pre>curl -fL -H "Authorization: Bearer &lt;配对码&gt;" \
  -o dsh-mobile-bridge.tgz http://{host}/dist/bundle.tgz</pre>
<p>安装：<code>dsh plugin --profile desktop add ./dsh-mobile-bridge.tgz</code></p>
</body></html>
"#
    );
    html.into_bytes()
}

fn write_body(
    stream: &mut TcpStream,
    body: &[u8],
    content_type: &str,
    head_only: bool,
) -> io::Result<()> {
    write_headers(
        stream,
        200,
        "OK",
        &[("content-type".into(), content_type.to_string())],
        body.len(),
        head_only,
        body,
    )
}

fn write_headers(
    stream: &mut TcpStream,
    status: u16,
    reason: &str,
    headers: &[(String, String)],
    length: usize,
    head_only: bool,
    body: &[u8],
) -> io::Result<()> {
    let mut head = format!("HTTP/1.1 {status} {reason}\r\n");
    for (name, value) in headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str(&format!("content-length: {length}\r\nconnection: close\r\n\r\n"));
    stream.write_all(head.as_bytes())?;
    if !head_only {
        stream.write_all(body)?;
    }
    stream.flush()
}

/// Read a short body exactly, used by tests and future pair endpoints.
#[allow(dead_code)]
fn read_body(stream: &mut TcpStream, length: usize) -> io::Result<Vec<u8>> {
    let mut body = vec![0u8; length];
    stream.read_exact(&mut body)?;
    Ok(body)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("dsh-dist-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("dist")).unwrap();
        std::fs::write(
            dir.join("dist/manifest.json"),
            serde_json::json!({
                "schema": 1,
                "bundle": { "name": "dsh-mobile-bridge", "version": "0.1.0", "sha256": "abc123", "size": 5 },
                "dsh": { "engines": ">=0.2.2-rc.5 <0.3.0" }
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(dir.join("dist/bundle.tgz"), b"hello").unwrap();
        std::fs::write(
            dir.join("dist/install.md"),
            "curl {{BASE_URL}}/dist/bundle.tgz\n",
        )
        .unwrap();
        dir
    }

    fn raw_get(addr: SocketAddr, path: &str, auth: Option<&str>) -> (u16, String, Vec<u8>) {
        raw_get_with_host(addr, path, "10.144.0.5:17875", auth)
    }

    fn raw_get_with_host(
        addr: SocketAddr,
        path: &str,
        host: &str,
        auth: Option<&str>,
    ) -> (u16, String, Vec<u8>) {
        let mut stream = TcpStream::connect(addr).unwrap();
        let mut request = format!("GET {path} HTTP/1.1\r\nHost: {host}\r\n");
        if let Some(value) = auth {
            request.push_str(&format!("Authorization: {value}\r\n"));
        }
        request.push_str("Connection: close\r\n\r\n");
        stream.write_all(request.as_bytes()).unwrap();
        let mut bytes = Vec::new();
        stream.read_to_end(&mut bytes).unwrap();
        let split = bytes.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
        let head = String::from_utf8_lossy(&bytes[..split]).to_string();
        let status = head
            .lines()
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
            .and_then(|code| code.parse().ok())
            .unwrap_or(0);
        (status, head, bytes[split + 4..].to_vec())
    }

    #[test]
    fn manifest_and_guide_are_public_and_bundle_needs_the_token() {
        let dir = fixture("auth");
        let store = Arc::new(PairCodeStore::fixed(Some("123456")));
        let server =
            DistServer::start_with_bind(&dir.join("dist"), store, "127.0.0.1:0").unwrap();
        let addr = server.addr;

        let (status, _, body) = raw_get(addr, "/dist/manifest.json", None);
        assert_eq!(status, 200);
        let manifest: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(manifest["bundle"]["name"], "dsh-mobile-bridge");
        assert_eq!(manifest["baseUrl"], "http://10.144.0.5:17875");

        let (status, _, body) = raw_get(addr, "/dist/install.md", None);
        assert_eq!(status, 200);
        assert!(String::from_utf8_lossy(&body).contains("http://10.144.0.5:17875/dist/bundle.tgz"));

        let (status, head, _) = raw_get(addr, "/dist/bundle.tgz", None);
        assert_eq!(status, 401);
        assert!(head.to_ascii_lowercase().contains("www-authenticate"));

        let (status, head, body) = raw_get(addr, "/dist/bundle.tgz", Some("Bearer 123456"));
        assert_eq!(status, 200);
        assert_eq!(body, b"hello");
        assert!(head.contains("x-bundle-sha256: abc123"));
        assert!(head.contains("content-disposition: attachment"));
        assert!(!head.contains("123456"), "the token must never be echoed");
    }

    #[test]
    fn llms_txt_is_public_and_uses_the_request_host() {
        let dir = fixture("llms");
        let store = Arc::new(PairCodeStore::fixed(Some("123456")));
        let server =
            DistServer::start_with_bind(&dir.join("dist"), store, "127.0.0.1:0").unwrap();

        // Public: no Authorization header, and no pairing code in the body.
        let (status, head, body) = raw_get(server.addr, "/llms.txt", None);
        assert_eq!(status, 200);
        assert!(
            head.to_ascii_lowercase()
                .contains("content-type: text/plain; charset=utf-8"),
            "unexpected headers: {head}"
        );
        let text = String::from_utf8(body).unwrap();
        assert!(text.starts_with("# "), "llms.txt must start with an H1: {text}");
        assert!(text.contains("手机上的 DSH 分发源"), "missing intro: {text}");
        assert!(text.contains("6 位配对码"), "missing pairing note: {text}");
        assert!(text.contains("设置 → 本机 Host"), "missing code location: {text}");
        for path in ["/dist/manifest.json", "/dist/install.md", "/dist/bundle.tgz"] {
            let url = format!("http://10.144.0.5:17875{path}");
            assert!(
                text.contains(&format!("]({url})")),
                "missing link {url}: {text}"
            );
        }
        assert!(
            text.contains("](http://10.144.0.5:17875/)"),
            "missing index link: {text}"
        );
        let bundle_line = text
            .lines()
            .find(|line| line.contains("/dist/bundle.tgz"))
            .unwrap();
        assert!(
            bundle_line.contains("Bearer"),
            "the bundle link must name the Bearer requirement: {bundle_line}"
        );
        assert!(!text.contains("123456"), "the pairing code must never be echoed");

        // The URLs come from each request's Host, not from the bind address.
        let (status, _, body) =
            raw_get_with_host(server.addr, "/llms.txt", "127.0.0.1:17875", None);
        assert_eq!(status, 200);
        let forwarded = String::from_utf8(body).unwrap();
        assert!(
            forwarded.contains("](http://127.0.0.1:17875/dist/manifest.json)"),
            "Host was not substituted: {forwarded}"
        );
        assert!(
            !forwarded.contains("10.144.0.5:17875"),
            "the old Host leaked into the new response"
        );
    }

    #[test]
    fn wrong_token_is_rejected_in_constant_time_shape() {
        let dir = fixture("wrong");
        let store = Arc::new(PairCodeStore::fixed(Some("123456")));
        let server =
            DistServer::start_with_bind(&dir.join("dist"), store, "127.0.0.1:0").unwrap();
        let (status, _, _) = raw_get(server.addr, "/dist/bundle.tgz", Some("Bearer 123457"));
        assert_eq!(status, 401);
        let (status, _, _) = raw_get(server.addr, "/dist/bundle.tgz", Some("Basic 123456"));
        assert_eq!(status, 401);
    }

    #[test]
    fn a_missing_assets_directory_is_not_an_error() {
        let dir = std::env::temp_dir().join(format!("dsh-dist-empty-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let store = Arc::new(PairCodeStore::fixed(Some("123456")));
        assert!(DistServer::start(&dir, store).unwrap().is_none());
    }
}
