package com.nearby.agent.rhost;

import android.content.Context;
import android.util.Log;

import com.nearby.agent.SettingsStore;

import org.json.JSONArray;
import org.json.JSONObject;

import java.io.File;
import java.io.FileOutputStream;
import java.io.InputStream;
import java.io.OutputStream;
import java.net.HttpURLConnection;
import java.net.URL;
import java.nio.charset.StandardCharsets;

/**
 * Owns the optional in-process Rust Host ("rhost") inside the {@code :agent}
 * process.
 *
 * <p>It is off unless the {@code rhostEnabled} setting is true (see
 * {@link SettingsStore}); when on, {@link #startIfEnabled(Context)} starts the
 * Host on loopback, records the 6-digit pairing code, and runs one end-to-end
 * self-check with {@link HttpURLConnection} so logcat proves the HTTP surface is
 * really serving.
 *
 * <p>All log lines use the {@code [rhost]} prefix, matching the Rust side.
 */
public final class RustHostManager {
    private static final String TAG = "rhost";
    /** Loopback port the Host binds by default; overridable with {@code rhostPort}. */
    public static final int DEFAULT_PORT = 18080;

    private static final Object LOCK = new Object();
    private static long handle;
    /** Application context kept for the status ticker (started from :agent). */
    private static Context appContext;
    private static final android.os.Handler STATUS_HANDLER =
            new android.os.Handler(android.os.Looper.getMainLooper());
    /**
     * Mirrors {@code nativeStatus} into {@code rhost/status.json} while running,
     * so the settings page (main process) can show live listening/port/sessions
     * without needing a second JNI process.
     */
    private static final Runnable STATUS_TICK =
            new Runnable() {
                @Override
                public void run() {
                    long current;
                    synchronized (LOCK) {
                        current = handle;
                    }
                    if (current == 0) {
                        return;
                    }
                    try {
                        writeStatus(appContext, RustHost.nativeStatus(current));
                    } catch (Throwable error) {
                        Log.w(TAG, "[rhost] status tick failed: " + error);
                    }
                    STATUS_HANDLER.postDelayed(this, STATUS_TICK_MS);
                }
            };
    private static final long STATUS_TICK_MS = 5000;

    private RustHostManager() {}

