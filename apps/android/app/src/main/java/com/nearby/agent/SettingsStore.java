package com.nearby.agent;

import android.content.Context;
import android.content.SharedPreferences;
import android.security.keystore.KeyGenParameterSpec;
import android.security.keystore.KeyProperties;
import android.util.Base64;
import android.util.Log;

import org.json.JSONArray;
import org.json.JSONObject;

import java.nio.charset.StandardCharsets;
import java.security.KeyStore;
import java.security.SecureRandom;

import javax.crypto.Cipher;
import javax.crypto.KeyGenerator;
import javax.crypto.SecretKey;
import javax.crypto.spec.GCMParameterSpec;

/**
 * Persists the agent configuration in an AES-GCM blob whose key lives in the
 * Android Keystore. `adb shell run-as` only ever finds ciphertext.
 *
 * <p>Pairing lives in its own encrypted blob ({@value #PAIR_PREFS}) because
 * {@code :agent} is its only writer: {@code SharedPreferences} caches the whole
 * map per process, so mixing pairing writes into the settings blob would let a
 * stale main-process save resurrect a rotated pairing token.
 */
public final class SettingsStore {
    /**
     * The App has exactly one model configuration, shared with the desktop
     * client: DeepSeek official, Anthropic protocol, {@code deepseek-flash}.
     * These values are fixed — the settings page shows them read-only and the
     * Host ignores anything else. Do not add a DashScope/OpenAI fallback.
     */
    public static final String FIXED_PROVIDER = "deepseek";
    public static final String FIXED_BASE_URL = "https://api.deepseek.com/anthropic";
    public static final String FIXED_MODEL = "deepseek-flash";
    public static final String FIXED_PROTOCOL = "anthropic";

    /** Kept for the legacy {@code agentd} path; both are the same fixed values. */
    public static final String DEFAULT_BASE_URL = FIXED_BASE_URL;
    public static final String DEFAULT_MODEL = FIXED_MODEL;

    private static final String TAG = "SettingsStore";
    private static final String PREFS = "agent-settings";
    private static final String KEY_BLOB = "config";
    private static final String KEY_CONFIGURED = "configured";
    /** Pairing state: written only by the {@code :agent} process. */
    private static final String PAIR_PREFS = "agent-pairing";
    private static final String KEY_PAIR_BLOB = "pairing";
    private static final String KEYSTORE = "AndroidKeyStore";
    private static final String ALIAS = "nearby-agent-config";
    private static final int GCM_TAG_BITS = 128;
    private static final SecureRandom RANDOM = new SecureRandom();

    private SettingsStore() {}

    public static synchronized JSONObject load(Context context) {
        JSONObject config = defaults();
        String blob = prefs(context).getString(KEY_BLOB, "");
        if (blob == null || blob.isEmpty()) {
            return config;
        }
        try {
            JSONObject stored = new JSONObject(decrypt(blob));
            config.put("apiKey", stored.optString("apiKey", ""));
            // One configuration only: any legacy stored endpoint/model is
            // replaced here, so an old DashScope value can never be used again.
            config.put("baseUrl", FIXED_BASE_URL);
            config.put("model", FIXED_MODEL);
            config.put("protocol", FIXED_PROTOCOL);
            config.put("sshWorkspace", stored.optString("sshWorkspace", ""));
            config.put("remoteCommand", stored.optString("remoteCommand", ""));
            config.put("remoteTimeoutSecs", stored.optInt("remoteTimeoutSecs", 3600));
            config.put("asrApiKey", stored.optString("asrApiKey", ""));
            config.put(
                    "asrModel",
                    stored.optString("asrModel", "qwen-audio-3.1-asr-flash-streaming"));
            config.put("meshEnabled", stored.optBoolean("meshEnabled", false));
            config.put("deviceId", stored.optString("deviceId", ""));
            // In-process Rust Host (dsh-rust) port of the agent runtime.
            config.put("rhostEnabled", stored.optBoolean("rhostEnabled", false));
            config.put("rhostPort", stored.optInt("rhostPort", 18080));
            config.put("rhostCode", stored.optString("rhostCode", ""));
            config.put("sshMachines", stored.optJSONArray("sshMachines") == null ? new org.json.JSONArray() : stored.optJSONArray("sshMachines"));
        } catch (Exception error) {
            Log.w(TAG, "cannot decrypt agent settings, falling back to defaults", error);
        }
        return config;
    }

