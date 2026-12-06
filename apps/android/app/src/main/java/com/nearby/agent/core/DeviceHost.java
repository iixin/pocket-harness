package com.nearby.agent.core;

import android.accessibilityservice.AccessibilityService;
import android.accessibilityservice.GestureDescription;
import android.app.Activity;
import android.content.ClipData;
import android.content.ClipboardManager;
import android.content.ComponentName;
import android.content.Context;
import android.content.Intent;
import android.content.pm.PackageManager;
import android.graphics.Bitmap;
import android.graphics.BitmapFactory;
import android.graphics.Path;
import android.graphics.PixelFormat;
import android.graphics.Rect;
import android.hardware.display.DisplayManager;
import android.hardware.display.VirtualDisplay;
import android.media.Image;
import android.media.ImageReader;
import android.media.projection.MediaProjection;
import android.media.projection.MediaProjectionManager;
import android.os.Bundle;
import android.os.Handler;
import android.os.HandlerThread;
import android.os.Looper;
import android.util.DisplayMetrics;
import android.util.Log;
import android.util.Xml;
import android.view.WindowManager;
import android.view.accessibility.AccessibilityNodeInfo;

import com.nearby.agent.AgentNotificationListener;
import com.nearby.agent.NearbyAccessibilityService;
import com.nearby.agent.ScreenCaptureActivity;

import org.json.JSONArray;
import org.json.JSONObject;
import org.xmlpull.v1.XmlPullParser;

import java.io.ByteArrayOutputStream;
import java.io.File;
import java.io.FileOutputStream;
import java.io.InputStream;
import java.io.StringReader;
import java.nio.ByteBuffer;
import java.nio.charset.StandardCharsets;
import java.util.ArrayList;
import java.util.List;
import java.util.concurrent.CountDownLatch;
import java.util.concurrent.TimeUnit;
import java.util.regex.Matcher;
import java.util.regex.Pattern;

import rikka.shizuku.Shizuku;

/**
 * Runs in the main process (through DeviceProvider). Every method returns a
 * JSON string so failures stay structured instead of throwing across JNI.
 *
 * <p>Two backends share this class:
 *
 * <ul>
 *   <li><b>Shizuku</b> — shell level (uid 2000) via {@code Shizuku.newProcess}:
 *       {@code uiautomator dump}, {@code input tap/swipe/text/keyevent},
 *       {@code screencap -p}, {@code pm/am/dumpsys}. No popup, most powerful.
 *   <li><b>Accessibility</b> — semantic UI control: node tree, ACTION_CLICK,
 *       ACTION_SET_TEXT, ACTION_PASTE, global actions, gesture dispatch.
 * </ul>
 *
 * <p>The Rust kernel decides which method to call (see {@code kernel/src/device.rs});
 * this class never guesses across backends except where a tool is explicitly a
 * fallback (e.g. {@code screenshotProjection}). Every failure carries a
 * {@code hint} naming the switch the user has to turn on.
 */
public final class DeviceHost {
    private static final String TAG = "DeviceHost";
    private static final int MAX_OUTPUT = 256 * 1024;
    private static final int MAX_NODES = 600;
    private static final int MAX_NODES_IN_JSON = 400;

    private static volatile Context appContext;

    private DeviceHost() {}

    public static void setContext(Context context) {
        appContext = context.getApplicationContext();
    }

    /** Entry point for the provider that runs in the main process. */
    static String handle(String method, String[] args) {
        String first = args.length > 0 ? args[0] : "";
        String second = args.length > 1 ? args[1] : "";
        String third = args.length > 2 ? args[2] : "";
        String fourth = args.length > 3 ? args[3] : "";
        String fifth = args.length > 4 ? args[4] : "";
        try {
            switch (method) {
                case "deviceState":
                    return deviceState();
                case "devicePing":
                    return devicePing();
                case "shizukuState":
                    return shizukuState();
                case "shizukuExec":
                    return shizukuExec(first, second);
                case "uiDump":
                    return uiDump();
                case "uiTree":
                    return uiTree(first);
                case "uiTreeA11y":
                    return uiTreeA11y(first);
                case "uiClick":
                    return uiClick(first);
                case "uiType":
                    return uiType(first);
                case "uiGlobal":
                    return uiGlobal(first);
                case "accessibilityState":
                    return accessibilityState();
                case "tapShell":
                    return tapShell(first, second);
                case "tapA11y":
                    return tapA11y(first, second);
                case "tapNode":
                    return tapNode(first);
                case "swipeShell":
                    return swipeShell(first, second, third, fourth, fifth);
                case "swipeA11y":
                    return swipeA11y(first, second, third, fourth, fifth);
                case "typeInputText":
                    return typeInputText(first);
                case "typeA11y":
                    return typeA11y(first);
                case "typeSmart":
                    return typeSmart(first);
                case "keyShell":
                    return keyShell(first);
                case "keyA11y":
                    return keyA11y(first);
                case "screenshotShizuku":
                    return screenshotShizuku(first);
                case "screenshotProjection":
                    return screenshotProjection(first);
                case "apps":
                    return apps(first, second, third, fourth);
                case "notificationsShell":
                    return notificationsShell(first);
                case "notificationsA11y":
                    return notificationsA11y(first);
                case "intentShell":
                    return intentShell(first, second, third);
                case "intentApp":
                    return intentApp(first, second, third);
                default:
                    return fail("unknown device method: " + method, null);
            }
        } catch (Throwable error) {
            Log.w(TAG, method + " failed", error);
            return fail(method + " 抛异常：" + error, "查看 logcat 的 " + TAG + " 堆栈以定位原因");
        }
    }

    public static void requestShizuku(Activity activity) {
        try {
            if (!Shizuku.pingBinder()) {
                return;
            }
            if (Shizuku.checkSelfPermission() != PackageManager.PERMISSION_GRANTED) {
                Shizuku.requestPermission(0x5348);
            }
        } catch (Throwable ignored) {
            // Shizuku missing or not running; tools report the detail later.
        }
    }

    // ------------------------------------------------------------------
    // backend probe
    // ------------------------------------------------------------------

    public static String deviceState() {
        JSONObject out = new JSONObject();
        try {
            out.put("ok", true);
            out.put("shizuku", new JSONObject(shizukuState()));
            out.put("accessibility", new JSONObject(accessibilityState()));
        } catch (Throwable error) {
            return fail(out, String.valueOf(error.getMessage()));
        }
        return out.toString();
    }

    /**
     * The one call the Rust kernel makes at startup: who is available, and what
     * should the user do when nobody is.
     */
    public static String devicePing() {
        JSONObject out = new JSONObject();        try {
            boolean running = shizukuRunning();
            boolean granted = running && shizukuGranted();
            int version = 0;
            if (running) {
                try {
                    version = Shizuku.getVersion();
                } catch (Throwable ignored) {
                    // version is informational only
                }
            }
            boolean accessibility = NearbyAccessibilityService.get() != null;
            boolean screen = screenGranted();
            String backend = granted ? "shizuku" : accessibility ? "accessibility" : "none";
            String detail;
            if (granted) {
                detail = "Shizuku 运行中且已授权（v" + version + "），shell 级能力可用";
            } else if (running) {
                detail = "Shizuku 已运行但 nearby-agent 未获授权：打开 Shizuku 应用 → 授权 nearby-agent";
            } else if (accessibility) {
                detail = "Shizuku 未运行，已降级到无障碍服务（不能 am/pm/screencap）";
            } else {
                detail = "Shizuku 未运行且无障碍服务未开启：设备工具不可用";
            }
            out.put("ok", true);
            out.put("backend", backend);
            out.put("shizuku", new JSONObject()
                    .put("running", running)
                    .put("granted", granted)
                    .put("version", version));
            out.put("accessibility", accessibility);
            out.put("screenCapture", screen);
            out.put("android", android.os.Build.VERSION.RELEASE);
            out.put("detail", detail);
            return out.toString();
        } catch (Throwable error) {
            return fail(out, String.valueOf(error.getMessage()));
        }
    }

    /**
     * Settings page helper: the same JSON {@code devicePing} returns. Public so
     * the UI process can render the backend state without going through the
     * provider.
     */
    public static String statusJson() {
        return devicePing();
    }

    public static String shizukuState() {
        JSONObject out = new JSONObject();
        try {
            boolean running = shizukuRunning();
            out.put("running", running);
            out.put("granted", running && shizukuGranted());
            out.put("version", running ? Shizuku.getVersion() : 0);
            out.put("ok", true);
        } catch (Throwable error) {
            return fail(out, String.valueOf(error.getMessage()));
        }
        return out.toString();
    }

    public static String accessibilityState() {
        JSONObject out = new JSONObject();
        try {
            out.put("ok", true);
            out.put("enabled", NearbyAccessibilityService.get() != null);
        } catch (Throwable error) {
            return fail(out, String.valueOf(error.getMessage()));
        }
        return out.toString();
    }

    private static boolean shizukuRunning() {
        try {
            return Shizuku.pingBinder();
        } catch (Throwable ignored) {
            return false;
        }
    }

    private static boolean shizukuGranted() {
        try {
            return Shizuku.checkSelfPermission() == PackageManager.PERMISSION_GRANTED;
        } catch (Throwable ignored) {
            return false;
        }
    }

