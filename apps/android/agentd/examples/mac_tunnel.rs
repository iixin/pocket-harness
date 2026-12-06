use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine;
use hmac::{Hmac, KeyInit, Mac};
use sha2::{Digest, Sha256};

use agentd::config::{MachineConfig, MachineHost};
use agentd::ssh::{LocalForward, SshManager};
use agentd::store::Store;

fn b64url(data: &[u8]) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(data)
}

fn cookie(secret: &[u8], authority: &str) -> String {
    let name = format!("dsh-auth-{}", b64url(&Sha256::digest(authority.as_bytes())));
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64;
    let body = b64url(
        serde_json::json!({
            "version": 1,
            "authority": authority,
            "issuedAt": now,
            "expiresAt": now + 30 * 24 * 60 * 60 * 1000u64,
        })
        .to_string()
        .as_bytes(),
    );
    let mut mac = Hmac::<Sha256>::new_from_slice(secret).expect("hmac key");
    mac.update(body.as_bytes());
    format!("{name}=v1.{body}.{}", b64url(&mac.finalize().into_bytes()))
}

fn machine(name: &str, host: &str, user: &str) -> MachineConfig {
    MachineConfig {
        id: name.into(),
        name: name.into(),
        hosts: vec![MachineHost {
            label: "lan".into(),
            host: host.into(),
            port: 22,
        }],
        user: user.into(),
        key_ref: "phone_ed25519".into(),
        password_ref: String::new(),
        platform: String::new(),
        shell: String::new(),
        workspace: String::new(),
    }
}

async fn open(name: &str, host: &str, user: &str, data_dir: &str) -> (SshManager, LocalForward, u16) {
    let config = machine(name, host, user)
        .to_ssh_config(data_dir)
        .expect("load keyRef");
    let store = Arc::new(Store::open(data_dir).expect("store"));
    let ssh = SshManager::new(config, store);
    let remote = ssh.discover_dsh_port().await.expect("discover port");
    let forward = ssh.listen_local(remote).await.expect("listen local");
    (ssh, forward, remote)
}

async fn request(label: &str, local_port: u16, remote_port: u16, secret_b64: &str) {
    let secret = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(secret_b64.trim())
        .expect("base64url secret");
    let authority = format!("127.0.0.1:{local_port}");
    let response = reqwest::Client::new()
        .post(format!("http://{authority}/api/session/list"))
        .header("cookie", cookie(&secret, &authority))
        .json(&serde_json::json!({
            "type": "client-request",
            "rpcId": uuid::Uuid::new_v4().simple().to_string(),
            "method": "session/list",
            "payload": { "args": { "_request": {} } }
        }))
        .timeout(Duration::from_secs(20))
        .send()
        .await
        .expect("session/list");
    let status = response.status();
    let text = response.text().await.unwrap_or_default();
    let value: serde_json::Value = serde_json::from_str(&text).unwrap_or_default();
    let items = value
        .pointer("/result/value/items")
        .and_then(serde_json::Value::as_array)
        .map(Vec::len)
        .unwrap_or(0);
    println!("{label}: localPort={local_port} remotePort={remote_port} httpStatus={status} items={items}");
}

#[tokio::main]
async fn main() {
    let data_dir = std::env::var("MAC_DATA").unwrap_or_else(|_| "/work/testdata".into());
    let mac_host = std::env::var("MAC_HOST").unwrap_or_else(|_| "10.88.0.13".into());
    let mac_user = std::env::var("MAC_USER").unwrap_or_else(|_| "tal".into());
    let win_host = std::env::var("WIN_HOST").unwrap_or_else(|_| "10.88.0.11".into());
    let win_user = std::env::var("WIN_USER").unwrap_or_else(|_| "user".into());
    let mac_secret = std::env::var("DSH_SECRET_MAC").expect("DSH_SECRET_MAC");
    let win_secret = std::env::var("DSH_SECRET_WIN").expect("DSH_SECRET_WIN");
    let (_mac_ssh, mac_forward, mac_remote) = open("mac", &mac_host, &mac_user, &data_dir).await;
    let (_win_ssh, win_forward, win_remote) = open("win", &win_host, &win_user, &data_dir).await;
    println!(
        "localPorts: mac={} win={} distinct={}",
        mac_forward.local_port,
        win_forward.local_port,
        mac_forward.local_port != win_forward.local_port
    );
    request("mac", mac_forward.local_port, mac_remote, &mac_secret).await;
    request("win", win_forward.local_port, win_remote, &win_secret).await;
    drop(win_forward);
    println!("closed win tunnel");
    request("mac-after-win-close", mac_forward.local_port, mac_remote, &mac_secret).await;
    drop(mac_forward);
}
