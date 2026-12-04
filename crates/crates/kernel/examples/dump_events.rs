//! Dump the kernel's event log as JSONL for the shape-comparison script.
//!
//! ```text
//! cargo run --example dump_events -- --mode echo  --out tools/out/rust-echo.jsonl
//! cargo run --example dump_events -- --mode tools --out tools/out/rust-tools.jsonl
//! ```
//!
//! Nothing here talks to the network: the echo mode uses [`MockLlm::echo`],
//! whose reply string is identical to the JS reference's `localReply`, so the
//! comparison can diff message text and not just field shapes.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use dsh_kernel::{
    CreateRequest, Kernel, KernelConfig, Llm, MockLlm, MockStep, MockToolCall,
};
use serde_json::{json, Value};

fn arg_value(args: &[String], flag: &str) -> Option<String> {
    let index = args.iter().position(|arg| arg == flag)?;
    args.get(index + 1).cloned()
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mode = arg_value(&args, "--mode").unwrap_or_else(|| "echo".to_string());
    let prompt = arg_value(&args, "--prompt").unwrap_or_else(|| "compare-shapes: hello".to_string());
    let out = arg_value(&args, "--out");

    let workspace = std::env::temp_dir().join(format!(
        "dsh-kernel-dump-{}-{}",
        std::process::id(),
        mode
    ));
    let _ = std::fs::remove_dir_all(&workspace);
    std::fs::create_dir_all(&workspace).expect("create workspace");

    let llm: Arc<dyn Llm> = match mode.as_str() {
        "tools" => Arc::new(MockLlm::scripted(vec![
            MockStep::Tools(vec![MockToolCall {
                name: "fs_write".into(),
                arguments: json!({ "path": "demo.txt", "content": "hello from tools\n" }),
            }]),
            MockStep::Tools(vec![MockToolCall {
                name: "fs_read".into(),
                arguments: json!({ "path": "demo.txt" }),
            }]),
            MockStep::Tools(vec![MockToolCall {
                name: "shell".into(),
                arguments: json!({ "command": "echo shell-ok" }),
            }]),
            MockStep::Reply("tool loop done".into()),
        ])),
        _ => Arc::new(MockLlm::echo()),
    };

    let kernel = Kernel::new(llm, {
        let mut config = KernelConfig::new(&workspace);
        config.shell_timeout = Duration::from_secs(5);
        config
    })
    .expect("kernel");

    let created = kernel.create(CreateRequest::default());
    let session = kernel.require(&created.session_id).expect("session");
    session.prompt(
        Some("req-compare".to_string()),
        &json!([{ "type": "text", "text": prompt }]),
        Some("UTC".to_string()),
    );
    if !session.wait_idle(Duration::from_secs(20)) {
        eprintln!("dump_events: turn did not settle");
        std::process::exit(1);
    }

    let events: Vec<Value> = session
        .events()
        .iter()
        .map(|event| serde_json::to_value(event).expect("serialize event"))
        .collect();
    let lines: Vec<String> = events
        .iter()
        .map(|event| serde_json::to_string(event).expect("serialize line"))
        .collect();
    let body = lines.join("\n") + "\n";

    match out {
        Some(path) => {
            let path = PathBuf::from(path);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).ok();
            }
            std::fs::write(&path, &body).expect("write jsonl");
            // Sidecar for the snapshot / projection / summary shape comparison.
            let meta = json!({
                "sessionId": session.id,
                "mode": mode,
                "prompt": prompt,
                "eventCount": events.len(),
                "header": session.header(),
                "projectionValues": session.projection_values(),
                "summary": session.summary(),
                "snapshot": session.snapshot().to_wire(),
            });
            let meta_path = path.with_extension("meta.json");
            std::fs::write(
                &meta_path,
                serde_json::to_string_pretty(&meta).expect("serialize meta") + "\n",
            )
            .expect("write meta");
            eprintln!(
                "dump_events: mode={mode} events={} workspace={} out={} meta={}",
                events.len(),
                workspace.display(),
                path.display(),
                meta_path.display()
            );
        }
        None => {
            print!("{body}");
            eprintln!("dump_events: mode={mode} events={}", events.len());
        }
    }
}