    private static String shizukuHint() {
        return "启动 Shizuku：手机开 USB/无线调试后，在电脑执行 "
                + "`adb shell sh /storage/emulated/0/Android/data/moe.shizuku.privileged.api/start.sh`；"
                + "已运行则打开 Shizuku 应用授权 nearby-agent。";
    }

    // ------------------------------------------------------------------
    // shell (Shizuku)
    // ------------------------------------------------------------------

    private static final class ShellResult {
        boolean ok;
        int code = -1;
        String stdout = "";
        String stderr = "";
        String error = "";
    }

    /** Runs one shell command through Shizuku (uid 2000). */
    static String shizukuExec(String command, String timeoutMs) {
        JSONObject out = new JSONObject();
        try {
            int timeout = 60_000;
            try {
                timeout = Integer.parseInt(timeoutMs);
            } catch (NumberFormatException ignored) {
                // keep default
            }
            ShellResult result = shell(command, timeout);
            if (!result.error.isEmpty()) {
                return fail(out, result.error);
            }
            out.put("ok", true);
            out.put("code", result.code);
            out.put("stdout", result.stdout);
            out.put("stderr", result.stderr);
            return out.toString();
        } catch (Throwable error) {
            return fail(out, String.valueOf(error.getMessage()));
        }
    }

    private static ShellResult shell(String command, int timeoutMs) {
        ShellResult result = new ShellResult();
        if (!shizukuRunning()) {
            result.error = "Shizuku 未运行";
            return result;
        }
        if (!shizukuGranted()) {
            result.error = "Shizuku 未授权 nearby-agent";
            return result;
        }
        try {
            Process process = newProcess(new String[] {"sh", "-c", command});
            ByteArrayOutputStream stdout = new ByteArrayOutputStream();
            ByteArrayOutputStream stderr = new ByteArrayOutputStream();
            Thread outPump = pump(process.getInputStream(), stdout);
            Thread errPump = pump(process.getErrorStream(), stderr);
            outPump.start();
            errPump.start();
            // ShizukuRemoteProcess only implements blocking waitFor(); run it on
            // a helper thread so the call still has a hard timeout.
            final Process waited = process;
            final int[] exitCode = {-1};
            Thread waiter = new Thread(() -> {
                try {
                    exitCode[0] = waited.waitFor();
                } catch (Throwable ignored) {
                    // timeout path destroys the process
                }
            });
            waiter.start();
            waiter.join(timeoutMs);
            if (waiter.isAlive()) {
                process.destroy();
                outPump.join(500);
                errPump.join(500);
                result.error = "命令超时（" + timeoutMs + " ms）";
                return result;
            }
            outPump.join(1000);
            errPump.join(1000);
            result.code = exitCode[0];
            result.stdout = text(stdout);
            result.stderr = text(stderr);
            if (result.code != 0) {
                String reason = result.stderr.trim();
                if (reason.isEmpty()) {
                    result.error = "命令退出码 " + result.code;
                } else {
                    result.error = "命令退出码 " + result.code + "：" + clip(reason, 400);
                }
            }
            result.ok = result.error.isEmpty();
            return result;
        } catch (Throwable error) {
            result.error = "无法执行 shell：" + error;
            return result;
        }
    }

    // ------------------------------------------------------------------
    // UI tree
    // ------------------------------------------------------------------

    /** Cached bounds from the last dump so `tapNode` works on both backends. */
    private static final class UiNode {
        final String id;
        final int left;
        final int top;
        final int right;
        final int bottom;

        UiNode(String id, int left, int top, int right, int bottom) {
            this.id = id;
            this.left = left;
            this.top = top;
            this.right = right;
            this.bottom = bottom;
        }

        int centerX() {
            return (left + right) / 2;
        }

        int centerY() {
            return (top + bottom) / 2;
        }
    }

    private static volatile List<UiNode> lastNodes = new ArrayList<>();

    /**
     * Shizuku path: `uiautomator dump /dev/tty` and parse the XML. On ROMs where
     * /dev/tty is not writable for the Shizuku process, dump to the app's
     * external files dir instead (shell can write there) and read it back.
     */
    private static String uiTree(String maxNodesArg) {
        int maxNodes = clampInt(maxNodesArg, 120, 1, MAX_NODES_IN_JSON);
        if (!shizukuRunning() || !shizukuGranted()) {
            return fail("Shizuku 后端不可用（未运行或未授权）", shizukuHint());
        }
        String xml = null;
        String source = "";
        ShellResult tty = shell("uiautomator dump /dev/tty", 25_000);
        xml = extractXml(tty.stdout);
        if (xml != null) {
            source = "uiautomator dump /dev/tty";
        }
        if (xml == null) {
            File target = new File(externalFilesDir(), "ui-tree.xml");
            ShellResult file = shell("uiautomator dump " + shQuote(target.getAbsolutePath()), 25_000);
            if (target.isFile()) {
                xml = readTextFile(target);
            }
            if (xml != null) {
                source = "uiautomator dump " + target.getAbsolutePath();
            } else if (!tty.error.isEmpty() || !file.error.isEmpty()) {
                return fail(
                        "uiautomator dump 失败：" + firstNonEmpty(tty.error, file.error, "没有返回 XML"),
                        "界面可能处于动画/锁屏/安全窗口（FLAG_SECURE）；可重试，或改用无障碍后端。");
            }
        }
        if (xml == null) {
            return fail("uiautomator dump 没有返回可解析的 XML", "稍后重试，或改用无障碍后端（uiTreeA11y）。");
        }
        try {
            List<UiNode> cache = new ArrayList<>();
            JSONObject result = parseUiXml(xml, maxNodes, cache);
            lastNodes = cache;
            if (result.optInt("count", 0) == 0) {
                // Some apps (WeChat is one) hand uiautomator an empty window.
                // Report it as a failure so the Rust router falls back to the
                // accessibility tree instead of giving the model zero nodes.
                return fail(
                        "uiautomator dump 只返回空窗口（0 个可访问节点）",
                        "该窗口可能禁止 uiautomator 读取；无障碍服务开启时会自动改走无障碍节点树");
            }
            result.put("ok", true);
            result.put("backend", "shizuku");
            result.put("source", source);
            return result.toString();
        } catch (Throwable error) {
            return fail("解析 uiautomator XML 失败：" + error, "把 logcat 的 DeviceHost 堆栈发给我");
        }
    }

    private static JSONObject parseUiXml(String xml, int maxNodes, List<UiNode> cache)
            throws Exception {
        JSONArray nodes = new JSONArray();
        int width = 0;
        int height = 0;
        int kept = 0;
        int index = 0;
        XmlPullParser parser = Xml.newPullParser();
        parser.setInput(new StringReader(xml));
        int event = parser.getEventType();
        while (event != XmlPullParser.END_DOCUMENT) {
            if (event == XmlPullParser.START_TAG && "node".equals(parser.getName())) {
                String text = safe(parser.getAttributeValue(null, "text"));
                String desc = safe(parser.getAttributeValue(null, "content-desc"));
                String id = safe(parser.getAttributeValue(null, "resource-id"));
                String cls = shortClass(safe(parser.getAttributeValue(null, "class")));
                boolean clickable = "true".equals(parser.getAttributeValue(null, "clickable"));
                boolean scrollable = "true".equals(parser.getAttributeValue(null, "scrollable"));
                boolean editable = cls.contains("EditText");
                int[] bounds = parseBounds(parser.getAttributeValue(null, "bounds"));
                index++;
                if (bounds == null) {
                    event = parser.next();
                    continue;
                }
                width = Math.max(width, bounds[2]);
                height = Math.max(height, bounds[3]);
                boolean informative = !text.isEmpty()
                        || !desc.isEmpty()
                        || !id.isEmpty()
                        || clickable
                        || scrollable
                        || editable;
                if (informative && kept < maxNodes) {
                    String nodeId = "n" + kept;
                    JSONObject item = new JSONObject();
                    item.put("nodeId", nodeId);
                    if (!text.isEmpty()) item.put("text", text);
                    if (!desc.isEmpty()) item.put("desc", desc);
                    if (!id.isEmpty()) item.put("id", id);
                    item.put("cls", cls);
                    item.put("bounds", new JSONArray().put(bounds[0]).put(bounds[1]).put(bounds[2]).put(bounds[3]));
                    item.put("clickable", clickable);
                    item.put("scrollable", scrollable);
                    if (editable) item.put("editable", true);
                    nodes.put(item);
                    cache.add(new UiNode(nodeId, bounds[0], bounds[1], bounds[2], bounds[3]));
                    kept++;
                }
            }
            event = parser.next();
        }
        JSONObject out = new JSONObject();
        out.put("screen", new JSONObject().put("width", width).put("height", height));
        out.put("count", nodes.length());
        out.put("nodes", nodes);
        if (index > kept) {
            out.put("skipped", index - kept);
        }
        out.put("note", "nodeId 可直接传给 device_tap；坐标取自 bounds 中心；操作后请重新观察。");
        return out;
    }