    public static synchronized void save(
            Context context, String apiKey, String baseUrl, String model) {
        JSONObject config = load(context);
        try {
            config.put("apiKey", apiKey == null ? "" : apiKey.trim());
            // Fixed endpoint/model: arguments are accepted for old call sites but
            // cannot change the configuration.
            config.put("baseUrl", FIXED_BASE_URL);
            config.put("model", FIXED_MODEL);
            config.put("protocol", FIXED_PROTOCOL);
        } catch (Exception error) {
            throw new IllegalStateException("保存设置失败：" + error.getMessage(), error);
        }
        save(context, config);
    }

    /** Saves a full config object (API + SSH), preserving defaults for gaps. */
    public static synchronized void save(Context context, JSONObject incoming) {
        // Merge over the current config: an imported file that only carries SSH
        // fields must not wipe the API key.
        JSONObject config = load(context);
        try {
            for (String key : new String[] {
                "apiKey", "sshWorkspace", "remoteCommand", "asrApiKey", "asrModel",
                "deviceId", "rhostCode"
            }) {
                if (incoming != null && incoming.has(key)) {
                    config.put(key, incoming.optString(key, ""));
                }
            }
            if (incoming != null && incoming.has("remoteTimeoutSecs")) {
                config.put("remoteTimeoutSecs", incoming.optInt("remoteTimeoutSecs", 3600));
            }
            if (incoming != null && incoming.has("meshEnabled")) {
                config.put("meshEnabled", incoming.optBoolean("meshEnabled", false));
            }
            if (incoming != null && incoming.has("rhostEnabled")) {
                config.put("rhostEnabled", incoming.optBoolean("rhostEnabled", false));
            }
            if (incoming != null && incoming.has("rhostPort")) {
                config.put("rhostPort", incoming.optInt("rhostPort", 18080));
            }
            if (incoming != null && incoming.has("sshMachines")) {
                config.put("sshMachines", incoming.optJSONArray("sshMachines"));
            }
            if (config.optString("apiKey").trim().isEmpty()) {
                config.put("apiKey", "");
            }
            // Always persist the single fixed configuration, even when an
            // imported/edited blob carried an old endpoint or model.
            config.put("baseUrl", FIXED_BASE_URL);
            config.put("model", FIXED_MODEL);
            config.put("protocol", FIXED_PROTOCOL);
            prefs(context)
                    .edit()
                    .putString(KEY_BLOB, encrypt(config.toString()))
                    .putBoolean(KEY_CONFIGURED, true)
                    .apply();
        } catch (Exception error) {
            throw new IllegalStateException("保存设置失败：" + error.getMessage(), error);
        }
    }

    public static boolean isConfigured(Context context) {
        return prefs(context).getBoolean(KEY_CONFIGURED, false);
    }

    /**
     * Stable discovery identity for the mesh listener. Generated once and kept
     * in the encrypted blob, so it survives restarts but not a reinstall.
     */
    public static synchronized String ensureDeviceId(Context context) {
        JSONObject config = load(context);
        String id = config.optString("deviceId", "").trim();
        if (!id.isEmpty()) {
            return id;
        }
        id = java.util.UUID.randomUUID().toString();
        try {
            config.put("deviceId", id);
        } catch (Exception ignored) {
            // JSONObject.put with a string never throws.
        }
        save(context, config);
        return id;
    }

    /**
     * Long-term pairing token: generated once, kept in the Keystore-encrypted
     * pairing blob, and therefore identical across agent restarts. Only
     * {@link #resetPairing(Context)} rotates it.
     */
    public static synchronized String ensurePairToken(Context context) {
        JSONObject pairing = loadPairing(context);
        String token = pairing.optString("pairToken", "").trim();
        if (!token.isEmpty()) {
            return token;
        }
        token = randomToken();
        try {
            pairing.put("pairToken", token);
        } catch (Exception ignored) {
            // JSONObject.put with a string never throws.
        }
        savePairing(context, pairing);
        Log.i(TAG, "generated long-term pairing token " + mask(token));
        return token;
    }

