package com.nearby.agent.rhost;

/**
 * JNI surface of the in-process DSH Rust Host.
 *
 * <p>{@code libdsh_host_android.so} is built from the {@code crates/} workspace
 * ({@code crates/android-jni}) and packaged in {@code jniLibs/arm64-v8a}. Every
 * method is a thin wrapper around the Rust exports; all policy (when to start,
 * pairing code, framing) lives in {@link RustHostManager}.
 *
 * <p>A {@code handle} of {@code 0} means "no running Host".
 */
public final class RustHost {
    static {
        System.loadLibrary("dsh_host_android");
    }

    private RustHost() {}

    /**
     * Starts the Host with its state under {@code stateDir} and its listener on
     * {@code bindAddr:port} (loopback only).
     *
     * @param pairToken 6-digit pairing code exchanged at {@code GET /?token=}
     * @param installDir root of the extracted official shell
     *     ({@link OfficialAssets#ensure}), or {@code ""} to fall back to the
     *     desktop install discovery (which normally finds nothing on Android)
     * @return a positive handle, or {@code 0} on failure
     */
    public static native long nativeStart(
            String stateDir, String bindAddr, int port, String pairToken, String installDir);

    /** Stops and frees one Host; unknown handles are ignored. */
    public static native void nativeStop(long handle);

    /**
     * JSON snapshot:
     * {@code {"listening":bool,"port":int,"sessions":int,"uptimeMs":long,"install":…}}.
     */
    public static native String nativeStatus(long handle);

    /**
     * Hands the app's DeepSeek API key to the Host. Held in memory only, never
     * logged; it takes effect on the next {@link #nativeStart}.
     *
     * <p>The endpoint and model are fixed inside the Host (DeepSeek official,
     * Anthropic protocol, {@code deepseek-flash}), matching the desktop client.
     * There is intentionally no Java API that can change them.
     */
    public static native void nativeSetModelKey(String key);

    /**
     * Hands the DashScope ASR key (Keystore-decrypted {@code asrApiKey}) to the
     * Host, so {@code /voice-stream/ws} can reach DashScope without the WebView
     * ever seeing the key. Held in memory only, never logged, never persisted.
     * Takes effect on the next {@link #nativeStart}.
     */
    public static native void nativeSetAsrKey(String key);

    /**
     * Optional DashScope ASR model override ({@code asrModel}); the Host falls
     * back to {@code qwen-audio-3.1-asr-flash-streaming} when empty.
     */
    public static native void nativeSetAsrModel(String model);

    /**
     * Hands the SSH machine list from the Keystore-encrypted settings
     * ({@code sshMachines}) to Rust, plus the two paths it needs to resolve
     * credentials without ever seeing them in a log:
     *
     * @param machinesJson JSON array; each machine carries {@code id}, {@code name},
     *     {@code user}, {@code keyRef}, {@code passwordRef}, {@code hosts},
     *     {@code current}
     * @param secretsDir app-private {@code filesDir/.secrets} (key + password files)
     * @param knownHostsPath TOFU host-key store (JSON), never contains secrets
     *
     * <p>Only paths and machine metadata cross JNI; private keys and passwords stay
     * in the app-private directory and are read by Rust on demand. Nothing here is
     * logged. Takes effect immediately for a running Host.
     */
    public static native void nativeSetSshMachines(
            String machinesJson, String secretsDir, String knownHostsPath);
}