    /** Accessibility path: the live node tree, same trimmed shape as the XML path. */
    private static String uiTreeA11y(String maxNodesArg) {
        int maxNodes = clampInt(maxNodesArg, 120, 1, MAX_NODES_IN_JSON);
        NearbyAccessibilityService service = NearbyAccessibilityService.get();
        if (service == null) {
            return fail("无障碍服务未连接", "设置 → 无障碍 → Nearby Agent 开启服务");
        }
        try {
            AccessibilityNodeInfo root = service.getRootInActiveWindow();
            if (root == null) {
                return fail("当前没有可读窗口（锁屏或系统限制）", "解锁手机后重试");
            }
            List<UiNode> cache = new ArrayList<>();
            JSONArray nodes = new JSONArray();
            walkTree(root, 0, nodes, new int[] {0}, maxNodes, cache);
            lastNodes = cache;
            JSONObject out = new JSONObject();
            out.put("ok", true);
            out.put("backend", "accessibility");
            out.put("source", "AccessibilityNodeInfo");
            out.put("count", nodes.length());
            out.put("nodes", nodes);
            out.put("note", "nodeId 可直接传给 device_tap；无障碍节点树不含不可访问窗口。");
            return out.toString();
        } catch (Throwable error) {
            return fail("读取无障碍节点树失败：" + error, "检查无障碍服务是否仍在运行");
        }
    }

    public static String uiDump() {
        JSONObject out = new JSONObject();
        try {
            AccessibilityNodeInfo root = root();
            if (root == null) {
                return fail(out, "无障碍服务未连接");
            }
            JSONArray nodes = new JSONArray();
            walk(root, 0, nodes, new int[] {0});
            out.put("ok", true);
            out.put("nodes", nodes);
            return out.toString();
        } catch (Throwable error) {
            return fail(out, String.valueOf(error.getMessage()));
        }
    }

    // ------------------------------------------------------------------
    // tap / swipe
    // ------------------------------------------------------------------

    private static String tapShell(String xArg, String yArg) {
        Integer x = parseInt(xArg);
        Integer y = parseInt(yArg);
        if (x == null || y == null) {
            return fail("tapShell 需要整数 x/y", null);
        }
        if (!saneCoordinate(x) || !saneCoordinate(y)) {
            return fail("坐标超出屏幕范围：" + x + "," + y, "坐标应来自最近一次 device_ui_tree 的 bounds 中心");
        }
        ShellResult result = shell("input tap " + x + " " + y, 10_000);
        if (!result.ok) {
            return fail("input tap 失败：" + result.error, shizukuHint());
        }
        sleep(140);
        return okTap("shizuku", "input tap", x, y, null);
    }

    private static String tapA11y(String xArg, String yArg) {
        Integer x = parseInt(xArg);
        Integer y = parseInt(yArg);
        if (x == null || y == null) {
            return fail("tapA11y 需要整数 x/y", null);
        }
        if (!saneCoordinate(x) || !saneCoordinate(y)) {
            return fail("坐标超出屏幕范围：" + x + "," + y, "坐标应来自最近一次 device_ui_tree 的 bounds 中心");
        }
        NearbyAccessibilityService service = NearbyAccessibilityService.get();
        if (service == null) {
            return fail("无障碍服务未连接", "设置 → 无障碍 → Nearby Agent 开启服务");
        }
        if (!dispatchTap(service, x, y)) {
            return fail("无障碍手势点击未被系统接受", "确认无障碍服务在运行；或启动 Shizuku 改用 input tap");
        }
        sleep(160);
        return okTap("accessibility", "gesture-tap", x, y, null);
    }

    private static String okTap(String backend, String method, int x, int y, String nodeId) {
        JSONObject out = new JSONObject();
        try {
            out.put("ok", true);
            out.put("backend", backend);
            out.put("method", method);
            out.put("x", x);
            out.put("y", y);
            if (nodeId != null) {
                out.put("nodeId", nodeId);
            }
        } catch (Throwable ignored) {
            // JSONObject with primitives does not throw.
        }
        return out.toString();
    }

    private static String tapNode(String nodeIdArg) {
        String nodeId = safe(nodeIdArg);
        UiNode node = null;
        for (UiNode candidate : lastNodes) {
            if (candidate.id.equals(nodeId)) {
                node = candidate;
                break;
            }
        }
        if (node == null) {
            return fail(
                    "nodeId `" + nodeId + "` 不在最近一次界面树里（可能已过期）",
                    "先重新调用 device_ui_tree 获取最新 nodeId，再点击");
        }
        int cx = node.centerX();
        int cy = node.centerY();
        // Shizuku first: `input tap` works on every node, clickable or not.
        if (shizukuRunning() && shizukuGranted()) {
            ShellResult result = shell("input tap " + cx + " " + cy, 10_000);
            if (result.ok) {
                sleep(140);
                return okTap("shizuku", "input tap", cx, cy, nodeId);
            }
        }
        NearbyAccessibilityService service = NearbyAccessibilityService.get();
        if (service == null) {
            return fail("点击失败：Shizuku 与无障碍都不可用", shizukuHint());
        }
        try {
            AccessibilityNodeInfo root = service.getRootInActiveWindow();
            AccessibilityNodeInfo target = clickableAt(root, cx, cy);
            if (target != null && target.performAction(AccessibilityNodeInfo.ACTION_CLICK)) {
                sleep(160);
                return okTap("accessibility", "a11y-click", cx, cy, nodeId);
            }
            if (dispatchTap(service, cx, cy)) {
                sleep(160);
                return okTap("accessibility", "gesture-tap", cx, cy, nodeId);
            }
        } catch (Throwable error) {
            return fail("无障碍点击抛异常：" + error, "重新观察界面后重试");
        }
        return fail("点击失败：节点不可点击且手势未被接受", "改用该节点 bounds 中心坐标 + device_tap(x,y)");
    }

    private static String swipeShell(String x1Arg, String y1Arg, String x2Arg, String y2Arg, String durArg) {
        Integer x1 = parseInt(x1Arg), y1 = parseInt(y1Arg), x2 = parseInt(x2Arg), y2 = parseInt(y2Arg);
        if (x1 == null || y1 == null || x2 == null || y2 == null) {
            return fail("swipeShell 需要整数 x1/y1/x2/y2", null);
        }
        int duration = clampInt(durArg, 300, 50, 5000);
        ShellResult result = shell("input swipe " + x1 + " " + y1 + " " + x2 + " " + y2 + " " + duration, 15_000);
        if (!result.ok) {
            return fail("input swipe 失败：" + result.error, shizukuHint());
        }
        sleep(180);
        return okSwipe("shizuku", "input swipe", x1, y1, x2, y2, duration);
    }

    private static String swipeA11y(String x1Arg, String y1Arg, String x2Arg, String y2Arg, String durArg) {
        Integer x1 = parseInt(x1Arg), y1 = parseInt(y1Arg), x2 = parseInt(x2Arg), y2 = parseInt(y2Arg);
        if (x1 == null || y1 == null || x2 == null || y2 == null) {
            return fail("swipeA11y 需要整数 x1/y1/x2/y2", null);
        }
        int duration = clampInt(durArg, 300, 50, 5000);
        NearbyAccessibilityService service = NearbyAccessibilityService.get();
        if (service == null) {
            return fail("无障碍服务未连接", "设置 → 无障碍 → Nearby Agent 开启服务");
        }
        try {
            Path path = new Path();
            path.moveTo(x1, y1);
            path.lineTo(x2, y2);
            GestureDescription gesture = new GestureDescription.Builder()
                    .addStroke(new GestureDescription.StrokeDescription(path, 0, duration))
                    .build();
            boolean dispatched = service.dispatchGesture(gesture, null, null);
            if (!dispatched) {
                return fail("无障碍滑动未被系统接受", "稍后重试或改用 Shizuku");
            }
            sleep(duration + 80);
            return okSwipe("accessibility", "gesture-swipe", x1, y1, x2, y2, duration);
        } catch (Throwable error) {
            return fail("无障碍滑动抛异常：" + error, null);
        }
    }

    private static String okSwipe(String backend, String method, int x1, int y1, int x2, int y2, int duration) {
        JSONObject out = new JSONObject();
        try {
            out.put("ok", true);
            out.put("backend", backend);
            out.put("method", method);
            out.put("from", new JSONArray().put(x1).put(y1));
            out.put("to", new JSONArray().put(x2).put(y2));
            out.put("durationMs", duration);
        } catch (Throwable ignored) {
            // primitives only
        }
        return out.toString();
    }

    private static boolean dispatchTap(NearbyAccessibilityService service, int x, int y) {
        try {
            Path path = new Path();
            path.moveTo(x, y);
            GestureDescription gesture = new GestureDescription.Builder()
                    .addStroke(new GestureDescription.StrokeDescription(path, 0, 60))
                    .build();
            return service.dispatchGesture(gesture, null, null);
        } catch (Throwable ignored) {
            return false;
        }
    }

    // ------------------------------------------------------------------
    // text input
    // ------------------------------------------------------------------

    /** ASCII only, through `input text` (spaces become `%s`, as input expects). */
    private static String typeInputText(String text) {
        if (text == null || text.isEmpty()) {
            return fail("typeInputText 需要 text", null);
        }
        if (!isAscii(text)) {
            return fail("input text 不支持非 ASCII 文本", "中文/emoji 需要无障碍 ACTION_SET_TEXT 或剪贴板+粘贴");
        }
        if (!shizukuRunning() || !shizukuGranted()) {
            return fail("Shizuku 后端不可用", shizukuHint());
        }
        String payload = text.replace(" ", "%s");
        ShellResult result = shell("input text " + shQuote(payload), 15_000);
        if (!result.ok) {
            return fail("input text 失败：" + result.error, "确认输入框已获得焦点（先点一下输入框）");
        }
        sleep(120);
        JSONObject out = new JSONObject();
        try {
            out.put("ok", true);
            out.put("backend", "shizuku");
            out.put("branch", "input-text");
            out.put("method", "input text");
            out.put("chars", text.length());
        } catch (Throwable ignored) {
            // primitives only
        }
        return out.toString();
    }