    /**
     * Starts the Host when the setting is on. Idempotent: a second call while a
     * Host is running returns the existing handle.
     *
     * @return the handle, or {@code 0} when disabled or failed
     */
    public static long startIfEnabled(Context context) {
        synchronized (LOCK) {
            if (handle != 0) {
                return handle;
            }
            try {
                boolean enabled = SettingsStore.load(context).optBoolean("rhostEnabled", false);
                if (!enabled) {
                    Log.i(TAG, "[rhost] disabled (rhostEnabled=false)");
                    return 0;
                }
                File stateDir = new File(context.getFilesDir(), "rhost");
                //noinspection ResultOfMethodCallIgnored
                stateDir.mkdirs();
                // The Rust Host is the single writer of the 6-digit code
                // (`pair-code.json`) and of the inbound pairing record
                // (`pairing.json`, migrated from the Keystore blob once). The
                // old `SettingsStore.rhostCode` is only a migration seed for the
                // very first start after the update.
                String legacySeed = SettingsStore.load(context).optString("rhostCode", "").trim();
                int port = SettingsStore.load(context).optInt("rhostPort", DEFAULT_PORT);
                // The official shell ships inside the APK; copy it out once per
                // BUILD.json rev so Rust can read it as a plain directory.
                File install = OfficialAssets.ensure(context);
                String installDir = install == null ? "" : install.getAbsolutePath();
                // Phone-as-distributor: copy assets/dist to files/rhost/dist so
                // the Rust Host can serve /dist/manifest.json, /dist/install.md
                // and the Bearer-protected /dist/bundle.tgz. Missing payload is
                // not fatal; Rust then simply starts no dist listener.
                File dist = DistAssets.ensure(context);
                Log.i(TAG, "[rhost] dist payload "
                        + (dist == null ? "missing" : "ready at " + dist.getAbsolutePath()));
                // Real DeepSeek Flash: hand over the key the encrypted settings
                // already hold. Rust keeps it in memory only and never logs it.
                // The endpoint/model are fixed inside the Host (DeepSeek official,
                // Anthropic protocol, deepseek-flash) — there is deliberately no
                // JNI call that could switch them.
                String apiKey = SettingsStore.load(context).optString("apiKey", "");
                RustHost.nativeSetModelKey(apiKey);
                // Voice input: the same encrypted settings hold the DashScope
                // ASR key. It goes straight into Rust memory so the WebView's
                // official voice-stream plugin can stream audio without ever
                // seeing the key; nothing here logs or persists it.
                String asrKey = SettingsStore.load(context).optString("asrApiKey", "");
                String asrModel = SettingsStore.load(context).optString("asrModel", "");
                RustHost.nativeSetAsrKey(asrKey);
                RustHost.nativeSetAsrModel(asrModel);
                installSshMachines(context, stateDir, null);
                Log.i(TAG, "[rhost] voice-stream asr key "
                        + (asrKey.trim().isEmpty() ? "missing (voice input disabled)" : "installed (redacted)")
                        + " model=" + (asrModel.trim().isEmpty()
                                ? "qwen-audio-3.1-asr-flash-streaming" : asrModel.trim()));
                long started =
                        RustHost.nativeStart(
                                stateDir.getAbsolutePath(),
                                "127.0.0.1",
                                port,
                                legacySeed,
                                installDir);
                if (started == 0) {
                    Log.e(TAG, "[rhost] nativeStart returned 0 (state=" + stateDir
                            + " install=" + (installDir.isEmpty() ? "<none>" : installDir) + ")");
                    return 0;
                }
                handle = started;
                // Rust wrote the authoritative code to pair-code.json and its
                // pair-code.txt mirror before answering; read it back for the
                // log-safe self check (never printed).
                String pairCode = readPairCode(context);
                Log.i(TAG, "[rhost] listening 127.0.0.1:" + port
                        + " handle=" + started + " state=" + stateDir);
                Log.i(TAG, "[rhost] status " + RustHost.nativeStatus(started));
                writeStatus(context, RustHost.nativeStatus(started));
                appContext = context.getApplicationContext();
                STATUS_HANDLER.removeCallbacks(STATUS_TICK);
                STATUS_HANDLER.postDelayed(STATUS_TICK, STATUS_TICK_MS);
                if (pairCode.isEmpty()) {
                    Log.w(TAG, "[rhost] pair-code.json not readable after start");
                } else {
                    selfCheck(port, pairCode);
                }
                return handle;
            } catch (Throwable error) {
                Log.e(TAG, "[rhost] start failed", error);
                handle = 0;
                return 0;
            }
        }
    }

    /** Stops the Host if it is running; safe to call repeatedly. */
    public static void stop(Context context) {
        synchronized (LOCK) {
            if (handle == 0) {
                return;
            }
            long stopped = handle;
            handle = 0;
            STATUS_HANDLER.removeCallbacks(STATUS_TICK);
            try {
                RustHost.nativeStop(stopped);
                Log.i(TAG, "[rhost] stopped handle=" + stopped);
            } catch (Throwable error) {
                Log.e(TAG, "[rhost] stop failed", error);
            }
            writeStatus(context, "{\"listening\":false,\"port\":0,\"sessions\":0,\"uptimeMs\":0}");
        }
    }

    /** JSON status of the running Host, or a zeroed object. */
    public static String status() {
        synchronized (LOCK) {
            if (handle == 0) {
                return "{\"listening\":false,\"port\":0,\"sessions\":0,\"uptimeMs\":0}";
            }
            try {
                return RustHost.nativeStatus(handle);
            } catch (Throwable error) {
                Log.e(TAG, "[rhost] status failed", error);
                return "{\"listening\":false,\"port\":0,\"sessions\":0,\"uptimeMs\":0}";
            }
        }
    }

