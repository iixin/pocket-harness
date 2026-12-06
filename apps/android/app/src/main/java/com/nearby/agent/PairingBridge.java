package com.nearby.agent;

import android.content.Context;
import android.util.Log;

import org.json.JSONObject;

/**
 * JNI sink called from Rust in the {@code :agent} process. The mesh listener is
 * served by Rust, but the encrypted pairing config lives behind
 * {@link SettingsStore}, so every pairing write crosses this bridge.
 *
 * <p>Methods must stay {@code public static String(String...)} and return JSON;
 * Rust logs {@code ok:false} responses instead of crashing.
 */
public final class PairingBridge {
    private static final String TAG = "PairingBridge";

    private static volatile Context appContext;

    private PairingBridge() {}

    public static void setContext(Context context) {
        appContext = context == null ? null : context.getApplicationContext();
    }

    /** Persists one successful claim. */
    public static String markPaired(String addr) {
        JSONObject result = new JSONObject();
        try {
            SettingsStore.markPaired(requireContext(), addr, System.currentTimeMillis());
            result.put("ok", true);
        } catch (Throwable error) {
            Log.w(TAG, "markPaired failed", error);
            fail(result, error);
        }
        return result.toString();
    }

    /** Clears every paired record, keeping the long-term token valid. */
    public static String clearPaired() {
        JSONObject result = new JSONObject();
        try {
            SettingsStore.clearPaired(requireContext());
            result.put("ok", true);
        } catch (Throwable error) {
            Log.w(TAG, "clearPaired failed", error);
            fail(result, error);
        }
        return result.toString();
    }

    /** Clears every paired computer and rotates the long-term token. */
    public static String resetPairing() {
        JSONObject result = new JSONObject();
        try {
            String token = SettingsStore.resetPairing(requireContext());
            result.put("ok", true);
            result.put("token", token);
        } catch (Throwable error) {
            Log.w(TAG, "resetPairing failed", error);
            fail(result, error);
        }
        return result.toString();
    }

    private static Context requireContext() {
        Context context = appContext;
        if (context == null) {
            throw new IllegalStateException("配对桥上下文未初始化");
        }
        return context;
    }

    private static void fail(JSONObject result, Throwable error) {
        try {
            result.put("ok", false);
            result.put("error", String.valueOf(error.getMessage()));
        } catch (Exception ignored) {
            // JSONObject.put with string/boolean never throws; best effort only.
        }
    }
}
