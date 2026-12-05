//! `dsh-rust-host`: serve the kernel over the DSH wire protocol.
//!
//! ```text
//! dsh-rust-host [--bind 127.0.0.1:14856] [--port 14856] [--cwd DIR]
//!               [--token TOKEN] [--mock] [--mock-delay-ms MS] [--max-steps N]
//!               [--shell-timeout-ms MS] [--state-dir DIR]
//!               [--agent-preset standard|minimal|none] [--system-prompt TEXT]
//!               [--approval-policy never|ask] [--context-budget-tokens N]
//! ```
//!
//! The model is DeepSeek when `DEEPSEEK_API_KEY` is present in the environment
//! (never a literal, never written anywhere), otherwise the deterministic mock.
//!
//! State (workspace registry, Session index, settings overlay and the per-Session
//! event log) is loaded at startup and written through on every change, so a
//! restart keeps the sidebar, the conversations and the settings.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use dsh_host::{HostServer, HostServerOptions, HostState, PairCodeStore, Store};
use dsh_kernel::{
    AnthropicConfig, AnthropicLlm, ApprovalPolicy, Kernel, KernelConfig, Llm, MockLlm, MockStep,
    MockToolCall, OpenAiCompatConfig, OpenAiCompatLlm, RestoreRecord,
};

fn env_present(name: &str) -> bool {
    std::env::var(name)
        .map(|value| !value.trim().is_empty())
        .unwrap_or(false)
}

fn flag(args: &[String], name: &str) -> bool {
    args.iter().any(|arg| arg == name)
}