    /** ACTION_SET_TEXT on the focused (or first) editable node. */
    private static String typeA11y(String text) {
        if (text == null || text.isEmpty()) {
            return fail("typeA11y 需要 text", null);
        }
        NearbyAccessibilityService service = NearbyAccessibilityService.get();
        if (service == null) {
            return fail("无障碍服务未连接", "设置 → 无障碍 → Nearby Agent 开启服务");
        }
        try {
            AccessibilityNodeInfo root = service.getRootInActiveWindow();
            if (root == null) {
                return fail("当前没有可读窗口", "解锁后重试");
            }
            AccessibilityNodeInfo target = root.findFocus(AccessibilityNodeInfo.FOCUS_INPUT);
            if (target == null) {
                target = firstEditable(root);
            }
            if (target == null) {
                return fail("找不到输入框（没有获得焦点的可编辑节点）", "先点击输入框再输入");
            }
            Bundle arguments = new Bundle();
            arguments.putCharSequence(
                    AccessibilityNodeInfo.ACTION_ARGUMENT_SET_TEXT_CHARSEQUENCE, text);
            boolean ok = target.performAction(AccessibilityNodeInfo.ACTION_SET_TEXT, arguments);
            if (!ok) {
                return fail("输入框拒绝 ACTION_SET_TEXT", "改用剪贴板+粘贴路径（typeSmart 会自动兜底）");
            }
            sleep(120);
            JSONObject out = new JSONObject();
            out.put("ok", true);
            out.put("backend", "accessibility");
            out.put("branch", "a11y-set-text");
            out.put("method", "ACTION_SET_TEXT");
            out.put("chars", text.length());
            return out.toString();
        } catch (Throwable error) {
            return fail("ACTION_SET_TEXT 抛异常：" + error, null);
        }
    }

    /**
     * Text that may be Chinese/emoji: try ACTION_SET_TEXT first, then clipboard +
     * paste. This is the path that must be taken even when Shizuku is the
     * backend, because `input text` cannot carry non-ASCII reliably.
     */
    private static String typeSmart(String text) {
        if (text == null || text.isEmpty()) {
            return fail("typeSmart 需要 text", null);
        }
        String setTextFailure = "";
        if (NearbyAccessibilityService.get() != null) {
            String attempt = typeA11y(text);
            try {
                JSONObject parsed = new JSONObject(attempt);
                if (parsed.optBoolean("ok", false)) {
                    return attempt;
                }
                setTextFailure = parsed.optString("error", "ACTION_SET_TEXT 失败");
            } catch (Throwable ignored) {
                setTextFailure = attempt;
            }
        } else {
            setTextFailure = "无障碍服务未连接";
        }
        // Clipboard + paste fallback.
        ClipboardManager clipboard =
                (ClipboardManager) context().getSystemService(Context.CLIPBOARD_SERVICE);
        if (clipboard == null) {
            return fail("无法访问剪贴板：" + setTextFailure, "先开启无障碍服务，让 ACTION_SET_TEXT 生效");
        }
        try {
            clipboard.setPrimaryClip(ClipData.newPlainText("nearby-agent", text));
            // Android 10+ silently refuses background clipboard writes. Read
            // the clip back so a denial becomes a readable error instead of a
            // false "pasted" success.
            ClipData current = clipboard.getPrimaryClip();
            String written = current == null || current.getItemCount() == 0
                    ? "" : String.valueOf(current.getItemAt(0).coerceToText(context()));
            if (!text.equals(written)) {
                return fail(
                        "系统拒绝后台写剪贴板（ACTION_SET_TEXT：" + setTextFailure + "）",
                        "开启无障碍服务让 ACTION_SET_TEXT 生效；或先把 nearby-agent 切到前台再输入");
            }
        } catch (Throwable error) {
            return fail(
                    "写入剪贴板失败：" + error + "（ACTION_SET_TEXT：" + setTextFailure + "）",
                    "后台应用写剪贴板受系统限制；开启无障碍服务可走 ACTION_SET_TEXT");
        }
        NearbyAccessibilityService service = NearbyAccessibilityService.get();
        boolean pasted = false;
        String method = "";
        if (service != null) {
            try {
                AccessibilityNodeInfo root = service.getRootInActiveWindow();
                AccessibilityNodeInfo target = root == null
                        ? null
                        : root.findFocus(AccessibilityNodeInfo.FOCUS_INPUT);
                if (target != null && target.performAction(AccessibilityNodeInfo.ACTION_PASTE)) {
                    pasted = true;
                    method = "a11y-paste";
                }
            } catch (Throwable ignored) {
                // fall through to keyevent
            }
        }
        if (!pasted && shizukuRunning() && shizukuGranted()) {
            ShellResult result = shell("input keyevent 279", 10_000);
            if (result.ok) {
                pasted = true;
                method = "input keyevent 279";
            }
        }
        if (!pasted) {
            return fail(
                    "已写入剪贴板但粘贴失败（ACTION_SET_TEXT：" + setTextFailure + "）",
                    "先点一下输入框获得焦点；或开启无障碍服务后重试");
        }
        sleep(150);
        JSONObject out = new JSONObject();
        try {
            out.put("ok", true);
            out.put("backend", shizukuRunning() && shizukuGranted() ? "shizuku" : "accessibility");
            out.put("branch", "clipboard-paste");
            out.put("method", method);
            out.put("chars", text.length());
            out.put("clipboard", true);
            out.put("note", "文本经剪贴板粘贴，请用 device_ui_tree 验证输入框内容");
            if (!setTextFailure.isEmpty()) {
                out.put("fallback", "ACTION_SET_TEXT 失败：" + setTextFailure);
            }
        } catch (Throwable ignored) {
            // primitives only
        }
        return out.toString();
    }

    // ------------------------------------------------------------------
    // keys
    // ------------------------------------------------------------------

    private static String keyShell(String keyArg) {
        String key = safe(keyArg).toLowerCase();
        int code = keyCode(key);
        if (code < 0) {
            return fail("不支持的按键：" + key, "可用 home/back/recents/notifications/enter");
        }
        ShellResult result = shell("input keyevent " + code, 10_000);
        if (!result.ok) {
            return fail("input keyevent 失败：" + result.error, shizukuHint());
        }
        sleep(150);
        return okKey("shizuku", "input keyevent " + code, key);
    }

    private static String keyA11y(String keyArg) {
        String key = safe(keyArg).toLowerCase();
        NearbyAccessibilityService service = NearbyAccessibilityService.get();
        if (service == null) {
            return fail("无障碍服务未连接", "设置 → 无障碍 → Nearby Agent 开启服务");
        }
        try {
            Integer action = globalAction(key);
            if (action == null) {
                return fail(
                        "无障碍后端不支持按键 `" + key + "`",
                        "enter 需要 Shizuku（input keyevent 66）；home/back/recents/notifications 可用无障碍");
            }
            boolean ok = service.performGlobalAction(action);
            if (!ok) {
                return fail("performGlobalAction 被拒绝：" + key, null);
            }
            sleep(180);
            return okKey("accessibility", "performGlobalAction", key);
        } catch (Throwable error) {
            return fail("无障碍按键抛异常：" + error, null);
        }
    }

    private static String okKey(String backend, String method, String key) {
        JSONObject out = new JSONObject();
        try {
            out.put("ok", true);
            out.put("backend", backend);
            out.put("method", method);
            out.put("key", key);
        } catch (Throwable ignored) {
            // primitives only
        }
        return out.toString();
    }

    private static int keyCode(String key) {
        switch (key) {
            case "home":
                return 3;
            case "back":
                return 4;
            case "recents":
                return 187;
            case "notifications":
                return 284;
            case "enter":
                return 66;
            default:
                return -1;
        }
    }

    private static Integer globalAction(String key) {
        switch (key) {
            case "home":
                return AccessibilityService.GLOBAL_ACTION_HOME;
            case "back":
                return AccessibilityService.GLOBAL_ACTION_BACK;
            case "recents":
                return AccessibilityService.GLOBAL_ACTION_RECENTS;
            case "notifications":
                return AccessibilityService.GLOBAL_ACTION_NOTIFICATIONS;
            default:
                return null;
        }
    }

    public static String uiGlobal(String action) {
        JSONObject out = new JSONObject();
        try {
            NearbyAccessibilityService service = NearbyAccessibilityService.get();
            if (service == null) {
                return fail(out, "无障碍服务未连接");
            }
            Integer code = globalAction(safe(action).toLowerCase());
            out.put("ok", code != null && service.performGlobalAction(code));
            return out.toString();
        } catch (Throwable error) {
            return fail(out, String.valueOf(error.getMessage()));
        }
    }

    // ------------------------------------------------------------------
    // screenshots
    // ------------------------------------------------------------------

