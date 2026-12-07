//! Manual smoke test for the remote-* tools (not shipped in the app).
//!
//! ```text
//! cargo run --example remote_smoke -- /config/machines.json /config
//! ```
//!
//! The machines JSON is read from a file so no shell quoting is involved.

use std::sync::{Arc, RwLock};

use dsh_kernel::remote::{RemoteConfig, RemoteTools};
use serde_json::json;

fn main() {
    let mut args = std::env::args().skip(1);
    let config_path = args.next().expect("machines JSON path argument");
    let secrets = args.next().expect("secrets dir argument");
    let machines = std::fs::read_to_string(&config_path).expect("read machines JSON");
    let config = RemoteConfig::from_settings(&machines, &secrets, "/tmp/dsh-remote-smoke-known.json");
    let tools = RemoteTools::attach(Arc::new(RwLock::new(config)));
    let steps = [
        ("remote_machines", json!({})),
        ("remote_exec", json!({"command": "uname -a; id"})),
        ("remote_list", json!({"path": "/"})),
        (
            "remote_write",
            json!({"path": "/tmp/dsh-remote-smoke.txt", "content": "hello from dsh remote_write\n"}),
        ),
        ("remote_read", json!({"path": "/tmp/dsh-remote-smoke.txt"})),
    ];
    for (name, arguments) in steps {
        let outcome = tools.execute(name, &arguments);
        println!("===== {name} (error={}) =====", outcome.is_error);
        println!("{}", outcome.text);
    }
}