    /**
     * One GET /__host/health (no auth) and one GET /__host/stats after a
     * token→cookie exchange. Writes the outcomes to logcat under {@code [rhost]}.
     */
    private static void selfCheck(int port, String pairCode) {
        int health = -1;
        int stats = -1;
        try {
            health = httpStatus("http://127.0.0.1:" + port + "/__host/health", null);
            Log.i(TAG, "[rhost] selfcheck GET /__host/health -> " + health);
            String cookie = exchangeToken(port, pairCode);
            if (cookie == null) {
                Log.w(TAG, "[rhost] selfcheck token exchange failed");
            } else {
                String body = httpBody("http://127.0.0.1:" + port + "/__host/stats", cookie);
                stats = lastStatus;
                Log.i(TAG, "[rhost] selfcheck GET /__host/stats -> " + stats
                        + " " + truncate(body, 320));
            }
        } catch (Throwable error) {
            Log.e(TAG, "[rhost] selfcheck failed", error);
        }
        Log.i(TAG, "[rhost] selfcheck health=" + health + " stats=" + stats);
    }

    /** {@code GET /?token=} → Set-Cookie value (or null). */
    private static String exchangeToken(int port, String pairCode) {
        HttpURLConnection connection = null;
        try {
            URL url = new URL("http://127.0.0.1:" + port + "/?token=" + pairCode);
            connection = (HttpURLConnection) url.openConnection();
            connection.setInstanceFollowRedirects(false);
            connection.setConnectTimeout(4000);
            connection.setReadTimeout(4000);
            connection.setRequestMethod("GET");
            int code = connection.getResponseCode();
            Log.i(TAG, "[rhost] selfcheck GET /?token=… -> " + code);
            String setCookie = connection.getHeaderField("Set-Cookie");
            if (setCookie == null || setCookie.isEmpty()) {
                return null;
            }
            return setCookie.split(";", 2)[0].trim();
        } catch (Throwable error) {
            Log.w(TAG, "[rhost] selfcheck token exchange error: " + error);
            return null;
        } finally {
            if (connection != null) {
                connection.disconnect();
            }
        }
    }

    private static int lastStatus = -1;

    private static int httpStatus(String url, String cookie) {
        httpBody(url, cookie);
        return lastStatus;
    }

    private static String httpBody(String url, String cookie) {
        HttpURLConnection connection = null;
        try {
            connection = (HttpURLConnection) new URL(url).openConnection();
            connection.setConnectTimeout(4000);
            connection.setReadTimeout(4000);
            connection.setRequestMethod("GET");
            if (cookie != null) {
                connection.setRequestProperty("Cookie", cookie);
            }
            lastStatus = connection.getResponseCode();
            InputStream stream = lastStatus >= 400
                    ? connection.getErrorStream() : connection.getInputStream();
            if (stream == null) {
                return "";
            }
            try {
                byte[] bytes = readAll(stream);
                return new String(bytes, StandardCharsets.UTF_8);
            } finally {
                stream.close();
            }
        } catch (Throwable error) {
            lastStatus = -1;
            Log.w(TAG, "[rhost] selfcheck request failed: " + error);
            return "";
        } finally {
            if (connection != null) {
                connection.disconnect();
            }
        }
    }

    private static byte[] readAll(InputStream stream) throws java.io.IOException {
        java.io.ByteArrayOutputStream out = new java.io.ByteArrayOutputStream();
        byte[] buffer = new byte[4096];
        int read;
        while ((read = stream.read(buffer)) > 0) {
            out.write(buffer, 0, read);
        }
        return out.toByteArray();
    }

    private static String truncate(String text, int max) {
        if (text == null) {
            return "";
        }
        String flat = text.replace('\n', ' ').replace('\r', ' ').trim();
        return flat.length() <= max ? flat : flat.substring(0, max) + "…";
    }

    // ---- read-only surface for the UI process (MainActivity / settings) ----

