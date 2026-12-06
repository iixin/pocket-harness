#![recursion_limit = "512"]

pub mod agent;
pub mod config;
pub mod context;
pub mod control_policy;
pub mod error;
pub mod events;
pub mod llm;
pub mod paircode;
pub mod pairing_store;
pub mod remote;
pub mod server;
pub mod session;
pub mod ssh;
pub mod store;
pub mod tools;

#[cfg(target_os = "android")]
mod android;
