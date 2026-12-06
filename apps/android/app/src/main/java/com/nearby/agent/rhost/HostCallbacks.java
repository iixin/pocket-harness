package com.nearby.agent.rhost;

/**
 * Static sink called from the Rust Host (JNI) for lifecycle signals.
 *
 * <p>The Host runs on Rust threads inside the {@code :agent} process. When the
 * kernel appends {@code turn/start} it calls {@link #onTurnActive(boolean)} with
 * {@code true}; when the last running turn ends ({@code turn/end}) it calls it
 * again with {@code false}. The process-side listener ({@link
 * com.nearby.agent.AgentService}) turns that edge into a {@code
 * PARTIAL_WAKE_LOCK}, so a screen-off turn is not suspended by the system.
 *
 * <p>Methods must stay {@code public static} with exactly the signatures used by
 * {@code crates/crates/android-jni} ({@code onTurnActive(Z)V}).
 */
public final class HostCallbacks {
    public interface Listener {
        void onTurnActive(boolean active);
    }

    private static volatile Listener listener;

    private HostCallbacks() {}

    public static void setListener(Listener value) {
        listener = value;
    }

    public static void onTurnActive(boolean active) {
        Listener current = listener;
        if (current != null) {
            current.onTurnActive(active);
        }
    }
}