    /** Whether the "本机 Host" switch is on (reads the encrypted settings). */
    public static boolean enabled(Context context) {
        try {
            return SettingsStore.load(context).optBoolean("rhostEnabled", false);
        } catch (Throwable error) {
            Log.w(TAG, "[rhost] cannot read rhostEnabled: " + error);
            return false;
        }
    }

    /** Configured loopback port (defaults to {@link #DEFAULT_PORT}). */
    public static int port(Context context) {
        try {
            int port = SettingsStore.load(context).optInt("rhostPort", DEFAULT_PORT);
            return port > 0 && port <= 65535 ? port : DEFAULT_PORT;
        } catch (Throwable error) {
            return DEFAULT_PORT;
        }
    }

    /**
     * The single 6-digit pairing code and its remaining lifetime, read from the
     * Rust-written {@code files/rhost/pair-code.json}. The UI process never
     * generates a code: only the {@code :agent} Host does.
     *
     * @return {@code {code, expiresIn}}; {@code code} is empty when the Host has
     *     not published one yet
     */
    public static JSONObject readPairCodeInfo(Context context) {
        JSONObject info = new JSONObject();
        File dir = new File(context.getFilesDir(), "rhost");
        File file = new File(dir, "pair-code.json");
        if (file.isFile()) {
            try (InputStream in = new java.io.FileInputStream(file)) {
                JSONObject document = new JSONObject(new String(readAll(in), StandardCharsets.UTF_8));
                String code = document.optString("code", "").trim();
                long expiresAt = document.optLong("expiresAt", 0);
                if (code.matches("\\d{6}")) {
                    long remaining = expiresAt <= 0
                            ? 0 : Math.max(0, (expiresAt - System.currentTimeMillis()) / 1000);
                    info.put("code", code);
                    info.put("expiresIn", remaining);
                    return info;
                }
            } catch (Throwable error) {
                Log.w(TAG, "[rhost] cannot read pair-code.json: " + error);
            }
        }
        // Compatibility mirror from an older Host (no expiry available).
        File text = new File(dir, "pair-code.txt");
        if (text.isFile()) {
            try (InputStream in = new java.io.FileInputStream(text)) {
                String code = new String(readAll(in), StandardCharsets.US_ASCII).trim();
                if (code.matches("\\d{6}")) {
                    info.put("code", code);
                    info.put("expiresIn", 0);
                    return info;
                }
            } catch (Throwable error) {
                Log.w(TAG, "[rhost] cannot read pair-code.txt: " + error);
            }
        }
        return info;
    }

    /** The 6-digit code currently in force, or {@code ""} when unavailable. */
    public static String readPairCode(Context context) {
        return readPairCodeInfo(context).optString("code", "");
    }


    /**
     * Last {@code nativeStatus} the Host process wrote, plus whether the listener
     * is reachable right now. Used by the settings page: JNI state lives in the
     * {@code :agent} process, so it is mirrored into {@code rhost/status.json}.
     */
    public static JSONObject statusSnapshot(Context context) {
        JSONObject snapshot = new JSONObject();
        File file = new File(new File(context.getFilesDir(), "rhost"), "status.json");
        if (file.isFile()) {
            try (InputStream in = new java.io.FileInputStream(file)) {
                snapshot = new JSONObject(new String(readAll(in), StandardCharsets.UTF_8));
            } catch (Throwable error) {
                Log.w(TAG, "[rhost] cannot read status.json: " + error);
            }
        }
        try {
            // The pairing record is durable even while the Host is stopped, so
            // the mirror's possibly-stale `paired` is replaced by the file count.
            int paired = pairedCount(context);
            if (paired >= 0) {
                snapshot.put("paired", paired);
            }
            snapshot.put("healthy", healthy(port(context), 800));
            snapshot.put("enabled", enabled(context));
        } catch (Throwable error) {
            // JSONObject.put with primitives never throws.
        }
        return snapshot;
    }

