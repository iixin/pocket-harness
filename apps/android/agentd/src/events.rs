//! Signals from the agent loop to the Android shell.
//!
//! Desktop builds treat these as no-ops; the Android build forwards them to the
//! Java `AgentEvents` class so Kotlin can hold a wake lock and post "needs you"
//! notifications.

pub fn turn_active(active: bool) {
    #[cfg(target_os = "android")]
    crate::android::emit_turn_active(active);
    #[cfg(not(target_os = "android"))]
    let _ = active;
}

pub fn pending_requested(session: &str, id: &str, kind: &str, detail: &str, meta: &str) {
    #[cfg(target_os = "android")]
    crate::android::emit_pending(session, id, kind, detail, meta);
    #[cfg(not(target_os = "android"))]
    {
        let _ = (session, id, kind, detail, meta);
    }
}

pub fn pending_resolved(id: &str) {
    #[cfg(target_os = "android")]
    crate::android::emit_pending_resolved(id);
    #[cfg(not(target_os = "android"))]
    let _ = id;
}

pub fn task_finished(session_id: &str, task_id: &str, goal: &str, status: &str, result: &str) {
    #[cfg(target_os = "android")]
    crate::android::emit_task_finished(session_id, task_id, goal, status, result);
    #[cfg(not(target_os = "android"))]
    {
        let _ = (session_id, task_id, goal, status, result);
    }
}
