//! `dsh-rust-cli`: drive a dsh-rust host through the DSH wire protocol.
//!
//! ```text
//! dsh-rust-cli auth --url http://127.0.0.1:PORT --token TOKEN
//! dsh-rust-cli auth whoami
//! dsh-rust-cli sessions create [--cwd DIR]
//! dsh-rust-cli sessions list
//! dsh-rust-cli prompt <sessionId> --text "…"
//! dsh-rust-cli events <sessionId> [--before SEQ] [--max N]
//! dsh-rust-cli follow <sessionId> [--max-events N] [--no-exit]
//! ```

mod http;
mod jar;
mod ws;

use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{json, Map, Value};

use crate::http::{cookie_pair, parse_url};
use crate::jar::CookieJar;

fn usage() {
    eprintln!(
        r#"dsh-rust-cli — drive a dsh-rust host

USAGE:
  dsh-rust-cli auth --url <http://host:port> --token <launchToken> [--jar <path>]
  dsh-rust-cli auth whoami [--jar <path>]
  dsh-rust-cli sessions create [--cwd <dir>] [--json]
  dsh-rust-cli sessions list [--json]
  dsh-rust-cli prompt <sessionId> --text <text> [--client-tz <tz>]
  dsh-rust-cli events <sessionId> [--before <seq>] [--max <n>]
  dsh-rust-cli follow <sessionId> [--max-events <n>] [--no-exit]
  dsh-rust-cli raw <ns>/<method> [--args <json>]

EXIT: 0 ok · 1 transport/auth · 2 protocol error · 3 usage"#
    );
}

fn flag(args: &[String], name: &str) -> bool {
    args.iter().any(|arg| arg == name)
}

fn value(args: &[String], name: &str) -> Option<String> {
    let index = args.iter().position(|arg| arg == name)?;
    args.get(index + 1).cloned()
}

fn positionals(args: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let mut skip_next = false;
    for arg in args {
        if skip_next {
            skip_next = false;
            continue;
        }
        if arg.starts_with("--") {
            // Flags that take a value swallow the next token.
            if matches!(
                arg.as_str(),
                "--cwd" | "--text" | "--before" | "--max" | "--max-events" | "--client-tz"
                    | "--jar" | "--url" | "--token" | "--args"
            ) {
                skip_next = true;
            }
            continue;
        }
        out.push(arg.clone());
    }
    out
}

fn jar_path(args: &[String]) -> PathBuf {
    value(args, "--jar")
        .map(PathBuf::from)
        .unwrap_or_else(jar::default_path)
}

fn require_jar(args: &[String]) -> Result<CookieJar, String> {
    let path = jar_path(args);
    jar::load(&path).ok_or_else(|| {
        format!(
            "no cookie for {path:?}; run `dsh-rust-cli auth --url <url> --token <token>` first"
        )
    })
}

fn fail(message: impl Into<String>, code: i32) -> i32 {
    eprintln!("error: {}", message.into());
    code
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() {
        usage();
        std::process::exit(3);
    }
    let code = match args[0].as_str() {
        "auth" => cmd_auth(&args[1..]),
        "sessions" => cmd_sessions(&args[1..]),
        "prompt" => cmd_prompt(&args[1..]),
        "events" => cmd_events(&args[1..]),
        "follow" => cmd_follow(&args[1..]),
        "raw" => cmd_raw(&args[1..]),
        "help" | "--help" | "-h" => {
            usage();
            0
        }
        other => {
            eprintln!("unknown command `{other}`");
            usage();
            3
        }
    };
    std::process::exit(code);
}

