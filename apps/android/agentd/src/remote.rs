//! Remote task execution over SSH.
//!
//! Nothing is installed on the host: the phone runs a command that already
//! exists there (Codex / Claude Code / any CLI) inside the remote workspace and
//! records its output as the task result. The runner lives in the `:agent`
//! process, so a task keeps running while the UI process is gone.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::json;
use tokio_util::sync::CancellationToken;

use crate::config::Config;
use crate::session::Hub;
use crate::ssh::SshManager;
use crate::store::Task;

pub struct RemoteManager {
    ssh: Arc<SshManager>,
    config: Config,
    runs: Arc<Mutex<HashMap<String, CancellationToken>>>,
}

impl RemoteManager {
    pub fn new(ssh: Arc<SshManager>, config: Config) -> Self {
        Self {
            ssh,
            config,
            runs: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub fn has_session(&self, local_id: &str) -> bool {
        self.runs.lock().unwrap().contains_key(local_id)
    }

    /// A remote task is one command; follow-up prompts are not supported.
    pub fn send_prompt(&self, _local_id: &str, _text: &str, _rpc_id: &str) -> bool {
        false
    }

    pub fn cancel_session(&self, local_id: &str) -> bool {
        match self.runs.lock().unwrap().get(local_id) {
            Some(token) => {
                token.cancel();
                true
            }
            None => false,
        }
    }

    pub async fn dispatch(
        &self,
        hub: Arc<Hub>,
        task: Task,
        _images: Vec<String>,
    ) -> Result<String, String> {
        if self.config.remote_command.trim().is_empty() {
            return Err("远程命令未配置：填一个模板，例如 `codex exec {prompt}`".into());
        }
        let command = build_command(&self.config, &compose_prompt(&hub, &task));
        let title: String = task.goal.replace('\n', " ").chars().take(24).collect();
        let session = hub.create(if title.is_empty() { "远程任务".into() } else { title });
        session.set_task_id(&task.id);
        hub.store.update_task_running(&task.id, &session.id);
        session.publish(
            "task/status",
            json!({
                "taskId": task.id,
                "status": "running",
                "sessionId": session.id,
                "goal": task.goal,
                "executor": "remote",
            }),
        );

        let token = CancellationToken::new();
        self.runs
            .lock()
            .unwrap()
            .insert(session.id.clone(), token.clone());

        let session_id = session.id.clone();

        let ssh = self.ssh.clone();
        let runs = self.runs.clone();
        let timeout = Duration::from_secs(self.config.remote_timeout_secs.max(30));
        let local_id = session.id.clone();
        tokio::spawn(async move {
            session.publish("turn/start", json!({}));
            let result = tokio::select! {
                _ = token.cancelled() => Err("cancelled".to_string()),
                result = ssh.exec(&command, timeout) => result,
            };
            match result {
                Ok(output) => {
                    let text = output.combined();
                    if output.ok() {
                        if !text.trim().is_empty() {
                            session.publish(
                                "assistant/message",
                                json!({ "messageId": format!("remote-{local_id}"), "text": &text }),
                            );
                        }
                        session.publish("turn/end", json!({ "reason": "end_turn" }));
                        session.finish_task("end_turn");
                    } else {
                        let code = output
                            .exit_status
                            .map(|value| value.to_string())
                            .unwrap_or_else(|| "?".into());
                        let detail = if text.trim().is_empty() {
                            format!("远程命令退出码 {code}")
                        } else {
                            format!("远程命令退出码 {code}\n{text}")
                        };
                        session.publish(
                            "assistant/message",
                            json!({ "messageId": format!("remote-{local_id}"), "text": &detail }),
                        );
                        session.publish("host/agent-error", json!({ "message": &detail }));
                        session.publish("turn/end", json!({ "reason": "error" }));
                        session.finish_task("error");
                    }
                }
                Err(error) => {
                    let reason = if token.is_cancelled() { "cancelled" } else { "error" };
                    session.publish("host/agent-error", json!({ "message": &error }));
                    session.publish("turn/end", json!({ "reason": reason }));
                    session.finish_task(reason);
                }
            }
            session.publish("session/status", json!({ "running": false }));
            runs.lock().unwrap().remove(&local_id);
        });
        Ok(session_id)
    }
}

fn compose_prompt(hub: &Hub, task: &Task) -> String {
    let mut text = task.goal.clone();
    let mut materials = String::new();
    for capture_id in &task.capture_ids {
        if let Some(capture) = hub.store.capture(capture_id) {
            materials.push_str(&format!(
                "\n\n---\n[{} · {}] {}",
                capture.kind, capture.source, capture.text
            ));
        }
    }
    if !materials.is_empty() {
        text.push_str("\n\n捕获的材料：");
        text.push_str(&materials);
    }
    text
}

/// `remote_command` is a shell template; `{prompt}` is replaced with a
/// shell-escaped prompt. Without a placeholder the prompt is appended.
/// A configured workspace is entered with a POSIX `cd`; leave it empty when the
/// target uses another shell (e.g. Windows) and put the `cd` in the template.
fn build_command(config: &Config, prompt: &str) -> String {
    let escaped = shell_escape(prompt);
    let command = if config.remote_command.contains("{prompt}") {
        config.remote_command.replace("{prompt}", &escaped)
    } else {
        format!("{} {}", config.remote_command.trim(), escaped)
    };
    if config.remote_workspace.trim().is_empty() {
        command
    } else {
        let workspace = shell_escape(config.remote_workspace.trim());
        format!("mkdir -p {workspace} && cd {workspace} && {command}")
    }
}

fn shell_escape(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}