    /** Computers that already completed {@code POST /api/pair/claim}. */
    public static synchronized JSONArray pairedDevices(Context context) {
        JSONArray devices = loadPairing(context).optJSONArray("pairedDevices");
        return devices == null ? new JSONArray() : devices;
    }

    /**
     * One-time migration source for the Rust Host's authoritative
     * {@code files/rhost/pairing.json}. The Host owns the record afterwards;
     * this blob is kept untouched only so a downgrade still starts.
     */
    public static synchronized JSONObject pairingSnapshot(Context context) {
        return loadPairing(context);
    }

    /** Records one paired computer, replacing an entry with the same address. */
    public static synchronized void markPaired(Context context, String addr, long pairedAt) {
        JSONObject pairing = loadPairing(context);
        JSONArray devices = pairing.optJSONArray("pairedDevices");
        if (devices == null) {
            devices = new JSONArray();
        }
        boolean replaced = false;
        for (int index = 0; index < devices.length(); index++) {
            JSONObject item = devices.optJSONObject(index);
            if (item != null && addr.equals(item.optString("addr"))) {
                try {
                    item.put("pairedAt", pairedAt);
                } catch (Exception ignored) {
                    // Boolean/number puts on a JSONObject never throw here.
                }
                replaced = true;
                break;
            }
        }
        if (!replaced) {
            JSONObject item = new JSONObject();
            try {
                item.put("addr", addr);
                item.put("pairedAt", pairedAt);
            } catch (Exception ignored) {
                // Same as above.
            }
            devices.put(item);
        }
        try {
            pairing.put("pairedDevices", devices);
        } catch (Exception ignored) {
            // JSONObject.put with an array never throws.
        }
        savePairing(context, pairing);
        Log.i(TAG, "paired device recorded: " + addr + " (" + devices.length() + " total)");
    }

    /**
     * "Unpair all computers" without revoking already-issued tokens: clears the
     * paired-device list but keeps the long-term token, so existing pairings
     * keep working. The 6-digit code is rotated by the Rust Host, not here.
     */
    public static synchronized void clearPaired(Context context) {
        JSONObject pairing = loadPairing(context);
        try {
            pairing.put("pairedDevices", new JSONArray());
        } catch (Exception ignored) {
            // JSONObject.put with an array never throws.
        }
        savePairing(context, pairing);
        Log.i(TAG, "pairing records cleared; long-term token kept");
    }

    /**
     * "Unpair all computers": clears every record and rotates the long-term
     * token, invalidating every token handed out before. Returns the new token.
     */
    public static synchronized String resetPairing(Context context) {
        JSONObject pairing = new JSONObject();
        String token = randomToken();
        try {
            pairing.put("pairToken", token);
            pairing.put("pairedDevices", new JSONArray());
        } catch (Exception ignored) {
            // Same as above.
        }
        savePairing(context, pairing);
        Log.i(TAG, "pairing reset: all computers removed, token rotated " + mask(token));
        return token;
    }

    private static JSONObject loadPairing(Context context) {
        JSONObject pairing = new JSONObject();
        try {
            pairing.put("pairToken", "");
            pairing.put("pairedDevices", new JSONArray());
        } catch (Exception ignored) {
            // Same as above.
        }
        String blob = pairPrefs(context).getString(KEY_PAIR_BLOB, "");
        if (blob == null || blob.isEmpty()) {
            return pairing;
        }
        try {
            JSONObject stored = new JSONObject(decrypt(blob));
            pairing.put("pairToken", stored.optString("pairToken", ""));
            JSONArray devices = stored.optJSONArray("pairedDevices");
            pairing.put("pairedDevices", devices == null ? new JSONArray() : devices);
        } catch (Exception error) {
            Log.w(TAG, "cannot decrypt pairing config, treating as unpaired", error);
        }
        return pairing;
    }