    /**
     * Number of desktops paired to this phone, read from the Rust Host's
     * authoritative {@code rhost/pairing.json}. Returns {@code -1} when the
     * document is missing/unreadable so callers can fall back.
     *
     * <p>The file is written only by the Rust Host (atomic replacement); this
     * process never writes it and only reads the device count, never the token.
     */
    public static int pairedCount(Context context) {
        File file = new File(new File(context.getFilesDir(), "rhost"), "pairing.json");
        if (!file.isFile()) {
            return -1;
        }
        try (InputStream in = new java.io.FileInputStream(file)) {
            JSONObject document =
                    new JSONObject(new String(readAll(in), StandardCharsets.UTF_8));
            JSONObject devices = document.optJSONObject("devices");
            return devices == null ? 0 : devices.length();
        } catch (Throwable error) {
            Log.w(TAG, "[rhost] cannot read pairing.json: " + error);
            return -1;
        }
    }

    /** One unauthenticated `GET /__host/health` probe. */
    public static boolean healthy(int port, int timeoutMs) {
        HttpURLConnection connection = null;
        try {
            connection = (HttpURLConnection) new URL(
                    "http://127.0.0.1:" + port + "/__host/health").openConnection();
            connection.setConnectTimeout(timeoutMs);
            connection.setReadTimeout(timeoutMs);
            return connection.getResponseCode() == 200;
        } catch (Throwable error) {
            return false;
        } finally {
            if (connection != null) {
                connection.disconnect();
            }
        }
    }

    /**
     * Hands the current SSH machine list to the running Rust Host. Called from
     * {@link com.nearby.agent.AgentService} when the settings page saves a
     * machine, so the {@code remote_*} tools see the change without a restart.
     *
     * @param machinesJson the list the settings page just saved, or {@code null}
     *     to re-read the encrypted settings in this process
     */
    public static void reloadSshMachines(Context context, String machinesJson) {
        try {
            File stateDir = new File(context.getFilesDir(), "rhost");
            //noinspection ResultOfMethodCallIgnored
            stateDir.mkdirs();
            installSshMachines(context, stateDir, machinesJson);
        } catch (Throwable error) {
            Log.w(TAG, "[rhost] ssh machines reload failed: " + error);
        }
    }

    /**
     * Passes machine metadata and the two app-private paths to Rust. Keys and
     * passwords stay in {@code .secrets}; only their references cross JNI. The
     * log line carries a count, never a host credential.
     */
    private static void installSshMachines(Context context, File stateDir, String machinesJson) {
        JSONArray machines;
        if (machinesJson != null && !machinesJson.trim().isEmpty()) {
            try {
                machines = new JSONArray(machinesJson);
            } catch (Throwable error) {
                Log.w(TAG, "[rhost] invalid sshMachines from settings page: " + error);
                machines = SettingsStore.load(context).optJSONArray("sshMachines");
            }
        } else {
            machines = SettingsStore.load(context).optJSONArray("sshMachines");
        }
        String json = machines == null ? "[]" : machines.toString();
        File secrets = new File(context.getFilesDir(), ".secrets");
        //noinspection ResultOfMethodCallIgnored
        secrets.mkdirs();
        File knownHosts = new File(stateDir, "ssh-known-hosts.json");
        RustHost.nativeSetSshMachines(json, secrets.getAbsolutePath(), knownHosts.getAbsolutePath());
        int count = machines == null ? 0 : machines.length();
        Log.i(TAG, "[rhost] ssh machines handed to rust: " + count + " (secrets redacted)");
    }

    private static void writeStatus(Context context, String json) {
        try {
            File dir = new File(context.getFilesDir(), "rhost");
            //noinspection ResultOfMethodCallIgnored
            dir.mkdirs();
            File file = new File(dir, "status.json");
            try (OutputStream out = new FileOutputStream(file, false)) {
                out.write(json.getBytes(StandardCharsets.UTF_8));
            }
        } catch (Throwable error) {
            Log.w(TAG, "[rhost] cannot write status.json: " + error);
        }
    }
}