    /**
     * Shizuku path: `screencap -p <external file>`. The file lives in the app's
     * external files dir so `adb pull` can fetch it. `/dev/tty` is not used
     * because a PNG cannot travel through the text-based shell result.
     */
    private static String screenshotShizuku(String nameArg) {
        if (!shizukuRunning() || !shizukuGranted()) {
            return fail("Shizuku 后端不可用", shizukuHint());
        }
        File dir = new File(externalFilesDir(), "device-shots");
        if (!dir.isDirectory() && !dir.mkdirs()) {
            return fail("无法创建截图目录：" + dir, null);
        }
        String name = sanitizeName(nameArg);
        File target = new File(dir, "shot-" + System.currentTimeMillis() + "-" + name + ".png");
        ShellResult result = shell(
                "mkdir -p " + shQuote(dir.getAbsolutePath())
                        + " && screencap -p " + shQuote(target.getAbsolutePath()),
                20_000);
        if (!result.ok) {
            return fail("screencap 失败：" + result.error, "确认屏幕已解锁；或改用 MediaProjection（需授权）");
        }
        long bytes = target.isFile() ? target.length() : -1;
        if (bytes <= 0) {
            // The FUSE view can hide shell-created files from the app; ask the
            // shell for the size instead of trusting File.length().
            ShellResult stat = shell("stat -c %s " + shQuote(target.getAbsolutePath()), 8_000);
            String raw = stat.stdout.trim();
            try {
                bytes = Long.parseLong(raw);
            } catch (NumberFormatException ignored) {
                bytes = -1;
            }
        }
        if (bytes <= 0) {
            return fail("screencap 没有产出文件（" + target.getAbsolutePath() + "）", "检查 Shizuku 是否仍有权限");
        }
        int[] size = imageSize(target);
        JSONObject out = new JSONObject();
        try {
            out.put("ok", true);
            out.put("backend", "shizuku");
            out.put("method", "screencap");
            out.put("path", target.getAbsolutePath());
            out.put("bytes", bytes);
            if (size != null) {
                out.put("width", size[0]);
                out.put("height", size[1]);
            }
            out.put("pull", "adb pull " + target.getAbsolutePath());
        } catch (Throwable ignored) {
            // primitives only
        }
        return out.toString();
    }

    /**
     * Fallback screenshot when Shizuku is unavailable.
     *
     * <p>Android 14+ rejects a MediaProjection created outside a foreground
     * service of type mediaProjection, so the primary path is the armed
     * {@link com.nearby.agent.ScreenCaptureService}; the older one-shot token
     * path stays for older releases.
     */
    private static String screenshotProjection(String nameArg) {
        String name = sanitizeName(nameArg);
        String serviceError = "";
        try {
            File frame = com.nearby.agent.ScreenCaptureService.captureToolFrame(name);
            JSONObject out = new JSONObject();
            out.put("ok", true);
            out.put("backend", "accessibility");
            out.put("method", "mediaprojection");
            out.put("path", frame.getAbsolutePath());
            out.put("bytes", frame.length());
            int[] size = imageSize(frame);
            if (size != null) {
                out.put("width", size[0]);
                out.put("height", size[1]);
            }
            out.put("pull", "adb pull " + frame.getAbsolutePath());
            return out.toString();
        } catch (Throwable error) {
            serviceError = String.valueOf(error.getMessage());
        }
        if (android.os.Build.VERSION.SDK_INT >= 34) {
            return fail(
                    "MediaProjection 截图失败：" + serviceError,
                    "在「设置 → 设备操控 → 截图权限」重新授权：系统弹窗选「整个屏幕 → 下一步 → 开始录制」；授权后 5 分钟内可多次截图");
        }
        ScreenCaptureActivity.PendingProjection grant = ScreenCaptureActivity.takeGrant();
        if (grant == null) {
            return fail(
                    "没有可用的 MediaProjection 授权（系统每次截屏都需要一次确认）：" + serviceError,
                    "打开「设置 → 设备操控 → 截图权限」，在系统弹窗点「开始录制」；或启动 Shizuku 后用 screencap");
        }
        HandlerThread thread = new HandlerThread("dsh-projection");
        thread.start();
        CountDownLatch done = new CountDownLatch(1);
        String[] error = {""};
        File[] saved = {null};
        int[] dimensions = {0, 0};
        MediaProjection[] projectionRef = {null};
        VirtualDisplay[] displayRef = {null};
        ImageReader[] readerRef = {null};
        try {
            MediaProjectionManager manager =
                    (MediaProjectionManager) context().getSystemService(Context.MEDIA_PROJECTION_SERVICE);
            if (manager == null) {
                return fail("此设备不支持 MediaProjection", "改用 Shizuku screencap");
            }
            MediaProjection projection = manager.getMediaProjection(grant.resultCode, grant.data);
            if (projection == null) {
                return fail("MediaProjection 创建失败（授权可能已过期）", "重新在设置页点「截屏权限」授权");
            }
            projectionRef[0] = projection;
            DisplayMetrics metrics = new DisplayMetrics();
            WindowManager windowManager = (WindowManager) context().getSystemService(Context.WINDOW_SERVICE);
            windowManager.getDefaultDisplay().getRealMetrics(metrics);
            int width = metrics.widthPixels;
            int height = metrics.heightPixels;
            int density = metrics.densityDpi;
            Handler handler = new Handler(thread.getLooper());
            ImageReader reader = ImageReader.newInstance(width, height, PixelFormat.RGBA_8888, 2);
            readerRef[0] = reader;
            File dir = new File(externalFilesDir(), "device-shots");
            if (!dir.isDirectory() && !dir.mkdirs()) {
                throw new IllegalStateException("无法创建截图目录 " + dir);
            }
            File target = new File(dir, "shot-" + System.currentTimeMillis()
                    + "-" + sanitizeName(nameArg) + "-projection.png");
            reader.setOnImageAvailableListener(
                    source -> {
                        Image image = null;
                        try {
                            image = source.acquireLatestImage();
                            if (image == null) {
                                error[0] = "没有拿到屏幕帧";
                                return;
                            }
                            Bitmap bitmap = imageToBitmap(image, width, height);
                            try (FileOutputStream out = new FileOutputStream(target)) {
                                bitmap.compress(Bitmap.CompressFormat.PNG, 100, out);
                            } finally {
                                bitmap.recycle();
                            }
                            dimensions[0] = width;
                            dimensions[1] = height;
                            saved[0] = target;
                        } catch (Throwable failure) {
                            error[0] = "保存截图失败：" + failure;
                        } finally {
                            if (image != null) {
                                image.close();
                            }
                            done.countDown();
                        }
                    },
                    handler);
            VirtualDisplay display = projection.createVirtualDisplay(
                    "nearby-agent-projection",
                    width,
                    height,
                    density,
                    DisplayManager.VIRTUAL_DISPLAY_FLAG_AUTO_MIRROR,
                    reader.getSurface(),
                    null,
                    handler);
            displayRef[0] = display;
            if (!done.await(8, TimeUnit.SECONDS)) {
                error[0] = "等待屏幕帧超时（8s）";
            }
            if (saved[0] == null) {
                return fail("MediaProjection 截图失败：" + firstNonEmpty(error[0], "未知原因"),
                        "重试一次；若仍失败请授权 Shizuku 使用 screencap");
            }
            JSONObject out = new JSONObject();
            out.put("ok", true);
            out.put("backend", "accessibility");
            out.put("method", "mediaprojection");
            out.put("path", saved[0].getAbsolutePath());
            out.put("bytes", saved[0].length());
            out.put("width", dimensions[0]);
            out.put("height", dimensions[1]);
            out.put("pull", "adb pull " + saved[0].getAbsolutePath());
            return out.toString();
        } catch (Throwable failure) {
            return fail("MediaProjection 异常：" + failure, "重新授权截屏权限后重试");
        } finally {
            try {
                if (displayRef[0] != null) displayRef[0].release();
                if (readerRef[0] != null) readerRef[0].close();
                if (projectionRef[0] != null) projectionRef[0].stop();
            } catch (Throwable ignored) {
                // best effort cleanup
            }
            thread.quitSafely();
        }
    }

    private static Bitmap imageToBitmap(Image image, int width, int height) {
        Image.Plane plane = image.getPlanes()[0];
        ByteBuffer buffer = plane.getBuffer();
        int pixelStride = plane.getPixelStride();
        int rowStride = plane.getRowStride();
        int paddedWidth = width + (rowStride - pixelStride * width) / pixelStride;
        Bitmap padded = Bitmap.createBitmap(paddedWidth, height, Bitmap.Config.ARGB_8888);
        padded.copyPixelsFromBuffer(buffer);
        Bitmap cropped = Bitmap.createBitmap(padded, 0, 0, width, height);
        if (padded != cropped) {
            padded.recycle();
        }
        return cropped;
    }

    private static int[] imageSize(File file) {
        try {
            BitmapFactory.Options options = new BitmapFactory.Options();
            options.inJustDecodeBounds = true;
            BitmapFactory.decodeFile(file.getAbsolutePath(), options);
            if (options.outWidth > 0 && options.outHeight > 0) {
                return new int[] {options.outWidth, options.outHeight};
            }
        } catch (Throwable ignored) {
            // dimensions are informational only
        }
        return null;
    }

    private static boolean screenGranted() {
        boolean stored = context()
                .getSharedPreferences("settings", Context.MODE_PRIVATE)
                .getBoolean("screen_granted", false);
        return stored || ScreenCaptureActivity.hasGrant();
    }

    // ------------------------------------------------------------------
    // apps
    // ------------------------------------------------------------------