fn value(args: &[String], name: &str) -> Option<String> {
    let index = args.iter().position(|arg| arg == name)?;
    args.get(index + 1).cloned()
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if flag(&args, "--help") || flag(&args, "-h") {
        println!(
            "dsh-rust-host [--bind ADDR] [--port PORT] [--cwd DIR] [--token TOKEN] \
             [--provider auto|anthropic|deepseek|dashscope|mock] [--model NAME] [--mock] [--mock-tools] \
             [--mock-delay-ms MS] [--max-steps N] [--shell-timeout-ms MS] [--state-dir DIR] \
             [--agent-preset standard|minimal|none] [--system-prompt TEXT] \
             [--approval-policy never|ask] [--context-budget-tokens N]\n\
             \
             provider=anthropic (default with DEEPSEEK_API_KEY): Anthropic Messages API at \
             https://api.deepseek.com/anthropic/v1/messages, model deepseek-flash. \
             provider=deepseek: OpenAI-compatible https://api.deepseek.com. \
             provider=dashscope: https://dashscope.aliyuncs.com/compatible-mode/v1, model qwen-plus. \
             Keys come from the environment only: ANTHROPIC_API_KEY / DEEPSEEK_API_KEY / DASHSCOPE_API_KEY.\n\
             \
             state: --state-dir (default %LOCALAPPDATA%/dsh-rust/state, /data in a container, \
             or DSH_RUST_STATE_DIR) holds workspaces.json, sessions.json, settings.json and \
             sessions/<id>.jsonl."
        );
        return;
    }

    let bind = if let Some(bind) = value(&args, "--bind") {
        bind
    } else if let Some(port) = value(&args, "--port") {
        format!("127.0.0.1:{port}")
    } else {
        "127.0.0.1:0".to_string()
    };
    let cwd = value(&args, "--cwd")
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
    let cwd = cwd.canonicalize().unwrap_or(cwd);

    // Mock pacing: tests and the headless-UI acceptance need a model that
    // streams slowly enough to observe mid-turn state.
    let mock_delay = value(&args, "--mock-delay-ms")
        .and_then(|raw| raw.parse::<u64>().ok())
        .map(Duration::from_millis)
        .unwrap_or_default();

    let llm: Arc<dyn Llm> = if flag(&args, "--mock-tools") {
        eprintln!("[host] model: mock with a scripted tool loop (--mock-tools)");
        Arc::new(MockLlm::scripted(vec![
            MockStep::Tools(vec![MockToolCall {
                name: "fs_write".into(),
                arguments: serde_json::json!({
                    "path": "notes/demo.txt",
                    "content": "written by the dsh-rust tool runtime\n"
                }),
            }]),
            MockStep::Tools(vec![MockToolCall {
                name: "fs_read".into(),
                arguments: serde_json::json!({ "path": "notes/demo.txt" }),
            }]),
            MockStep::Tools(vec![MockToolCall {
                name: "shell".into(),
                arguments: serde_json::json!({ "command": "echo shell-tool-ok" }),
            }]),
            MockStep::Reply("tool loop done".into()),
        ])
        .with_delay(mock_delay))
    } else if flag(&args, "--mock") || value(&args, "--provider").as_deref() == Some("mock") {
        eprintln!("[host] model: mock (--mock)");
        Arc::new(MockLlm::echo().with_delay(mock_delay))
    } else {
        let model_override = value(&args, "--model");
        let requested = value(&args, "--provider").unwrap_or_else(|| "auto".to_string());
        let resolved = if requested == "auto" {
            if env_present("ANTHROPIC_API_KEY") || env_present("DEEPSEEK_API_KEY") {
                // DSH desktop/mobile conversation path: DeepSeek Flash through the
                // Anthropic-compatible endpoint.
                "anthropic"
            } else if env_present("DASHSCOPE_API_KEY") {
                "dashscope"
            } else {
                "mock"
            }
        } else {
            requested.as_str()
        };
        match resolved {
            "anthropic" => {
                let built = if env_present("ANTHROPIC_API_KEY") {
                    AnthropicLlm::from_env_with_model(model_override.clone())
                } else {
                    AnthropicLlm::from_env_named(
                        "DEEPSEEK_API_KEY",
                        AnthropicConfig::deepseek(model_override.clone()),
                    )
                };
                match built {
                    Ok(llm) => {
                        eprintln!(
                            "[host] model: provider={} model={} base={} (Anthropic Messages API, anthropic-version {})",
                            llm.provider(),
                            llm.model(),
                            llm.base_url(),
                            dsh_kernel::ANTHROPIC_VERSION
                        );
                        Arc::new(llm)
                    }
                    Err(error) => {
                        eprintln!("[host] Anthropic endpoint unavailable ({error}); using the deterministic mock model");
                        Arc::new(MockLlm::echo().with_delay(mock_delay))
                    }
                }
            }
            "deepseek" => match OpenAiCompatLlm::from_env_with_model(model_override.clone()) {
                Ok(llm) => {
                    eprintln!(
                        "[host] model: provider={} model={} base={} (OpenAI-compatible, DEEPSEEK_API_KEY from the environment)",
                        llm.provider(),
                        llm.model(),
                        llm.base_url()
                    );
                    Arc::new(llm)
                }
                Err(error) => {
                    eprintln!("[host] DeepSeek unavailable ({error}); using the deterministic mock model");
                    Arc::new(MockLlm::echo().with_delay(mock_delay))
                }
            },
            "dashscope" => match OpenAiCompatLlm::from_env_named(
                "DASHSCOPE_API_KEY",
                OpenAiCompatConfig::dashscope(model_override.clone()),
            ) {
                Ok(llm) => {
                    eprintln!(
                        "[host] model: provider={} model={} base={} (DASHSCOPE_API_KEY from the environment)",
                        llm.provider(),
                        llm.model(),
                        llm.base_url()
                    );
                    Arc::new(llm)
                }
                Err(error) => {
                    eprintln!("[host] DashScope unavailable ({error}); using the deterministic mock model");
                    Arc::new(MockLlm::echo().with_delay(mock_delay))
                }
            },
            "mock" => {
                eprintln!(
                    "[host] no DASHSCOPE_API_KEY / DEEPSEEK_API_KEY in the environment; using the deterministic mock model"
                );
                Arc::new(MockLlm::echo().with_delay(mock_delay))
            }
            other => {
                eprintln!(
                    "[host] unknown --provider {other} (expected auto|anthropic|deepseek|dashscope|mock)"
                );
                std::process::exit(2);
            }
        }
    };

    let mut config = KernelConfig::new(&cwd);
    if let Some(steps) = value(&args, "--max-steps").and_then(|raw| raw.parse().ok()) {
        config.max_steps = steps;
    }
    if let Some(ms) = value(&args, "--shell-timeout-ms").and_then(|raw| raw.parse().ok()) {
        config.shell_timeout = Duration::from_millis(ms);
    }
    if let Some(agent_preset) = value(&args, "--agent-preset") {
        config.agent_preset = agent_preset;
    }
    if let Some(prompt) = value(&args, "--system-prompt") {
        config.system_prompt = Some(prompt);
    }
    if let Some(raw) = value(&args, "--approval-policy") {
        match ApprovalPolicy::parse(&raw) {
            Some(policy) => config.approval_policy = policy,
            None => {
                eprintln!("[host] unknown --approval-policy {raw} (expected never|ask)");
                std::process::exit(2);
            }
        }
    }
    if let Some(budget) = value(&args, "--context-budget-tokens").and_then(|raw| raw.parse().ok()) {
        config.context_budget_tokens = budget;
    }

    // Durable state: open the state directory first, then restore Sessions into
    // a journal-backed kernel. `--state-dir` wins over the default; a failure to
    // open it degrades to an in-memory Host with a loud log line.
    let state_dir = value(&args, "--state-dir")
        .map(PathBuf::from)
        .unwrap_or_else(dsh_host::store::default_state_dir);
    let store: Option<Arc<Store>> = match Store::open(&state_dir) {
        Ok(store) => Some(Arc::new(store)),
        Err(cause) => {
            eprintln!(
                "[host] cannot open state dir {} ({cause}); continuing in memory (restart will lose state)",
                state_dir.display()
            );
            None
        }
    };
    let journal = store
        .as_ref()
        .map(|store| Arc::clone(store) as Arc<dyn dsh_kernel::Journal>);
    let kernel = match Kernel::with_journal(llm, config, journal) {
        Ok(kernel) => Arc::new(kernel),
        Err(cause) => {
            eprintln!("[host] cannot initialise the kernel workspace {}: {cause}", cwd.display());
            std::process::exit(1);
        }
    };

    let mut restored = 0usize;
    let mut skipped_events = 0usize;
    let (registry, settings, mut stored_sessions) = match &store {
        Some(store) => {
            let registry = store.load_registry();
            let settings = store.load_settings();
            let sessions = store.load_sessions();
            (registry, settings, sessions)
        }
        None => (None, None, Vec::new()),
    };
    let mut restored_metas = Vec::with_capacity(stored_sessions.len());
    for persisted in stored_sessions.drain(..) {
        skipped_events += persisted.skipped_events;
        let meta = persisted.meta;
        restored_metas.push(meta.clone());
        let session_cwd = PathBuf::from(&meta.cwd);
        let session_cwd = if session_cwd.as_os_str().is_empty() {
            cwd.clone()
        } else {
            session_cwd
        };
        kernel.restore(RestoreRecord {
            session_id: meta.session_id,
            cwd: session_cwd,
            agent_preset: meta.agent_preset,
            workspace_id: meta.workspace_id,
            title: meta.title,
            created_at: meta.created_at,
            updated_at: meta.updated_at,
            last_prompt_at: meta.last_prompt_at,
            blank: meta.blank,
            events: persisted.events,
        });
        restored += 1;
    }

    let state = match store {
        Some(store) => HostState::restore(
            dsh_host::home_dir(),
            store,
            registry,
            settings,
            restored_metas,
        ),
        None => HostState::new(dsh_host::home_dir()),
    };

    // The official Web shell: module table from the checked-in asset, bundles and
    // `dist/` read live out of the installed app.asar (`DSH_ASAR`, or the usual
    // install locations), and the local HMR channel.
    let modules = Arc::new(dsh_host::ModuleRegistry::from_install());
    let snapshot = modules.snapshot();
    eprintln!(
        "[host] web shell: revision={} modules={} (asar={} embedded={} missing={}) dist={}",
        snapshot
            .get("bootRev")
            .and_then(|value| value.as_str())
            .unwrap_or("?"),
        snapshot.get("modules").and_then(|value| value.as_u64()).unwrap_or(0),
        snapshot.get("asar").and_then(|value| value.as_u64()).unwrap_or(0),
        snapshot
            .get("fixtureBundles")
            .and_then(|value| value.as_u64())
            .unwrap_or(0),
        snapshot.get("missing").and_then(|value| value.as_u64()).unwrap_or(0),
        snapshot
            .get("dist")
            .and_then(|value| value.as_str())
            .unwrap_or("unavailable"),
    );
    if !modules.dist_available() {
        eprintln!(
            "[host] official Web shell not found (set DSH_ASAR to <install>/resources/app.asar); \
             GET / will serve the placeholder page"
        );
    }
    let context = Arc::new(dsh_host::HostContext::with_state(kernel, modules, state));
    context.start_watchers();
    let registry = context.state.registry_value();
    let workspace_title = registry
        .get("items")
        .and_then(|items| items.as_array())
        .and_then(|items| items.first())
        .and_then(|item| item.get("title"))
        .and_then(|title| title.as_str())
        .unwrap_or("none");
    eprintln!(
        "[host] workspace: {workspace_title} ({})",
        cwd.display()
    );
    match context.state.store() {
        Some(store) => eprintln!(
            "[host] state: {} (restored sessions={restored}, skipped event lines={skipped_events}, settings namespaces={})",
            store.root().display(),
            context.state.settings_describe()["namespaces"]
                .as_array()
                .map(Vec::len)
                .unwrap_or(0),
        ),
        None => eprintln!("[host] state: in memory only (restart will lose workspaces/sessions/settings)"),
    }

    let server = match HostServer::start(HostServerOptions {
        bind,
        // Desktop CLI keeps its per-process launch token semantics: no TTL, no
        // file, exactly the `--token` value (or a generated code).
        pair_code: Arc::new(PairCodeStore::fixed(value(&args, "--token").as_deref())),
        context,
    }) {
        Ok(server) => server,
        Err(cause) => {
            eprintln!("[host] cannot listen: {cause}");
            std::process::exit(1);
        }
    };

    println!("dsh-rust host listening on {}", server.base_url());
    println!("dsh web: {}", server.token_url());
    use std::io::Write;
    let _ = std::io::stdout().flush();
    server.wait();
}