fn cmd_auth(args: &[String]) -> i32 {
    if args.first().map(String::as_str) == Some("whoami") {
        let jar = match require_jar(args) {
            Ok(jar) => jar,
            Err(message) => return fail(message, 3),
        };
        let target = match parse_url(&jar.url) {
            Ok(target) => target,
            Err(message) => return fail(message, 3),
        };
        return match http::request(&target, "GET", "/", Some(&jar.cookie), None) {
            Ok(response) if response.status == 200 => {
                println!("authenticated {}", target.base_url());
                0
            }
            Ok(response) => fail(format!("HTTP {}", response.status), 1),
            Err(message) => fail(message, 1),
        };
    }
    let url = value(args, "--url").or_else(|| positionals(args).first().cloned());
    let token = value(args, "--token");
    let (Some(url), Some(token)) = (url, token) else {
        return fail("auth needs --url and --token", 3);
    };
    let target = match parse_url(&url) {
        Ok(target) => target,
        Err(message) => return fail(message, 3),
    };
    let response = match http::request(
        &target,
        "GET",
        &format!("/?token={token}"),
        None,
        None,
    ) {
        Ok(response) => response,
        Err(message) => return fail(message, 1),
    };
    match response.status {
        303 | 200 => {
            let Some(set_cookie) = response.header("set-cookie") else {
                return fail("token exchange answered without a cookie", 2);
            };
            let Some(pair) = cookie_pair(set_cookie) else {
                return fail(format!("cannot parse set-cookie: {set_cookie}"), 2);
            };
            let jar = CookieJar {
                url: target.base_url(),
                cookie: pair,
            };
            let path = jar_path(args);
            if let Err(cause) = jar::save(&path, &jar) {
                return fail(format!("cannot write cookie jar {path:?}: {cause}"), 1);
            }
            eprintln!("cookie stored in {path:?}");
            println!("authenticated {}", target.base_url());
            0
        }
        401 => fail("token rejected (401)", 1),
        other => fail(format!("unexpected HTTP {other}: {}", response.body_text()), 2),
    }
}

fn rpc(jar: &CookieJar, method: &str, args: Value) -> Result<Value, String> {
    let target = parse_url(&jar.url)?;
    let rpc_id = format!("req-cli-{}", nonce());
    let envelope = json!({
        "type": "client-request",
        "rpcId": rpc_id,
        "method": method,
        "payload": { "args": args },
    });
    let body = serde_json::to_string(&envelope).map_err(|cause| cause.to_string())?;
    let response = http::request(
        &target,
        "POST",
        &format!("/api/{method}"),
        Some(&jar.cookie),
        Some(&body),
    )?;
    if response.status == 401 {
        return Err("401 unauthorized; run `dsh-rust-cli auth` first".to_string());
    }
    if response.status != 200 {
        return Err(format!("HTTP {}: {}", response.status, response.body_text()));
    }
    let envelope = response.body_json()?;
    let result = envelope
        .get("result")
        .ok_or_else(|| "response envelope has no result".to_string())?;
    if result.get("ok").and_then(Value::as_bool) == Some(true) {
        return Ok(result.get("value").cloned().unwrap_or(Value::Null));
    }
    let error = result.get("error").cloned().unwrap_or(Value::Null);
    Err(format!(
        "{}: {}",
        error.get("code").and_then(Value::as_str).unwrap_or("unknown"),
        error
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("no message")
    ))
}