    private static String apps(String actionArg, String packageArg, String componentArg, String queryArg) {
        String action = safe(actionArg).toLowerCase();
        String packageName = safe(packageArg);
        String component = safe(componentArg);
        String query = safe(queryArg);
        switch (action) {
            case "list":
                return appsList(query);
            case "start":
                return appsStart(packageName, component);
            case "stop":
                return appsStop(packageName);
            case "foreground":
                return appsForeground();
            default:
                return fail("device_apps 不支持 action=" + action, "可用 list/start/stop/foreground");
        }
    }

    private static String appsList(String query) {
        JSONArray packages = new JSONArray();
        String backend;
        if (shizukuRunning() && shizukuGranted()) {
            backend = "shizuku";
            ShellResult result = shell("pm list packages -3", 20_000);
            if (!result.ok) {
                return fail("pm list packages 失败：" + result.error, shizukuHint());
            }
            for (String line : result.stdout.split("\n")) {
                String name = line.trim();
                if (name.startsWith("package:")) {
                    name = name.substring("package:".length()).trim();
                }
                if (!name.isEmpty() && (query.isEmpty() || name.toLowerCase().contains(query.toLowerCase()))) {
                    packages.put(name);
                }
            }
        } else {
            backend = "accessibility";
            try {
                PackageManager manager = context().getPackageManager();
                for (android.content.pm.PackageInfo info : manager.getInstalledPackages(0)) {
                    String name = info.packageName;
                    if (query.isEmpty() || name.toLowerCase().contains(query.toLowerCase())) {
                        packages.put(name);
                    }
                }
            } catch (Throwable error) {
                return fail("PackageManager 列包失败：" + error,
                        "Android 11+ 需要 QUERY_ALL_PACKAGES 才能在无障碍后端列全部应用；启动 Shizuku 可绕过");
            }
        }
        JSONObject out = new JSONObject();
        try {
            out.put("ok", true);
            out.put("backend", backend);
            out.put("count", packages.length());
            out.put("packages", packages);
            if (query.isEmpty()) {
                out.put("note", "只列第三方应用（-3）；用 query 过滤");
            }
        } catch (Throwable ignored) {
            // primitives only
        }
        return out.toString();
    }

