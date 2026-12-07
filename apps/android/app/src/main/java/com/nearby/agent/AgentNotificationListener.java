package com.nearby.agent;

import android.app.Notification;
import android.content.Context;
import android.content.SharedPreferences;
import android.content.pm.PackageManager;
import android.os.Bundle;
import android.service.notification.NotificationListenerService;
import android.service.notification.StatusBarNotification;
import android.util.Log;

import org.json.JSONArray;
import org.json.JSONObject;

import java.util.ArrayList;
import java.util.Arrays;
import java.util.HashSet;
import java.util.List;
import java.util.Locale;
import java.util.Set;

/**
 * Keeps a small ring buffer of recent user-app notifications so the user can
 * explicitly capture one. System/overlay/accessibility noise is dropped.
 */
public class AgentNotificationListener extends NotificationListenerService {
    private static final String TAG = "NotificationCapture";
    private static final String PREFS = "agent-notifications";
    private static final String KEY = "recent";
    private static final int MAX = 20;
    private static final Object LOCK = new Object();

    private static final Set<String> BLOCKED_PACKAGES = new HashSet<>(Arrays.asList(
            "android",
            "com.android.systemui",
            "com.android.settings",
            "com.android.permissioncontroller",
            "com.google.android.permissioncontroller",
            "com.oplus.securitypermission",
            "com.coloros.securitypermission"));

    private static final String[] NOISE_TEXT = {
        "正在其他应用的上层显示内容",
        "显示在其他应用上层",
        "显示在其他应用的上层",
        "无障碍",
        "usb 调试",
        "usb调试",
        "屏幕共享",
        "屏幕录制",
        "正在录屏",
        "overlay"
    };

    @Override
    public void onNotificationPosted(StatusBarNotification sbn) {
        if (sbn == null) {
            return;
        }
        String packageName = sbn.getPackageName();
        if (getPackageName().equals(packageName)) {
            return;
        }
        Notification notification = sbn.getNotification();
        if (notification == null) {
            return;
        }
        int flags = notification.flags;
        if ((flags & Notification.FLAG_GROUP_SUMMARY) != 0
                || (flags & Notification.FLAG_ONGOING_EVENT) != 0
                || (flags & Notification.FLAG_FOREGROUND_SERVICE) != 0) {
            return;
        }
        if (Notification.CATEGORY_SERVICE.equals(notification.category)
                || Notification.CATEGORY_PROGRESS.equals(notification.category)
                || Notification.CATEGORY_TRANSPORT.equals(notification.category)) {
            return;
        }
        Bundle extras = notification.extras;
        String title = text(extras.getCharSequence(Notification.EXTRA_TITLE));
        String body = text(extras.getCharSequence(Notification.EXTRA_BIG_TEXT));
        if (body.isEmpty()) {
            body = text(extras.getCharSequence(Notification.EXTRA_TEXT));
        }
        if (title.isEmpty() && body.isEmpty()) {
            return;
        }
        if (isBlockedPackage(packageName) || isNoiseText(title, body)) {
            return;
        }
        if (!hasLauncher(packageName)) {
            return;
        }
        try {
            boolean actionable = (notification.actions != null && notification.actions.length > 0)
                    || notification.contentIntent != null;
            JSONObject item = new JSONObject();
            item.put("package", packageName);
            item.put("title", title);
            item.put("text", body);
            item.put("ts", System.currentTimeMillis());
            item.put("actionable", actionable);
            synchronized (LOCK) {
                JSONArray items = read(this);
                JSONArray next = new JSONArray();
                next.put(item);
                for (int index = 0; index < items.length() && next.length() < MAX; index += 1) {
                    JSONObject existing = items.optJSONObject(index);
                    if (existing == null || isStoredNoise(existing)) {
                        continue;
                    }
                    if (existing.optString("package").equals(item.optString("package"))
                            && existing.optString("title").equals(item.optString("title"))
                            && existing.optString("text").equals(item.optString("text"))) {
                        continue;
                    }
                    next.put(existing);
                }
                prefs(this).edit().putString(KEY, next.toString()).apply();
            }
        } catch (Exception error) {
            Log.w(TAG, "cannot store notification", error);
        }
    }

    public static List<JSONObject> recent(Context context) {
        List<JSONObject> result = new ArrayList<>();
        synchronized (LOCK) {
            JSONArray items = read(context);
            JSONArray clean = new JSONArray();
            for (int index = 0; index < items.length(); index += 1) {
                JSONObject item = items.optJSONObject(index);
                if (item == null || isStoredNoise(item)) {
                    continue;
                }
                clean.put(item);
                result.add(item);
            }
            if (clean.length() != items.length()) {
                prefs(context).edit().putString(KEY, clean.toString()).apply();
            }
        }
        return result;
    }

    /** Removes one stored notification by its timestamp/package/title identity. */
    public static void dismiss(Context context, JSONObject target) {
        if (target == null) {
            return;
        }
        synchronized (LOCK) {
            JSONArray items = read(context);
            JSONArray next = new JSONArray();
            for (int index = 0; index < items.length(); index += 1) {
                JSONObject item = items.optJSONObject(index);
                if (item == null) {
                    continue;
                }
                boolean same = item.optLong("ts", 0) == target.optLong("ts", 0)
                        && item.optString("package").equals(target.optString("package"))
                        && item.optString("title").equals(target.optString("title"))
                        && item.optString("text").equals(target.optString("text"));
                if (!same) {
                    next.put(item);
                }
            }
            prefs(context).edit().putString(KEY, next.toString()).apply();
        }
    }

    public static boolean isEnabled(Context context) {
        String flat = android.provider.Settings.Secure.getString(
                context.getContentResolver(), "enabled_notification_listeners");
        if (flat == null) {
            return false;
        }
        String component = new android.content.ComponentName(context, AgentNotificationListener.class)
                .flattenToString();
        return flat.contains(component);
    }

    private boolean hasLauncher(String packageName) {
        try {
            PackageManager manager = getPackageManager();
            return manager.getLaunchIntentForPackage(packageName) != null;
        } catch (Exception error) {
            return false;
        }
    }

    private static boolean isBlockedPackage(String packageName) {
        return BLOCKED_PACKAGES.contains(packageName);
    }

    private static boolean isNoiseText(String title, String body) {
        String text = (title + " " + body).toLowerCase(Locale.ROOT);
        for (String noise : NOISE_TEXT) {
            if (text.contains(noise.toLowerCase(Locale.ROOT))) {
                return true;
            }
        }
        return false;
    }

    private static boolean isStoredNoise(JSONObject item) {
        String packageName = item.optString("package");
        if (isBlockedPackage(packageName)) {
            return true;
        }
        return isNoiseText(item.optString("title"), item.optString("text"));
    }

    private static SharedPreferences prefs(Context context) {
        return context.getSharedPreferences(PREFS, Context.MODE_PRIVATE);
    }

    private JSONArray read() {
        return read(this);
    }

    private static JSONArray read(Context context) {
        String raw = context.getSharedPreferences(PREFS, Context.MODE_PRIVATE).getString(KEY, "[]");
        try {
            return new JSONArray(raw);
        } catch (Exception error) {
            return new JSONArray();
        }
    }

    private static String text(CharSequence value) {
        return value == null ? "" : value.toString().trim();
    }
}
