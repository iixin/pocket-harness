use std::env;

use agentd::config::Config;
use agentd::server;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    dotenvy::dotenv().ok();
    let config = Config::from_env();
    let token = env::var("AGENTD_TOKEN")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| uuid::Uuid::new_v4().simple().to_string());

    let listener = tokio::net::TcpListener::bind((config.host.as_str(), config.port)).await?;
    let address = listener.local_addr()?;
    println!(
        "agentd on http://{address}  [{}]",
        config.model
    );
    println!("open  http://{address}/auth?t={token}");
    server::run(config, token, listener).await
}