    private static String appsStart(String packageName, String component) {
        String targetComponent = component;
        Intent launch = null;
        try {
            if (targetComponent.isEmpty() && !packageName.isEmpty()) {
                launch = context().getPackageManager().getLaunchIntentForPackage(packageName);
                if (launch == null) {
                    return fail("找不到 " + packageName + " 的启动入口", "用 action=list 确认包名；或改用显式 component");
                }
                targetComponent = launch.getComponent() == null
                        ? "" : launch.getComponent().flattenToString();
            }
        } catch (Throwable error) {
            return fail("解析启动入口失败：" + error, null);
        }
        if (targetComponent.isEmpty()) {
            return fail("device_apps start 需要 package 或 component", null);
        }
        if (shizukuRunning() && shizukuGranted()) {
            ShellResult result = shell("am start -W -n " + shQuote(targetComponent), 25_000);
            if (!result.ok) {
                // Some launchers cannot be started by component; try monkey.
                if (!packageName.isEmpty()) {
                    ShellResult monkey = shell("monkey -p " + shQuote(packageName)
                            + " -c android.intent.category.LAUNCHER 1", 20_000);
                    if (monkey.ok) {
                        return appsStarted("shizuku", "monkey", packageName, targetComponent, monkey.stdout);
                    }
                }
                return fail("am start 失败：" + result.error + "；stderr=" + clip(result.stderr, 300),
                        "核对组件名（package/Activity）；部分应用禁止外部启动");
            }
            return appsStarted("shizuku", "am start", packageName, targetComponent, result.stdout);
        }
        // Accessibility backend: startActivity may be blocked by background
        // launch restrictions; report that clearly instead of pretending.
        try {
            if (launch == null && !packageName.isEmpty()) {
                launch = context().getPackageManager().getLaunchIntentForPackage(packageName);
            }
            if (launch == null && !component.isEmpty()) {
                launch = new Intent(Intent.ACTION_MAIN)
                        .setComponent(ComponentName.unflattenFromString(component));
            }
            if (launch == null) {
                return fail("无法构造启动 Intent", "用显式 component 或启动 Shizuku");
            }
            launch.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK);
            context().startActivity(launch);
            return appsStarted("accessibility", "startActivity", packageName, targetComponent, "");
        } catch (Throwable error) {
            return fail("无障碍后端无法启动应用：" + error,
                    "Android 10+ 限制后台启动 Activity；启动 Shizuku 后用 am start");
        }
    }

    private static String appsStarted(String backend, String method, String pkg, String component, String output) {
        JSONObject out = new JSONObject();
        try {
            out.put("ok", true);
            out.put("backend", backend);
            out.put("method", method);
            if (!pkg.isEmpty()) out.put("package", pkg);
            if (!component.isEmpty()) out.put("component", component);
            if (output != null && !output.trim().isEmpty()) {
                out.put("output", clip(output.trim(), 1200));
            }
        } catch (Throwable ignored) {
            // primitives only
        }
        return out.toString();
    }

    private static String appsStop(String packageName) {
        if (packageName.isEmpty()) {
            return fail("device_apps stop 需要 package", null);
        }
        if (!shizukuRunning() || !shizukuGranted()) {
            return fail("am force-stop 需要 Shizuku", shizukuHint());
        }
        ShellResult result = shell("am force-stop " + shQuote(packageName), 20_000);
        if (!result.ok) {
            return fail("am force-stop 失败：" + result.error, "确认包名正确（device_apps action=list）");
        }
        JSONObject out = new JSONObject();
        try {
            out.put("ok", true);
            out.put("backend", "shizuku");
            out.put("method", "am force-stop");
            out.put("package", packageName);
        } catch (Throwable ignored) {
            // primitives only
        }
        return out.toString();
    }

    private static String appsForeground() {
        if (shizukuRunning() && shizukuGranted()) {
            ShellResult result = shell("dumpsys activity activities | grep -E 'topResumedActivity|mResumedActivity'", 20_000);
            String packageName = "";
            String activity = "";
            String focus = result.stdout;
            Matcher matcher = Pattern.compile("([A-Za-z0-9_.]+)/([A-Za-z0-9_.$]+)").matcher(focus);
            if (matcher.find()) {
                packageName = matcher.group(1);
                activity = matcher.group(2);
            }
            if (packageName.isEmpty()) {
                ShellResult window = shell("dumpsys window | grep -E 'mCurrentFocus|mFocusedApp'", 15_000);
                Matcher other = Pattern.compile("([A-Za-z0-9_.]+)/([A-Za-z0-9_.$]+)").matcher(window.stdout);
                if (other.find()) {
                    packageName = other.group(1);
                    activity = other.group(2);
                }
            }
            if (packageName.isEmpty()) {
                return fail("无法从 dumpsys 解析前台包名", "重试一次；或解锁屏幕后再查");
            }
            JSONObject out = new JSONObject();
            try {
                out.put("ok", true);
                out.put("backend", "shizuku");
                out.put("method", "dumpsys activity");
                out.put("package", packageName);
                if (!activity.isEmpty()) out.put("activity", activity);
            } catch (Throwable ignored) {
                // primitives only
            }
            return out.toString();
        }
        String packageName = NearbyAccessibilityService.currentPackage();
        if (packageName == null || packageName.isEmpty()) {
            return fail("无障碍服务没有记录到前台包名", "开启无障碍服务；或启动 Shizuku 用 dumpsys 查询");
        }
        JSONObject out = new JSONObject();
        try {
            out.put("ok", true);
            out.put("backend", "accessibility");
            out.put("method", "a11y window-state");
            out.put("package", packageName);
        } catch (Throwable ignored) {
            // primitives only
        }
        return out.toString();
    }

    // ------------------------------------------------------------------
    // notifications
    // ------------------------------------------------------------------

    private static String notificationsShell(String limitArg) {
        if (!shizukuRunning() || !shizukuGranted()) {
            return fail("dumpsys notification 需要 Shizuku", shizukuHint());
        }
        int limit = clampInt(limitArg, 10, 1, 30);
        ShellResult result = shell("dumpsys notification --noredact", 25_000);
        if (!result.ok) {
            return fail("dumpsys notification 失败：" + result.error,
                    "部分 ROM 不支持 --noredact；可改用无障碍通知监听");
        }
        JSONArray records = new JSONArray();
        String pkg = null;
        String title = "";
        String body = "";
        boolean big = false;
        String when = "";
        String[] lines = result.stdout.split("\n");
        for (String line : lines) {
            String trimmed = line.trim();
            if (trimmed.contains("NotificationRecord(")) {
                if (pkg != null) {
                    addNotification(records, pkg, title, body, when);
                }
                pkg = null;
                title = "";
                body = "";
                big = false;
                when = "";
                Matcher matcher = Pattern.compile("pkg=([A-Za-z0-9_.]+)").matcher(trimmed);
                if (matcher.find()) {
                    pkg = matcher.group(1);
                }
                continue;
            }
            if (pkg == null) {
                continue;
            }
            if (trimmed.contains("android.title=")) {
                title = notificationField(trimmed);
            } else if (trimmed.contains("android.bigText=")) {
                body = notificationField(trimmed);
                big = true;
            } else if (trimmed.contains("android.text=") && !big) {
                body = notificationField(trimmed);
            } else if (trimmed.contains("when=")) {
                Matcher matcher = Pattern.compile("when=(\\d+)").matcher(trimmed);
                if (matcher.find()) {
                    when = matcher.group(1);
                }
            }
        }
        if (pkg != null) {
            addNotification(records, pkg, title, body, when);
        }
        JSONArray limited = new JSONArray();
        for (int index = 0; index < records.length() && index < limit; index++) {
            limited.put(records.opt(index));
        }
        JSONObject out = new JSONObject();
        try {
            out.put("ok", true);
            out.put("backend", "shizuku");
            out.put("source", "dumpsys notification");
            out.put("count", limited.length());
            out.put("notifications", limited);
            if (limited.length() == 0) {
                out.put("note", "当前没有可解析的通知，或系统缓冲已清空");
            }
        } catch (Throwable ignored) {
            // primitives only
        }
        return out.toString();
    }

    private static void addNotification(JSONArray records, String pkg, String title, String body, String when) {
        try {
            JSONObject item = new JSONObject();
            item.put("package", pkg);
            if (title != null && !title.isEmpty()) item.put("title", title);
            if (body != null && !body.isEmpty()) item.put("text", body);
            if (when != null && !when.isEmpty()) item.put("when", when);
            records.put(item);
        } catch (Throwable ignored) {
            // skip malformed record
        }
    }

    private static String notificationField(String line) {
        int index = line.indexOf('=');
        if (index < 0) {
            return "";
        }
        String value = line.substring(index + 1).trim();
        if (value.startsWith("String (")) {
            int end = value.lastIndexOf(')');
            value = end > 8 ? value.substring(8, end) : value;
        }
        if (value.length() >= 2 && value.startsWith("\"") && value.endsWith("\"")) {
            value = value.substring(1, value.length() - 1);
        }
        return value.trim();
    }

    private static String notificationsA11y(String limitArg) {
        int limit = clampInt(limitArg, 10, 1, 30);
        try {
            List<JSONObject> recent = AgentNotificationListener.recent(context());
            JSONArray items = new JSONArray();
            for (int index = 0; index < recent.size() && index < limit; index++) {
                items.put(recent.get(index));
            }
            JSONObject out = new JSONObject();
            out.put("ok", true);
            out.put("backend", "accessibility");
            out.put("source", "notification-listener");
            out.put("count", items.length());
            out.put("notifications", items);
            if (items.length() == 0) {
                out.put("note", "通知监听缓存为空；需要在「设置 → 通知」开启通知访问权限，或启动 Shizuku");
            }
            return out.toString();
        } catch (Throwable error) {
            return fail("读取通知监听缓存失败：" + error,
                    "开启通知访问权限（设置 → 通知访问）；或启动 Shizuku");
        }
    }

    // ------------------------------------------------------------------
    // intents
    // ------------------------------------------------------------------

    private static String intentShell(String action, String uri, String component) {
        if (safe(action).isEmpty()) {
            return fail("device_intent 需要 action", null);
        }
        if (!shizukuRunning() || !shizukuGranted()) {
            return fail("am start 需要 Shizuku", shizukuHint());
        }
        StringBuilder command = new StringBuilder("am start -W -a ").append(shQuote(action));
        if (!safe(uri).isEmpty()) {
            command.append(" -d ").append(shQuote(uri));
        }
        if (!safe(component).isEmpty()) {
            command.append(" -n ").append(shQuote(component));
        }
        ShellResult result = shell(command.toString(), 25_000);
        if (!result.ok) {
            return fail("am start 失败：" + result.error + "；stderr=" + clip(result.stderr, 300),
                    "核对 action/uri/component；显式启动可直接用 device_apps(action=start)");
        }
        JSONObject out = new JSONObject();
        try {
            out.put("ok", true);
            out.put("backend", "shizuku");
            out.put("method", "am start");
            out.put("action", action);
            if (!safe(uri).isEmpty()) out.put("uri", uri);
            if (!safe(component).isEmpty()) out.put("component", component);
            out.put("output", clip(result.stdout.trim(), 1200));
        } catch (Throwable ignored) {
            // primitives only
        }
        return out.toString();
    }

    private static String intentApp(String action, String uri, String component) {
        if (safe(action).isEmpty()) {
            return fail("device_intent 需要 action", null);
        }
        try {
            Intent intent = new Intent(action);
            if (!safe(uri).isEmpty()) {
                intent.setData(android.net.Uri.parse(uri));
            }
            if (!safe(component).isEmpty()) {
                ComponentName name = ComponentName.unflattenFromString(component);
                if (name == null) {
                    return fail("component 格式不对：" + component, "使用 package/Class 形式");
                }
                intent.setComponent(name);
            }
            intent.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK);
            context().startActivity(intent);
            JSONObject out = new JSONObject();
            out.put("ok", true);
            out.put("backend", "accessibility");
            out.put("method", "startActivity");
            out.put("action", action);
            if (!safe(uri).isEmpty()) out.put("uri", uri);
            return out.toString();
        } catch (Throwable error) {
            return fail("startActivity 失败：" + error,
                    "Android 10+ 限制后台启动 Activity；启动 Shizuku 后用 am start");
        }
    }

    // ------------------------------------------------------------------
    // accessibility helpers
    // ------------------------------------------------------------------

    private static AccessibilityNodeInfo root() {
        NearbyAccessibilityService service = NearbyAccessibilityService.get();
        return service == null ? null : service.getRootInActiveWindow();
    }

    private static void walk(AccessibilityNodeInfo node, int depth, JSONArray out, int[] count) {
        if (node == null || count[0] >= MAX_NODES) {
            return;
        }
        try {
            JSONObject item = new JSONObject();
            Rect bounds = new Rect();
            node.getBoundsInScreen(bounds);
            item.put("depth", depth);
            item.put("class", String.valueOf(node.getClassName()));
            if (node.getText() != null) {
                item.put("text", node.getText().toString());
            }
            if (node.getContentDescription() != null) {
                item.put("desc", node.getContentDescription().toString());
            }
            if (node.getViewIdResourceName() != null) {
                item.put("id", node.getViewIdResourceName());
            }
            item.put("clickable", node.isClickable());
            item.put("editable", node.isEditable());
            item.put("bounds", bounds.flattenToString());
            out.put(item);
            count[0]++;
        } catch (Throwable ignored) {
            // Skip malformed nodes instead of aborting the whole dump.
        }
        for (int index = 0; index < node.getChildCount() && count[0] < MAX_NODES; index++) {
            walk(node.getChild(index), depth + 1, out, count);
        }
    }

    /**
     * Trimmed walk with node ids, matching the XML path's output shape. Called
     * with a mutable counter so `nodeId` stays stable for the whole dump.
     */
    private static void walkTree(
            AccessibilityNodeInfo node,
            int depth,
            JSONArray out,
            int[] count,
            int maxNodes,
            List<UiNode> cache) {
        if (node == null || out.length() >= maxNodes || count[0] >= MAX_NODES) {
            return;
        }
        try {
            Rect bounds = new Rect();
            node.getBoundsInScreen(bounds);
            String text = node.getText() == null ? "" : node.getText().toString();
            String desc = node.getContentDescription() == null ? "" : node.getContentDescription().toString();
            String id = node.getViewIdResourceName() == null ? "" : node.getViewIdResourceName();
            String cls = shortClass(String.valueOf(node.getClassName()));
            boolean clickable = node.isClickable();
            boolean scrollable = node.isScrollable();
            boolean editable = node.isEditable();
            boolean informative = !text.isEmpty()
                    || !desc.isEmpty()
                    || !id.isEmpty()
                    || clickable
                    || scrollable
                    || editable;
            if (informative) {
                String nodeId = "n" + out.length();
                JSONObject item = new JSONObject();
                item.put("nodeId", nodeId);
                if (!text.isEmpty()) item.put("text", text);
                if (!desc.isEmpty()) item.put("desc", desc);
                if (!id.isEmpty()) item.put("id", id);
                item.put("cls", cls);
                item.put("bounds", new JSONArray().put(bounds.left).put(bounds.top).put(bounds.right).put(bounds.bottom));
                item.put("clickable", clickable);
                item.put("scrollable", scrollable);
                if (editable) item.put("editable", true);
                out.put(item);
                cache.add(new UiNode(nodeId, bounds.left, bounds.top, bounds.right, bounds.bottom));
            }
            count[0]++;
        } catch (Throwable ignored) {
            // Skip malformed nodes.
        }
        for (int index = 0; index < node.getChildCount() && out.length() < maxNodes; index++) {
            walkTree(node.getChild(index), depth + 1, out, count, maxNodes, cache);
        }
    }

    private static void find(
            AccessibilityNodeInfo node, String text, String id, List<AccessibilityNodeInfo> out) {
        if (node == null) {
            return;
        }
        CharSequence nodeText = node.getText();
        CharSequence description = node.getContentDescription();
        boolean textMatch = false;
        if (!text.isEmpty()) {
            textMatch = (nodeText != null && nodeText.toString().contains(text))
                    || (description != null && description.toString().contains(text));
        }
        boolean idMatch = !id.isEmpty()
                && node.getViewIdResourceName() != null
                && node.getViewIdResourceName().endsWith(id);
        if ((!text.isEmpty() && textMatch) || (!id.isEmpty() && idMatch)) {
            out.add(node);
        }
        for (int index = 0; index < node.getChildCount(); index++) {
            find(node.getChild(index), text, id, out);
        }
    }

    private static AccessibilityNodeInfo firstEditable(AccessibilityNodeInfo node) {
        if (node == null) {
            return null;
        }
        if (node.isEditable()) {
            return node;
        }
        for (int index = 0; index < node.getChildCount(); index++) {
            AccessibilityNodeInfo found = firstEditable(node.getChild(index));
            if (found != null) {
                return found;
            }
        }
        return null;
    }

    /** Deepest clickable node containing the point, or its closest clickable ancestor. */
    private static AccessibilityNodeInfo clickableAt(AccessibilityNodeInfo node, int x, int y) {
        if (node == null) {
            return null;
        }
        Rect bounds = new Rect();
        node.getBoundsInScreen(bounds);
        if (!bounds.contains(x, y)) {
            return null;
        }
        for (int index = node.getChildCount() - 1; index >= 0; index--) {
            AccessibilityNodeInfo found = clickableAt(node.getChild(index), x, y);
            if (found != null) {
                return found;
            }
        }
        if (node.isClickable()) {
            return node;
        }
        AccessibilityNodeInfo parent = node.getParent();
        while (parent != null && !parent.isClickable()) {
            parent = parent.getParent();
        }
        return parent;
    }

    public static String uiClick(String selectorJson) {
        JSONObject out = new JSONObject();
        try {
            AccessibilityNodeInfo root = root();
            if (root == null) {
                return fail(out, "无障碍服务未连接");
            }
            JSONObject selector = new JSONObject(selectorJson);
            String text = selector.optString("text", "");
            String id = selector.optString("id", "");
            int index = selector.optInt("index", 0);
            List<AccessibilityNodeInfo> matches = new ArrayList<>();
            find(root, text, id, matches);
            if (matches.isEmpty()) {
                return fail(out, "没有匹配的节点");
            }
            AccessibilityNodeInfo node = matches.get(Math.max(0, Math.min(index, matches.size() - 1)));
            AccessibilityNodeInfo clickable = node;
            while (clickable != null && !clickable.isClickable()) {
                clickable = clickable.getParent();
            }
            if (clickable == null) {
                clickable = node;
            }
            boolean clicked = clickable.performAction(AccessibilityNodeInfo.ACTION_CLICK);
            out.put("ok", clicked);
            out.put("matched", matches.size());
            if (!clicked) {
                out.put("error", "节点不可点击");
            }
            return out.toString();
        } catch (Throwable error) {
            return fail(out, String.valueOf(error.getMessage()));
        }
    }

    public static String uiType(String text) {
        JSONObject out = new JSONObject();
        try {
            AccessibilityNodeInfo root = root();
            if (root == null) {
                return fail(out, "无障碍服务未连接");
            }
            AccessibilityNodeInfo target = root.findFocus(AccessibilityNodeInfo.FOCUS_INPUT);
            if (target == null) {
                target = firstEditable(root);
            }
            if (target == null) {
                return fail(out, "找不到输入框");
            }
            Bundle arguments = new Bundle();
            arguments.putCharSequence(
                    AccessibilityNodeInfo.ACTION_ARGUMENT_SET_TEXT_CHARSEQUENCE, text);
            boolean ok = target.performAction(AccessibilityNodeInfo.ACTION_SET_TEXT, arguments);
            out.put("ok", ok);
            if (!ok) {
                out.put("error", "输入框拒绝写入");
            }
            return out.toString();
        } catch (Throwable error) {
            return fail(out, String.valueOf(error.getMessage()));
        }
    }

    // ------------------------------------------------------------------
    // internals
    // ------------------------------------------------------------------

    /**
     * `Shizuku.newProcess` is private in the 13.x facade; the method still
     * exists and works from the same class loader, so call it reflectively.
     */
    private static Process newProcess(String[] command) throws Exception {
        java.lang.reflect.Method method = Shizuku.class.getDeclaredMethod(
                "newProcess", String[].class, String[].class, String.class);
        method.setAccessible(true);
        return (Process) method.invoke(null, command, null, null);
    }

    private static String fail(JSONObject out, String message) {
        try {
            out.put("ok", false);
            out.put("error", message == null ? "unknown" : message);
        } catch (Throwable ignored) {
            // JSONObject.put(String, Object) does not throw for strings.
        }
        return out.toString();
    }

    private static String fail(String message, String hint) {
        JSONObject out = new JSONObject();
        try {
            out.put("ok", false);
            out.put("error", message == null ? "unknown" : message);
            if (hint != null && !hint.isEmpty()) {
                out.put("hint", hint);
            }
        } catch (Throwable ignored) {
            // strings only
        }
        return out.toString();
    }

    private static String okMessage(String key, String value) {
        JSONObject out = new JSONObject();
        try {
            out.put("ok", true);
            out.put(key, value);
        } catch (Throwable ignored) {
            // strings only
        }
        return out.toString();
    }

    private static Thread pump(InputStream input, ByteArrayOutputStream sink) {
        return new Thread(() -> {
            byte[] buffer = new byte[8192];
            try (InputStream stream = input) {
                int read;
                while ((read = stream.read(buffer)) > 0) {
                    if (sink.size() < MAX_OUTPUT) {
                        sink.write(buffer, 0, read);
                    }
                }
            } catch (Exception ignored) {
                // Stream closes when the process exits.
            }
        });
    }

    private static String text(ByteArrayOutputStream sink) {
        return new String(sink.toByteArray(), StandardCharsets.UTF_8);
    }

    private static Context context() {
        Context context = appContext;
        if (context == null) {
            throw new IllegalStateException("设备桥上下文未初始化（NearbyApp.onCreate 未执行）");
        }
        return context;
    }

    private static File externalFilesDir() {
        File dir = context().getExternalFilesDir(null);
        return dir == null ? context().getFilesDir() : dir;
    }

    private static String readTextFile(File file) {
        try {
            byte[] bytes = new byte[(int) Math.min(file.length(), 2_000_000)];
            try (InputStream in = new java.io.FileInputStream(file)) {
                int read = 0;
                while (read < bytes.length) {
                    int step = in.read(bytes, read, bytes.length - read);
                    if (step <= 0) {
                        break;
                    }
                    read += step;
                }
                return new String(bytes, 0, read, StandardCharsets.UTF_8);
            }
        } catch (Throwable error) {
            Log.w(TAG, "cannot read " + file, error);
            return null;
        }
    }

    private static String extractXml(String raw) {
        if (raw == null) {
            return null;
        }
        int start = raw.indexOf("<hierarchy");
        if (start < 0) {
            start = raw.indexOf("<?xml");
        }
        if (start < 0) {
            return null;
        }
        int end = raw.indexOf("</hierarchy>", start);
        if (end >= 0) {
            return raw.substring(start, end + "</hierarchy>".length());
        }
        return raw.substring(start);
    }

    private static int[] parseBounds(String raw) {
        if (raw == null) {
            return null;
        }
        Matcher matcher = Pattern.compile("\\[(-?\\d+),(-?\\d+)\\]\\[(-?\\d+),(-?\\d+)\\]").matcher(raw);
        if (!matcher.find()) {
            return null;
        }
        try {
            return new int[] {
                Integer.parseInt(matcher.group(1)),
                Integer.parseInt(matcher.group(2)),
                Integer.parseInt(matcher.group(3)),
                Integer.parseInt(matcher.group(4))
            };
        } catch (NumberFormatException error) {
            return null;
        }
    }

    private static boolean isAscii(String text) {
        for (int index = 0; index < text.length(); index++) {
            if (text.charAt(index) > 0x7f) {
                return false;
            }
        }
        return true;
    }

    private static boolean saneCoordinate(int value) {
        return value >= 0 && value <= 20_000;
    }

    private static String shQuote(String value) {
        return "'" + value.replace("'", "'\\''") + "'";
    }

    private static String safe(String value) {
        return value == null ? "" : value.trim();
    }

    private static String shortClass(String raw) {
        if (raw == null || raw.isEmpty() || "null".equals(raw)) {
            return "";
        }
        int index = raw.lastIndexOf('.');
        return index >= 0 && index + 1 < raw.length() ? raw.substring(index + 1) : raw;
    }

    private static String sanitizeName(String raw) {
        String value = safe(raw);
        StringBuilder out = new StringBuilder();
        for (int index = 0; index < value.length() && out.length() < 40; index++) {
            char ch = value.charAt(index);
            if ((ch >= 'a' && ch <= 'z') || (ch >= 'A' && ch <= 'Z') || (ch >= '0' && ch <= '9')
                    || ch == '_' || ch == '-') {
                out.append(ch);
            }
        }
        return out.length() == 0 ? "shot" : out.toString();
    }

    private static Integer parseInt(String raw) {
        try {
            return Integer.parseInt(safe(raw));
        } catch (NumberFormatException error) {
            return null;
        }
    }

    private static int clampInt(String raw, int fallback, int min, int max) {
        Integer value = parseInt(raw);
        if (value == null) {
            return fallback;
        }
        return Math.max(min, Math.min(max, value));
    }

    private static String firstNonEmpty(String... values) {
        for (String value : values) {
            if (value != null && !value.isEmpty()) {
                return value;
            }
        }
        return "";
    }

    private static String clip(String text, int max) {
        if (text == null) {
            return "";
        }
        String flat = text.replace('\n', ' ').replace('\r', ' ').trim();
        return flat.length() <= max ? flat : flat.substring(0, max) + "…";
    }

    private static void sleep(long millis) {
        try {
            Thread.sleep(millis);
        } catch (InterruptedException ignored) {
            Thread.currentThread().interrupt();
        }
    }
}