    private static void savePairing(Context context, JSONObject pairing) {
        try {
            pairPrefs(context)
                    .edit()
                    .putString(KEY_PAIR_BLOB, encrypt(pairing.toString()))
                    .apply();
        } catch (Exception error) {
            throw new IllegalStateException("保存配对配置失败：" + error.getMessage(), error);
        }
    }

    private static String randomToken() {
        byte[] bytes = new byte[32];
        RANDOM.nextBytes(bytes);
        return Base64.encodeToString(bytes, Base64.URL_SAFE | Base64.NO_WRAP | Base64.NO_PADDING);
    }

    private static String mask(String token) {
        if (token == null || token.length() <= 8) {
            return "****";
        }
        return token.substring(0, 4) + "…" + token.substring(token.length() - 4);
    }

    private static JSONObject defaults() {
        JSONObject config = new JSONObject();
        try {
            config.put("apiKey", "");
            config.put("baseUrl", FIXED_BASE_URL);
            config.put("model", FIXED_MODEL);
            config.put("protocol", FIXED_PROTOCOL);
            config.put("sshWorkspace", "");
            config.put("remoteCommand", "");
            config.put("remoteTimeoutSecs", 3600);
            config.put("asrApiKey", "");
            config.put("asrModel", "qwen-audio-3.1-asr-flash-streaming");
            config.put("meshEnabled", false);
            config.put("deviceId", "");
            config.put("rhostEnabled", false);
            config.put("rhostPort", 18080);
            config.put("rhostCode", "");
        } catch (Exception ignored) {
            // JSONObject.put with string values never throws.
        }
        return config;
    }

    private static SharedPreferences prefs(Context context) {
        return context.getSharedPreferences(PREFS, Context.MODE_PRIVATE);
    }

    private static SharedPreferences pairPrefs(Context context) {
        return context.getSharedPreferences(PAIR_PREFS, Context.MODE_PRIVATE);
    }

    private static SecretKey key() throws Exception {
        KeyStore store = KeyStore.getInstance(KEYSTORE);
        store.load(null);
        if (!store.containsAlias(ALIAS)) {
            KeyGenerator generator =
                    KeyGenerator.getInstance(KeyProperties.KEY_ALGORITHM_AES, KEYSTORE);
            generator.init(
                    new KeyGenParameterSpec.Builder(
                                    ALIAS,
                                    KeyProperties.PURPOSE_ENCRYPT | KeyProperties.PURPOSE_DECRYPT)
                            .setBlockModes(KeyProperties.BLOCK_MODE_GCM)
                            .setEncryptionPaddings(KeyProperties.ENCRYPTION_PADDING_NONE)
                            .setKeySize(256)
                            .build());
            generator.generateKey();
        }
        return (SecretKey) store.getKey(ALIAS, null);
    }

    private static String encrypt(String plain) throws Exception {
        Cipher cipher = Cipher.getInstance("AES/GCM/NoPadding");
        cipher.init(Cipher.ENCRYPT_MODE, key());
        byte[] iv = cipher.getIV();
        byte[] cipherText = cipher.doFinal(plain.getBytes(StandardCharsets.UTF_8));
        return Base64.encodeToString(iv, Base64.NO_WRAP)
                + ":"
                + Base64.encodeToString(cipherText, Base64.NO_WRAP);
    }

    private static String decrypt(String blob) throws Exception {
        int split = blob.indexOf(':');
        if (split < 0) {
            throw new IllegalArgumentException("malformed settings blob");
        }
        byte[] iv = Base64.decode(blob.substring(0, split), Base64.NO_WRAP);
        byte[] cipherText = Base64.decode(blob.substring(split + 1), Base64.NO_WRAP);
        Cipher cipher = Cipher.getInstance("AES/GCM/NoPadding");
        cipher.init(Cipher.DECRYPT_MODE, key(), new GCMParameterSpec(GCM_TAG_BITS, iv));
        return new String(cipher.doFinal(cipherText), StandardCharsets.UTF_8);
    }
}