fn cmd_sessions(args: &[String]) -> i32 {
    let sub = positionals(args).first().cloned().unwrap_or_default();
    let jar = match require_jar(args) {
        Ok(jar) => jar,
        Err(message) => return fail(message, 3),
    };
    match sub.as_str() {
        "create" => {
            let mut request = Map::new();
            if let Some(cwd) = value(args, "--cwd") {
                request.insert("cwd".into(), json!(cwd));
            }
            match rpc(&jar, "session/create", json!({ "request": request })) {
                Ok(value) => {
                    if flag(args, "--json") {
                        println!("{}", serde_json::to_string(&value).unwrap_or_default());
                    } else {
                        println!(
                            "{}",
                            value
                                .get("sessionId")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                        );
                    }
                    0
                }
                Err(message) => fail(message, 2),
            }
        }
        "list" => match rpc(&jar, "session/list", json!({ "_request": {} })) {
            Ok(value) => {
                if flag(args, "--json") {
                    println!("{}", serde_json::to_string(&value).unwrap_or_default());
                } else {
                    let items = value
                        .get("items")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default();
                    for item in items {
                        let projections = &item["projections"]["values"];
                        println!(
                            "{}  running={} blank={} turns={}  {}",
                            item["sessionId"].as_str().unwrap_or("?"),
                            item["running"].as_bool().unwrap_or(false),
                            item["blank"].as_bool().unwrap_or(false),
                            projections["sessionStats"]["turns"].as_u64().unwrap_or(0),
                            item["cwd"].as_str().unwrap_or(""),
                        );
                    }
                }
                0
            }
            Err(message) => fail(message, 2),
        },
        other => fail(format!("unknown sessions subcommand `{other}`"), 3),
    }
}

fn cmd_raw(args: &[String]) -> i32 {
    let jar = match require_jar(args) {
        Ok(jar) => jar,
        Err(message) => return fail(message, 3),
    };
    let method = positionals(args).first().cloned().unwrap_or_default();
    if method.is_empty() {
        return fail("raw needs <ns>/<method>", 3);
    }
    let args_value = match value(args, "--args") {
        Some(raw) => match serde_json::from_str::<Value>(&raw) {
            Ok(value) => value,
            Err(cause) => return fail(format!("--args is not valid JSON: {cause}"), 3),
        },
        None => json!({}),
    };
    match rpc(&jar, &method, args_value) {
        Ok(value) => {
            println!("{}", serde_json::to_string(&value).unwrap_or_default());
            0
        }
        Err(message) => fail(message, 2),
    }
}

fn cmd_prompt(args: &[String]) -> i32 {
    let jar = match require_jar(args) {
        Ok(jar) => jar,
        Err(message) => return fail(message, 3),
    };
    let session_id = positionals(args).first().cloned().unwrap_or_default();
    let text = value(args, "--text").unwrap_or_default();
    if session_id.is_empty() || text.is_empty() {
        return fail("prompt needs <sessionId> and --text", 3);
    }
    let request_id = format!("req-cli-{}", nonce());
    let mut request = Map::new();
    request.insert("requestId".into(), json!(request_id));
    request.insert("sessionId".into(), json!(session_id));
    request.insert("mode".into(), json!("queue"));
    request.insert("content".into(), json!([{ "type": "text", "text": text }]));
    if let Some(time_zone) = value(args, "--client-tz") {
        request.insert("clientTimeZone".into(), json!(time_zone));
    }
    match rpc(&jar, "session/prompt", json!({ "request": request })) {
        Ok(value) => {
            println!(
                "accepted requestId={} {}",
                request_id,
                serde_json::to_string(&value).unwrap_or_default()
            );
            0
        }
        Err(message) => fail(message, 2),
    }
}

fn cmd_events(args: &[String]) -> i32 {
    let jar = match require_jar(args) {
        Ok(jar) => jar,
        Err(message) => return fail(message, 3),
    };
    let session_id = positionals(args).first().cloned().unwrap_or_default();
    if session_id.is_empty() {
        return fail("events needs <sessionId>", 3);
    }
    let mut request = Map::new();
    request.insert(
        "address".into(),
        json!({ "kind": "session", "sessionId": session_id }),
    );
    if let Some(before) = value(args, "--before").and_then(|raw| raw.parse::<u64>().ok()) {
        request.insert("beforeSeq".into(), json!(before));
    }
    if let Some(max) = value(args, "--max").and_then(|raw| raw.parse::<u64>().ok()) {
        request.insert("maxMessages".into(), json!(max));
    }
    match rpc(&jar, "session/events", json!({ "request": request })) {
        Ok(value) => {
            let records = value
                .get("records")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            for record in records {
                println!("{}", serde_json::to_string(&record["event"]).unwrap_or_default());
            }
            eprintln!(
                "events: {} record(s), cursor={}",
                value.get("records").and_then(Value::as_array).map(Vec::len).unwrap_or(0),
                value.get("cursor").and_then(Value::as_i64).unwrap_or(-1)
            );
            0
        }
        Err(message) => fail(message, 2),
    }
}

