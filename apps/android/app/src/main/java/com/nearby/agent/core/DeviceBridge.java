package com.nearby.agent.core;

import android.content.Context;
import android.net.Uri;
import android.os.Bundle;

/**
 * Called from Rust in the `:agent` process. Shizuku and the accessibility
 * service only live in the main process, so every call is forwarded to the
 * main-process provider over a synchronous ContentResolver call.
 */
public final class DeviceBridge {
    private static final String AUTHORITY = "com.nearby.agent.device";
    private static volatile Context appContext;

    private DeviceBridge() {}

    public static void setContext(Context context) {
        appContext = context.getApplicationContext();
    }

    public static String deviceState() {
        return call("deviceState");
    }

    public static String shizukuExec(String command, String timeoutMs) {
        return call("shizukuExec", command, timeoutMs);
    }

    public static String accessibilityState() {
        return call("accessibilityState");
    }

    public static String uiDump() {
        return call("uiDump");
    }

    public static String uiClick(String selectorJson) {
        return call("uiClick", selectorJson);
    }

    public static String uiType(String text) {
        return call("uiType", text);
    }

    public static String uiGlobal(String action) {
        return call("uiGlobal", action);
    }

    /**
     * Single entry point for the Rust kernel: `method` is a {@link DeviceHost}
     * dispatch key (uiTree / tapShell / typeSmart / screenshotShizuku / apps /
     * intentShell / devicePing …), `args` are its positional string arguments.
     * Called over JNI from {@code dsh_host_android.so} inside the {@code :agent}
     * process; the actual work happens in the main process through the
     * {@code com.nearby.agent.device} provider.
     */
    public static String deviceCall(String method, String[] args) {
        return call(method, args == null ? new String[0] : args);
    }

    private static String call(String method, String... args) {
        Context context = appContext;
        if (context == null) {
            return "{\"ok\":false,\"error\":\"设备桥上下文未初始化\"}";
        }
        try {
            Bundle extras = new Bundle();
            extras.putStringArray("args", args);
            Bundle result = context.getContentResolver().call(
                    Uri.parse("content://" + AUTHORITY), method, null, extras);
            if (result == null) {
                return "{\"ok\":false,\"error\":\"设备桥无响应\"}";
            }
            return result.getString("json", "{\"ok\":false,\"error\":\"设备桥空结果\"}");
        } catch (Throwable error) {
            return "{\"ok\":false,\"error\":\"" + String.valueOf(error.getMessage()) + "\"}";
        }
    }
}
