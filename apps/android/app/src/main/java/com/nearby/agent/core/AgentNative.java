package com.nearby.agent.core;

/**
 * JNI bridge into the Rust agentd runtime (`libagentd.so`).
 *
 * <p>The library binds an ephemeral loopback port, serves the embedded UI and
 * API, and returns the port to Kotlin. Kotlin keeps ownership of the process,
 * the API key, and the one-time auth token.
 */
public final class AgentNative {
    static {
        System.loadLibrary("agentd");
    }

    private AgentNative() {}

    /**
     * Starts the runtime on a background thread.
     *
     * @return the bound loopback port, or a negative error code.
     */
    public static native int start(
            String webDir, String dataDir, String token, String configJson);

    /** Human readable reason for the last failed {@link #start}. */
    public static native String lastError();
}