fn cmd_follow(args: &[String]) -> i32 {
    let jar = match require_jar(args) {
        Ok(jar) => jar,
        Err(message) => return fail(message, 3),
    };
    let session_id = positionals(args).first().cloned().unwrap_or_default();
    if session_id.is_empty() {
        return fail("follow needs <sessionId>", 3);
    }
    let max_events = value(args, "--max-events").and_then(|raw| raw.parse::<usize>().ok());
    let no_exit = flag(args, "--no-exit");

    let mut client = match ws::WsClient::connect(&jar.url, &jar.cookie) {
        Ok(client) => client,
        Err(message) => return fail(message, 1),
    };
    let open = json!({
        "type": "open",
        "streamId": "follow-1",
        "endpoint": "session/follow",
        "payload": { "args": { "request": {
            "address": { "kind": "session", "sessionId": session_id },
            "activate": true,
            "assistantStream": true,
        } } },
    });
    if let Err(message) = client.send_json(&open) {
        return fail(message, 1);
    }

    let mut printed = 0usize;
    let mut snapshot_count = 0usize;
    let mut live_count = 0usize;
    // Official clients get live text from `assistant-stream` frames; the CLI
    // prints the durable events, so these are counted (not printed).
    let mut stream_frames = 0usize;
    let mut done = false;
    let mut exit_code = 0;
    loop {
        match client.read_json(Duration::from_secs(120)) {
            Ok(None) => continue,
            Ok(Some(frame)) => {
                match frame.get("type").and_then(Value::as_str).unwrap_or_default() {
                    "item" => {
                        let value = &frame["value"];
                        match value.get("type").and_then(Value::as_str).unwrap_or_default() {
                            "snapshot" => {
                                if let Some(records) = value.get("records").and_then(Value::as_array) {
                                    for record in records {
                                        let event = &record["event"];
                                        print_event(event);
                                        printed += 1;
                                        snapshot_count += 1;
                                        if is_turn_end(event) {
                                            done = true;
                                        }
                                    }
                                }
                            }
                            "event" => {
                                let event = &value["event"];
                                print_event(event);
                                printed += 1;
                                live_count += 1;
                                if is_turn_end(event) {
                                    done = true;
                                }
                            }
                            "assistant-stream" => {
                                stream_frames += 1;
                            }
                            other => {
                                eprintln!("follow: unexpected frame {other}");
                            }
                        }
                    }
                    "error" => {
                        eprintln!(
                            "follow: stream error {}: {}",
                            frame["error"]["code"].as_str().unwrap_or("?"),
                            frame["error"]["message"].as_str().unwrap_or("")
                        );
                        exit_code = 2;
                        break;
                    }
                    "end" => break,
                    other => eprintln!("follow: ignoring mux frame {other}"),
                }
            }
            Err(message) => {
                eprintln!("follow: {message}");
                exit_code = 1;
                break;
            }
        }
        if let Some(max) = max_events {
            if printed >= max {
                break;
            }
        }
        if done && !no_exit {
            break;
        }
    }
    let _ = client.target();
    client.close();
    eprintln!(
        "follow: {printed} event(s) ({snapshot_count} from the snapshot, {live_count} live, {stream_frames} assistant-stream frame(s))"
    );
    exit_code
}

fn print_event(event: &Value) {
    println!("{}", serde_json::to_string(event).unwrap_or_default());
}

fn is_turn_end(event: &Value) -> bool {
    event.get("type").and_then(Value::as_str) == Some("turn/end")
}

fn nonce() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis())
        .unwrap_or(0)
}
