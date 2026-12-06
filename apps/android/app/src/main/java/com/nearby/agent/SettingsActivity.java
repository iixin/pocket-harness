package com.nearby.agent;

import android.Manifest;
import android.app.Activity;
import android.app.AlertDialog;
import android.content.ClipData;
import android.content.ClipboardManager;
import android.content.Intent;
import android.content.pm.PackageManager;
import android.graphics.Bitmap;
import android.graphics.Typeface;
import android.graphics.drawable.ColorDrawable;
import android.graphics.drawable.GradientDrawable;
import android.net.Uri;
import android.os.Build;
import android.os.Bundle;
import android.os.Handler;
import android.os.Looper;
import android.os.PowerManager;
import android.provider.Settings;
import android.text.InputType;
import android.text.TextUtils;
import android.text.method.PasswordTransformationMethod;
import android.util.Log;
import android.util.TypedValue;
import android.view.Gravity;
import android.view.View;
import android.view.ViewGroup;
import android.view.WindowManager;
import android.widget.EditText;
import android.widget.ImageView;
import android.widget.LinearLayout;
import android.widget.ScrollView;
import android.widget.Switch;
import android.widget.TextView;
import android.widget.Toast;

import org.json.JSONArray;
import org.json.JSONObject;

import com.google.zxing.BarcodeFormat;
import com.google.zxing.EncodeHintType;
import com.google.zxing.common.BitMatrix;
import com.google.zxing.qrcode.QRCodeWriter;
import com.google.zxing.qrcode.decoder.ErrorCorrectionLevel;

import java.io.File;
import java.io.FileOutputStream;
import java.io.InputStream;
import java.io.OutputStream;
import java.net.HttpURLConnection;
import java.net.URL;
import java.nio.charset.StandardCharsets;
import java.util.EnumMap;
import java.util.Map;

import com.nearby.agent.core.DeviceHost;
import com.nearby.agent.rhost.RustHostManager;

import java.util.Locale;

/** Native settings: a small index page with focused sub-pages. */
public class SettingsActivity extends Activity {
    /** adb command that starts the Shizuku server (shown when it is not running). */
    private static final String SHIZUKU_START_COMMAND =
            "adb shell sh /storage/emulated/0/Android/data/moe.shizuku.privileged.api/start.sh";

    private static final String TAG = "SettingsActivity";
    /**
     * Port of the phone-side distribution listener baked into the Rust Host
     * (`crates/crates/host/src/dist.rs`, override with {@code DSH_DIST_BIND}).
     * It binds {@code 0.0.0.0} so a mesh peer can reach it.
     */
    private static final int DIST_PORT = 17875;
    /** Same route the dist listener answers; used as a loopback liveness probe. */
    private static final String DIST_HEALTH_URL = "http://127.0.0.1:" + DIST_PORT + "/__host/health";
    /** EasyTier's Android client; opened when the mesh is not up yet. */
    private static final String EASYTIER_PACKAGE = "com.kkrainbow.easytier";

    private enum Page {
        MODEL,
        MACHINES,
        NOTIFICATIONS,
        OVERLAY,
        DEVICE,
        PERMISSIONS,
        APPEARANCE,
        INSTALL,
        ABOUT
    }

    private int BG;
    private int PANEL;
    private int ACCENT;
    private int TEXT;
    private int TEXT_DIM;
    private int LINE;
    private ThemeManager.Palette palette;
    private Page page;

    private EditText keyField;
    private TextView status;

    // 远程电脑（SSH）页面的表单状态；明文密钥/口令从不写入视图。
    private EditText machineNameField;
    private EditText machineUserField;
    private EditText machineKeyRefField;
    private EditText machineHostsField;
    private EditText machinePassphraseField;
    private EditText machinePasswordField;
    private int machineEditIndex = -1;

    private String storedKey = "";
    private Switch meshSwitch;
    private Switch hostSwitch;
    private TextView hostStatusView;
    private TextView hostUnpairView;

    // 「给新电脑安装」页面：地址、同一个 6 位码、分发端点探活与二维码。
    private TextView installUrlView;
    private TextView installBundleView;
    private TextView installCodeView;
    private TextView installServiceView;
    private TextView installServiceHint;
    private ImageView installQrView;
    private boolean installProbeRunning;
    private final Handler pairHandler = new Handler(Looper.getMainLooper());
    private final Runnable pairTick =
            new Runnable() {
                @Override
                public void run() {
                    if (isFinishing()) {
                        return;
                    }
                    if (page == null) {
                        refreshHostPairedRow();
                    } else if (page == Page.INSTALL) {
                        refreshInstallCodeRow();
                    }
                    if (page == null || page == Page.INSTALL) {
                        pairHandler.postDelayed(this, 3000);
                    }
                }
            };

    @Override
    protected void onCreate(Bundle state) {
        ThemeManager.applyDialog(this);
        palette = ThemeManager.palette(this);
        BG = palette.bg;
        PANEL = palette.panel;
        ACCENT = palette.accent;
        TEXT = palette.text;
        TEXT_DIM = palette.dim;
        LINE = palette.line;
        super.onCreate(state);
        getWindow().setDimAmount(0f);
        WindowManager.LayoutParams params = getWindow().getAttributes();
        params.width = WindowManager.LayoutParams.MATCH_PARENT;
        params.height = WindowManager.LayoutParams.MATCH_PARENT;
        params.gravity = Gravity.CENTER;
        getWindow().setAttributes(params);
        getWindow().setBackgroundDrawable(new ColorDrawable(BG));
        showHome();
    }

    @Override
    public void onWindowFocusChanged(boolean hasFocus) {
        super.onWindowFocusChanged(hasFocus);
        if (hasFocus && palette != null) {
            ThemeManager.applyBars(this, palette);
        }
    }

    private void showHome() {
        page = null;
        meshSwitch = null;
        hostSwitch = null;
        hostStatusView = null;
        hostUnpairView = null;
        installUrlView = null;
        installBundleView = null;
        installCodeView = null;
        installServiceView = null;
        installServiceHint = null;
        installQrView = null;
        LinearLayout content = page("设置", false);
        TextView sub = text("本机 Host · 版本 " + BuildConfig.VERSION_NAME, 12, TEXT_DIM);
        sub.setPadding(0, 0, 0, dp(14));
        content.addView(sub);

        JSONObject config = SettingsStore.load(this);

        groupTitle(content, "连接");
        LinearLayout connection = group();
        addRow(connection, "模型与连接",
                SettingsStore.FIXED_MODEL + " · DeepSeek 官方",
                v -> showSection(Page.MODEL));
        divider(connection);
        JSONArray machines = config.optJSONArray("sshMachines");
        int machineCount = machines == null ? 0 : machines.length();
        addRow(connection, "远程电脑（SSH）",
                machineCount == 0 ? "未配置" : "已配置 " + machineCount + " 台",
                v -> showSection(Page.MACHINES));
        divider(connection);
        boolean meshOn = config.optBoolean("meshEnabled", false);
        meshSwitch = addSwitchRow(
                connection,
                "允许电脑连接（EasyTier）",
                meshSummary(meshOn),
                meshOn,
                v -> toggleMesh());

        content.addView(connection);

        // ---- 本机 Host（官方界面）: the new path ----
        // The Rust Host is the only issuer of the 6-digit code: mesh pairing,
        // the phone's official UI and `/dist/bundle.tgz` all use this one code.
        groupTitle(content, "本机 Host（官方界面）");
        LinearLayout hostGroup = group();
        boolean hostOn = config.optBoolean("rhostEnabled", false);
        hostSwitch = addSwitchRow(
                hostGroup,
                "启用本机 Host",
                hostOn ? "App 内运行 DSH Host，启动后加载官方界面" : "未启用 · 官方界面无法加载",
                hostOn,
                v -> toggleHost());
        divider(hostGroup);
        hostStatusView = addRow(
                hostGroup,
                "Host 状态",
                hostOn ? "读取中…" : "未启用",
                v -> refreshHostRows());
        divider(hostGroup);
        hostUnpairView = addRow(
                hostGroup,
                "解除配对所有设备",
                "读取中…",
                v -> confirmResetPairing());
        content.addView(hostGroup);
        refreshHostRows();

        // 「给新电脑安装」是**分发桌面插件包**，与设备配对无关；不要把入口
        // 放在 Host/配对分组里，否则用户会以为装插件=配对。
        groupTitle(content, "分发桌面插件包");
        LinearLayout distGroup = group();
        addRow(
                distGroup,
                "给新电脑安装",
                "只分发桌面插件包 · 与设备配对无关",
                v -> showSection(Page.INSTALL));
        content.addView(distGroup);

        groupTitle(content, "交互");
        LinearLayout interaction = group();
        addRow(interaction, "通知", AgentNotificationListener.isEnabled(this) ? "已开" : "已关",
                v -> showSection(Page.NOTIFICATIONS));
        divider(interaction);
        addRow(interaction, "悬浮球", OverlayBubbleService.isEnabled(this) ? "已开" : "已关",
                v -> showSection(Page.OVERLAY));
        content.addView(interaction);

        groupTitle(content, "系统");
        LinearLayout system = group();
        addRow(system, "设备操控", deviceSummary(),
                v -> showSection(Page.DEVICE));
        divider(system);
        addRow(system, "权限与后台", permissionSummary(),
                v -> showSection(Page.PERMISSIONS));
        divider(system);
        addRow(system, "外观", themeLabel(ThemeManager.mode(this)),
                v -> showSection(Page.APPEARANCE));
        divider(system);
        addRow(system, "关于", "版本 " + BuildConfig.VERSION_NAME,
                v -> showSection(Page.ABOUT));
        content.addView(system);
        startPairPolling();
    }

    private void showSection(Page target) {
        page = target;
        switch (target) {
            case MODEL:
                showModelPage();
                break;
            case MACHINES:
                showMachinesPage();
                break;
            case NOTIFICATIONS:
                showNotificationsPage();
                break;
            case OVERLAY:
                showOverlayPage();
                break;
            case DEVICE:
                showDevicePage();
                break;
            case PERMISSIONS:
                showPermissionsPage();
                break;
            case APPEARANCE:
                showAppearancePage();
                break;
            case INSTALL:
                showInstallPage();
                break;
            case ABOUT:
                showAboutPage();
                break;
            default:
                showHome();
        }
    }

    /**
     * 「给新电脑安装」: everything a person holding this phone needs in order to
     * install the desktop plugin on a new computer.
     *
     * <p>The phone is the distributor: the Rust Host serves the bundle packed
     * into the APK. This page only surfaces the existing endpoints —
     * {@code http://<mesh-ip>:17875/} (the index page), {@code /dist/install.md}
     * and the Bearer-protected {@code /dist/bundle.tgz} — plus the one 6-digit
     * code the Host already issues, which is the same code as 「本机 Host」.
     * The code is only ever drawn on screen; nothing here logs it.
     */
    private void showInstallPage() {
        LinearLayout content = page("给新电脑安装", true);
        String meshIp = MeshAddress.detectBind();
        final boolean meshUp = !meshIp.isEmpty();
        final boolean meshListener = SettingsStore.load(this).optBoolean("meshEnabled", false);
        final String url = meshUp ? "http://" + meshIp + ":" + DIST_PORT + "/" : "";
        final String bundleUrl = meshUp ? url + "dist/bundle.tgz" : "";

        TextView intro = text(
                "这是把本 App 内置的 dsh-mobile-bridge 桌面插件包分发给一台新电脑，"
                        + "与设备配对无关。配对和「允许控制」在手机「设备」面板里单独设置，"
                        + "不需要回到本页。全程不需要外网。",
                12, TEXT_DIM);
        intro.setPadding(0, 0, 0, dp(4));
        content.addView(intro);

        // 1. 地址：mesh 地址下的安装页 URL + bundle 端点 host:port
        groupTitle(content, "地址");
        LinearLayout addressGroup = group();
        installUrlView = addRow(
                addressGroup, "安装页地址", meshUp ? url : "EasyTier 未连接", null);
        divider(addressGroup);
        installBundleView = addRow(
                addressGroup,
                "Bundle 端点",
                meshUp ? meshIp + ":" + DIST_PORT + " · /dist/bundle.tgz" : "EasyTier 未连接",
                null);
        divider(addressGroup);
        actionRow(addressGroup, "复制安装地址", ACCENT, v -> copyInstallUrl());
        content.addView(addressGroup);

        if (!meshUp || !meshListener) {
            LinearLayout meshActions = group();
            actionRow(
                    meshActions,
                    meshUp ? "开启电脑连接（EasyTier）" : "一键开启 EasyTier 连接",
                    ACCENT,
                    v -> enableMeshForInstall());
            content.addView(meshActions);
            TextView meshNote = text(
                    meshUp
                            ? "mesh 地址已就绪，但手机上的 mesh 监听未开启，桌面「设备」可能扫不到本机；点上面开启即可。"
                            : "EasyTier 未连接：点上面的一键开启会打开 EasyTier 客户端并开启本机监听，"
                                    + "连上后本页会自动刷新出地址。",
                    12, TEXT_DIM);
            meshNote.setPadding(dp(16), dp(6), dp(16), 0);
            content.addView(meshNote);
        }

        // 2. 配对码：只读 Host 已发布的那个码
        groupTitle(content, "配对码");
        LinearLayout codeGroup = group();
        installCodeView = addRow(codeGroup, "6 位配对码", "读取中…", v -> refreshInstallRows());
        divider(codeGroup);
        TextView codeNote = text(
                "下载 bundle 需要这个 Bearer 码（与「本机 Host」同一个）。"
                        + "它只用于分发插件包，跟设备配对、跟「允许它控制我」都无关；"
                        + "每 10 分钟轮换一次。本页不会把码写进日志。",
                12, TEXT_DIM);
        codeNote.setPadding(dp(16), dp(8), dp(16), dp(10));
        codeGroup.addView(codeNote);
        content.addView(codeGroup);

        // 3. 三步说明
        groupTitle(content, "三步装到新电脑");
        LinearLayout stepsCard = group();
        TextView steps = text(
                "1. 在电脑上打开 " + (meshUp ? url : "上面的安装地址")
                        + "（电脑也要在同一个 EasyTier mesh 里），或直接用电脑浏览器扫下面的二维码。\n\n"
                        + "2. 照页面 /dist/install.md 里的命令拉取并安装：\n"
                        + (meshUp
                                ? "   curl.exe -fL -H \"Authorization: Bearer <配对码>\" -o dsh-mobile-bridge.tgz "
                                        + bundleUrl + "\n"
                                : "   （地址连通后这里会显示完整命令）\n")
                        + "   dsh plugin --profile desktop add ./dsh-mobile-bridge.tgz\n"
                        + "   安装前先完全退出 DSH 桌面端。\n\n"
                        + "3. 重启 DSH 桌面端，插件即生效。设备配对与访问控制是另一件事："
                        + "在手机「设备」面板里完成，不必回到本页。",
                12, TEXT);
        steps.setTextIsSelectable(true);
        steps.setLineSpacing(dp(1), 1f);
        steps.setPadding(dp(16), dp(14), dp(16), dp(14));
        stepsCard.addView(steps);
        content.addView(stepsCard);

        // 5. 二维码：纯 Java zxing-core，只编码这个 URL
        if (meshUp) {
            groupTitle(content, "二维码");
            LinearLayout qrCard = group();
            installQrView = new ImageView(this);
            installQrView.setAdjustViewBounds(true);
            installQrView.setScaleType(ImageView.ScaleType.FIT_CENTER);
            GradientDrawable qrBackground = new GradientDrawable();
            qrBackground.setColor(0xFFFFFFFF);
            qrBackground.setCornerRadius(dp(12));
            qrBackground.setStroke(dp(1), LINE);
            installQrView.setBackground(qrBackground);
            installQrView.setPadding(dp(12), dp(12), dp(12), dp(12));
            LinearLayout.LayoutParams qrParams =
                    new LinearLayout.LayoutParams(dp(220), dp(220));
            qrParams.gravity = Gravity.CENTER_HORIZONTAL;
            qrParams.topMargin = dp(14);
            qrCard.addView(installQrView, qrParams);
            TextView qrHint = text("用电脑浏览器 / 相机扫，打开的就是 " + url, 12, TEXT_DIM);
            qrHint.setGravity(Gravity.CENTER);
            qrHint.setPadding(dp(16), dp(4), dp(16), dp(12));
            qrCard.addView(qrHint);
            content.addView(qrCard);
            renderInstallQr(url);
        }

        // 6. 分发端点是否真的在监听（端口没起来时的明确错误）
        groupTitle(content, "服务状态");
        LinearLayout serviceGroup = group();
        installServiceView = addRow(
                serviceGroup, "分发包端点", "检查中…", v -> refreshInstallRows());
        divider(serviceGroup);
        actionRow(serviceGroup, "检查本机 Host 开关", TEXT_DIM, v -> openHostSwitch());
        content.addView(serviceGroup);
        installServiceHint = text("", 12, 0xFFD93025);
        installServiceHint.setPadding(dp(16), dp(6), dp(16), 0);
        installServiceHint.setVisibility(View.GONE);
        content.addView(installServiceHint);

        refreshInstallRows();
        startPairPolling();
    }

    /** Reads the live code (same source as 「本机 Host」) and probes port 17875. */
    private void refreshInstallRows() {
        if (installCodeView == null && installServiceView == null) {
            return;
        }
        if (installProbeRunning) {
            return;
        }
        installProbeRunning = true;
        final boolean hostEnabled = RustHostManager.enabled(this);
        new Thread(
                        () -> {
                            String codeText = hostEnabled
                                    ? pairCodeLabel(RustHostManager.readPairCodeInfo(this))
                                    : "未启用（先开启本机 Host）";
                            String service = probeDistEndpoint();
                            String distNote = RustHostManager.statusSnapshot(this)
                                    .optString("dist", "");
                            final String finalCode = codeText;
                            final String finalService = service;
                            final boolean ok = service.startsWith("运行中");
                            runOnUiThread(
                                    () -> {
                                        installProbeRunning = false;
                                        if (isFinishing() || isDestroyed()) {
                                            return;
                                        }
                                        if (installCodeView != null) {
                                            installCodeView.setText(finalCode);
                                        }
                                        if (installServiceView != null) {
                                            installServiceView.setText(finalService);
                                        }
                                        if (installServiceHint != null) {
                                            if (ok) {
                                                installServiceHint.setVisibility(View.GONE);
                                            } else {
                                                installServiceHint.setText(
                                                        hostEnabled
                                                                ? "端口 " + DIST_PORT
                                                                        + " 没有监听：本机 Host 可能还在启动，"
                                                                        + "或这次安装的 APK 没带 dist 资源。"
                                                                        + "请检查「本机 Host」开关后重启 Host。"
                                                                : "本机 Host 未启用，分发包端点没有监听。"
                                                                        + "请先开启「启用本机 Host」，"
                                                                        + "等 Host 启动后再回到本页。");
                                                installServiceHint.setVisibility(View.VISIBLE);
                                            }
                                        }
                                        // The URL is public on the mesh; the
                                        // pairing code never appears here.
                                        Log.i(TAG, "[install] probe hostEnabled=" + hostEnabled
                                                + " dist=" + finalService
                                                + " note=" + distNote);
                                    });
                        },
                        "install-probe")
                .start();
    }

    /** Lightweight 3 s tick: only the code row (TTL countdown), no port probe. */
    private void refreshInstallCodeRow() {
        if (installCodeView == null) {
            return;
        }
        final boolean hostEnabled = RustHostManager.enabled(this);
        new Thread(
                        () -> {
                            String label = hostEnabled
                                    ? pairCodeLabel(RustHostManager.readPairCodeInfo(this))
                                    : "未启用（先开启本机 Host）";
                            runOnUiThread(
                                    () -> {
                                        if (!isFinishing()
                                                && !isDestroyed()
                                                && installCodeView != null) {
                                            installCodeView.setText(label);
                                        }
                                    });
                        },
                        "install-code")
                .start();
    }

    /** One loopback probe of the dist listener's /__host/health. */
    private String probeDistEndpoint() {
        HttpURLConnection connection = null;
        try {
            connection = (HttpURLConnection) new URL(DIST_HEALTH_URL).openConnection();
            connection.setConnectTimeout(1500);
            connection.setReadTimeout(1500);
            connection.setRequestMethod("GET");
            int code = connection.getResponseCode();
            if (code != 200) {
                return "异常 · 端口 " + DIST_PORT + " 返回 HTTP " + code;
            }
            InputStream stream = connection.getInputStream();
            String body = stream == null ? "" : readSnippet(stream, 120);
            if (body.contains("dist")) {
                return "运行中 · 端口 " + DIST_PORT + " 已监听";
            }
            return "异常 · 端口 " + DIST_PORT + " 的响应不是分发包";
        } catch (Throwable error) {
            return "未监听 · 端口 " + DIST_PORT + " 无响应";
        } finally {
            if (connection != null) {
                connection.disconnect();
            }
        }
    }

    /** Copies the install page URL; logs only the (mesh-public) URL as a self-check. */
    private void copyInstallUrl() {
        String meshIp = MeshAddress.detectBind();
        if (meshIp.isEmpty()) {
            Toast.makeText(this, "EasyTier 未连接，先开启连接再复制地址", Toast.LENGTH_LONG).show();
            return;
        }
        final String url = "http://" + meshIp + ":" + DIST_PORT + "/";
        try {
            ClipboardManager clipboard = (ClipboardManager) getSystemService(CLIPBOARD_SERVICE);
            if (clipboard == null) {
                throw new IllegalStateException("剪贴板不可用");
            }
            clipboard.setPrimaryClip(ClipData.newPlainText("DSH install page", url));
            String readBack = "";
            ClipData clip = clipboard.getPrimaryClip();
            if (clip != null && clip.getItemCount() > 0 && clip.getItemAt(0).getText() != null) {
                readBack = clip.getItemAt(0).getText().toString();
            }
            boolean ok = url.equals(readBack);
            Log.i(TAG, "[install] copy url=" + url + " readback=" + (ok ? "ok" : "mismatch"));
            Toast.makeText(
                            this,
                            ok ? "已复制安装地址：" + url : "已复制，但回读校验不一致，请重试",
                            Toast.LENGTH_LONG)
                    .show();
        } catch (Throwable error) {
            Log.w(TAG, "[install] copy failed: " + error);
            Toast.makeText(this, "复制失败：" + error.getMessage(), Toast.LENGTH_LONG).show();
        }
    }

    /**
     * One-tap path when the mesh is down: persist {@code meshEnabled} and ask the
     * {@code :agent} process to start its mesh listener, then open the EasyTier
     * client when no mesh address exists yet (the tunnel lives in that app).
     */
    private void enableMeshForInstall() {
        JSONObject config = SettingsStore.load(this);
        try {
            config.put("meshEnabled", true);
        } catch (Exception ignored) {
            // JSONObject.put with a boolean never throws.
        }
        SettingsStore.save(this, config);
        String bind = MeshAddress.detectBind();
        startAgentAction(new Intent(this, AgentService.class)
                .setAction(AgentService.ACTION_MESH_SET)
                .putExtra(AgentService.EXTRA_MESH_ENABLED, true)
                .putExtra(AgentService.EXTRA_MESH_BIND, bind)
                .putExtra(AgentService.EXTRA_MESH_PORT, MeshAddress.PORT));
        Toast.makeText(this, "已请求开启电脑连接，正在等待 mesh 地址…", Toast.LENGTH_SHORT).show();
        if (bind.isEmpty()) {
            openEasyTierApp();
        }
        pairHandler.postDelayed(this::refreshInstallPage, 2500);
        pairHandler.postDelayed(this::refreshInstallPage, 6000);
    }

    private void openEasyTierApp() {
        try {
            Intent intent = getPackageManager().getLaunchIntentForPackage(EASYTIER_PACKAGE);
            if (intent == null) {
                Toast.makeText(this, "没找到 EasyTier 客户端，请手动连上 mesh", Toast.LENGTH_LONG)
                        .show();
                return;
            }
            intent.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK);
            startActivity(intent);
        } catch (Throwable error) {
            Toast.makeText(this, "无法打开 EasyTier：" + error.getMessage(), Toast.LENGTH_LONG)
                    .show();
        }
    }

    private void refreshInstallPage() {
        if (page == Page.INSTALL) {
            showInstallPage();
        }
    }

    private void openHostSwitch() {
        Toast.makeText(
                        this,
                        "在「本机 Host」分组里打开「启用本机 Host」；Host 启动后端口 " + DIST_PORT
                                + " 才会监听",
                        Toast.LENGTH_LONG)
                .show();
        showHome();
    }

    /** Renders the install URL into {@link #installQrView} off the UI thread. */
    private void renderInstallQr(String url) {
        if (installQrView == null || url.isEmpty()) {
            return;
        }
        final int size = dp(220);
        new Thread(
                        () -> {
                            Bitmap bitmap = qrBitmap(url, size);
                            runOnUiThread(
                                    () -> {
                                        if (isFinishing()
                                                || isDestroyed()
                                                || installQrView == null) {
                                            return;
                                        }
                                        if (bitmap == null) {
                                            installQrView.setVisibility(View.GONE);
                                        } else {
                                            installQrView.setImageBitmap(bitmap);
                                        }
                                    });
                        },
                        "install-qr")
                .start();
    }

    /** Minimal QR encode (byte mode, UTF-8) — zxing-core, no extra runtime. */
    private Bitmap qrBitmap(String text, int size) {
        try {
            Map<EncodeHintType, Object> hints = new EnumMap<>(EncodeHintType.class);
            hints.put(EncodeHintType.CHARACTER_SET, "UTF-8");
            hints.put(EncodeHintType.ERROR_CORRECTION, ErrorCorrectionLevel.M);
            hints.put(EncodeHintType.MARGIN, 1);
            BitMatrix matrix = new QRCodeWriter()
                    .encode(text, BarcodeFormat.QR_CODE, size, size, hints);
            int width = matrix.getWidth();
            int height = matrix.getHeight();
            int[] pixels = new int[width * height];
            for (int y = 0; y < height; y++) {
                for (int x = 0; x < width; x++) {
                    pixels[y * width + x] = matrix.get(x, y) ? 0xFF000000 : 0xFFFFFFFF;
                }
            }
            Bitmap bitmap = Bitmap.createBitmap(width, height, Bitmap.Config.ARGB_8888);
            bitmap.setPixels(pixels, 0, width, 0, 0, width, height);
            return bitmap;
        } catch (Throwable error) {
            Log.w(TAG, "[install] qr generation failed: " + error);
            return null;
        }
    }

    private void showModelPage() {
        LinearLayout content = page("模型与连接", true);
        JSONObject config = SettingsStore.load(this);
        storedKey = config.optString("apiKey", "");

        TextView hint = text(
                "模型固定为 DeepSeek 官方 deepseek-flash（Anthropic 协议），与桌面端一致；"
                        + "这里不能改 provider、Base URL 或模型。API Key 由 Android Keystore 加密后保存在本机，"
                        + "只有 :agent 进程在内存中持有明文，网页拿不到。",
                12,
                TEXT_DIM);
        hint.setPadding(0, 0, 0, dp(12));
        content.addView(hint);

        groupTitle(content, "固定配置（只读）");
        LinearLayout fixed = group();
        addRow(fixed, "Provider", SettingsStore.FIXED_PROVIDER, null);
        divider(fixed);
        addRow(fixed, "Base URL", SettingsStore.FIXED_BASE_URL, null);
        divider(fixed);
        addRow(fixed, "Model", SettingsStore.FIXED_MODEL, null);
        divider(fixed);
        addRow(fixed, "协议", "Anthropic · POST /v1/messages", null);
        content.addView(fixed);

        addLabel(content, "API Key（DeepSeek 官方 Key，与桌面端同一个）");
        keyField = field("DeepSeek API Key", InputType.TYPE_CLASS_TEXT
                | InputType.TYPE_TEXT_VARIATION_PASSWORD);
        keyField.setHint(storedKey.isEmpty()
                ? "sk-…（未配置时 Host 使用本地回显 mock）"
                : "已保存（留空则保持不变）");
        keyField.setTransformationMethod(PasswordTransformationMethod.getInstance());
        content.addView(keyField);

        status = text(runtimeStatus(), 12, TEXT_DIM);
        status.setPadding(0, dp(12), 0, 0);
        content.addView(status);

        actionRow(content, "测试连接（deepseek-flash）", ACCENT, v -> testConnection());
        actionRow(content, "保存并重启 Host", ACCENT, v -> saveModel());
        actionRow(content, "清除 API Key", TEXT_DIM, v -> clearKey());
    }

    /**
     * Sends one minimal `POST {fixedBase}/v1/messages` with the key currently in
     * the field (or the stored one) and reports the HTTP status. The key is only
     * put into the request headers — never logged, toasted or written to the
     * status line.
     */
    private void testConnection() {
        if (keyField == null) {
            return;
        }
        String typed = keyField.getText().toString().trim();
        final String key = typed.isEmpty() ? storedKey : typed;
        if (key.isEmpty()) {
            Toast.makeText(this, "先填写 API Key", Toast.LENGTH_SHORT).show();
            return;
        }
        if (status != null) {
            status.setText("正在请求 " + SettingsStore.FIXED_BASE_URL + "/v1/messages …");
        }
        new Thread(
                        () -> {
                            String result;
                            try {
                                URL url = new URL(SettingsStore.FIXED_BASE_URL + "/v1/messages");
                                HttpURLConnection connection =
                                        (HttpURLConnection) url.openConnection();
                                connection.setRequestMethod("POST");
                                connection.setConnectTimeout(15000);
                                connection.setReadTimeout(30000);
                                connection.setDoOutput(true);
                                connection.setRequestProperty("content-type", "application/json");
                                connection.setRequestProperty("x-api-key", key);
                                connection.setRequestProperty("authorization", "Bearer " + key);
                                connection.setRequestProperty(
                                        "anthropic-version", "2023-06-01");
                                String body =
                                        "{\"model\":\""
                                                + SettingsStore.FIXED_MODEL
                                                + "\",\"max_tokens\":16,\"messages\":"
                                                + "[{\"role\":\"user\",\"content\":\"ping\"}]}";
                                try (OutputStream out = connection.getOutputStream()) {
                                    out.write(body.getBytes(StandardCharsets.UTF_8));
                                }
                                int code = connection.getResponseCode();
                                InputStream stream =
                                        code >= 400
                                                ? connection.getErrorStream()
                                                : connection.getInputStream();
                                String snippet = stream == null ? "" : readSnippet(stream, 280);
                                if (code == 200) {
                                    result = "连接成功：deepseek-flash（HTTP 200）"
                                            + (snippet.isEmpty() ? "" : " · " + snippet);
                                } else {
                                    result = "连接失败：HTTP " + code + " · " + snippet;
                                }
                                connection.disconnect();
                            } catch (Exception error) {
                                result = "连接失败：" + error.getMessage();
                            }
                            final String line = result;
                            runOnUiThread(
                                    () -> {
                                        if (isFinishing()) {
                                            return;
                                        }
                                        if (status != null) {
                                            status.setText(line);
                                        }
                                        Toast.makeText(this, line, Toast.LENGTH_LONG).show();
                                    });
                        },
                        "model-test")
                .start();
    }

    /** At most {@code limit} characters from a response body (UTF-8). */
    private static String readSnippet(InputStream stream, int limit) {
        try (InputStream input = stream) {
            StringBuilder text = new StringBuilder();
            byte[] buffer = new byte[1024];
            int read;
            while ((read = input.read(buffer)) > 0 && text.length() < limit) {
                text.append(new String(buffer, 0, read, StandardCharsets.UTF_8));
            }
            return text.length() <= limit ? text.toString() : text.substring(0, limit) + "…";
        } catch (Exception error) {
            return "";
        }
    }

    // ------------------------------------------------------------------
    // 远程电脑（SSH）
    //
    // SSH 是与「设备操控（Shizuku/无障碍）」平行的第二种模式：手机作为
    // 主控，通过 SSH 操控没有安装本 App 的电脑。凭据只以 Keystore 加密的
    // 设置 + App 私有 .secrets 文件保存，页面上只显示 keyRef，不显示内容。
    // ------------------------------------------------------------------

    private JSONArray machineArray(JSONObject config) {
        JSONArray machines = config.optJSONArray("sshMachines");
        return machines == null ? new JSONArray() : machines;
    }

    private void showMachinesPage() {
        LinearLayout content = page("远程电脑（SSH）", true);
        JSONObject config = SettingsStore.load(this);
        JSONArray machines = machineArray(config);
        TextView hint = text(
                "用于操控没有安装本 App 的电脑：手机是主控，通过 SSH 在远端执行命令、读写文件。"
                        + "私钥与密码由 Android Keystore 加密保存在本机，本页只显示引用名，不显示内容。",
                12,
                TEXT_DIM);
        hint.setPadding(0, 0, 0, dp(10));
        content.addView(hint);

        groupTitle(content, "机器");
        LinearLayout list = group();
        String activeId = "";
        for (int i = 0; i < machines.length(); i++) {
            JSONObject machine = machines.optJSONObject(i);
            if (machine == null) continue;
            if (machine.optBoolean("current", false)) activeId = machine.optString("id", "");
        }
        for (int i = 0; i < machines.length(); i++) {
            JSONObject machine = machines.optJSONObject(i);
            if (machine == null) continue;
            String id = machine.optString("id", "");
            String name = machine.optString("name", id);
            JSONArray hosts = machine.optJSONArray("hosts");
            String address = "";
            if (hosts != null && hosts.length() > 0) {
                JSONObject host = hosts.optJSONObject(0);
                if (host != null) address = host.optString("host", "") + ":" + host.optInt("port", 22);
            }
            String summary = machine.optString("user", "") + "@" + address
                    + (hosts != null && hosts.length() > 1 ? " 共" + hosts.length() + "个" : "")
                    + (machine.optString("keyRef", "").isEmpty() ? "" : " · 私钥")
                    + (machine.optString("passwordRef", "").isEmpty() ? "" : " · 密码")
                    + (id.equals(activeId) ? " · 当前" : "");
            final int index = i;
            addRow(list, name, summary, v -> editMachine(index));
            if (!id.equals(activeId)) {
                final String selectedId = id;
                actionRow(list, "设为当前机器", ACCENT, v -> useMachine(selectedId));
            }
            if (i < machines.length() - 1) divider(list);
        }
        if (machines.length() == 0) {
            TextView empty = text("还没有机器。点下面添加一台没有安装本 App 的电脑。", 12, TEXT_DIM);
            empty.setPadding(dp(16), dp(16), dp(16), dp(16));
            list.addView(empty);
        }
        content.addView(list);
        groupTitle(content, "操作");
        LinearLayout actions = group();
        actionRow(actions, "+ 添加电脑", ACCENT, v -> editMachine(-1));
        content.addView(actions);
    }

    private void editMachine(int index) {
        machineEditIndex = index;
        JSONObject config = SettingsStore.load(this);
        JSONArray machines = machineArray(config);
        JSONObject machine = index >= 0 ? machines.optJSONObject(index) : new JSONObject();
        if (machine == null) machine = new JSONObject();
        LinearLayout content = page(index >= 0 ? "编辑电脑" : "添加电脑", true);
        addLabel(content, "名称");
        machineNameField = field("例如 mac", InputType.TYPE_CLASS_TEXT);
        machineNameField.setText(machine.optString("name", ""));
        content.addView(machineNameField);
        addLabel(content, "用户");
        machineUserField = field("例如 tal", InputType.TYPE_CLASS_TEXT);
        machineUserField.setText(machine.optString("user", ""));
        content.addView(machineUserField);
        addLabel(content, "keyRef（只显示引用名，不显示密钥；用密码登录可留空）");
        machineKeyRefField = field("例如 phone_ed25519", InputType.TYPE_CLASS_TEXT);
        machineKeyRefField.setText(machine.optString("keyRef", "phone_ed25519"));
        content.addView(machineKeyRefField);
        addLabel(content, "hosts（每行 label host port，顺序即优先级）");
        machineHostsField = multilineField("lan 10.88.0.13 22\nwan example.com 22");
        StringBuilder hostsText = new StringBuilder();
        JSONArray hosts = machine.optJSONArray("hosts");
        if (hosts != null) {
            for (int i = 0; i < hosts.length(); i++) {
                JSONObject host = hosts.optJSONObject(i);
                if (host == null) continue;
                if (hostsText.length() > 0) hostsText.append('\n');
                hostsText.append(host.optString("label", "")).append(' ')
                        .append(host.optString("host", "")).append(' ')
                        .append(host.optInt("port", 22));
            }
        }
        machineHostsField.setText(hostsText.toString());
        content.addView(machineHostsField);
        addLabel(content, "passphrase（可选，只写 meta，不显示）");
        machinePassphraseField = field("留空则不写", InputType.TYPE_CLASS_TEXT | InputType.TYPE_TEXT_VARIATION_PASSWORD);
        content.addView(machinePassphraseField);
        addLabel(content, "机器 password（可选，写入 .secrets/{machineId}.password，不显示内容）");
        machinePasswordField = field("留空则保留原密码", InputType.TYPE_CLASS_TEXT | InputType.TYPE_TEXT_VARIATION_PASSWORD);
        machinePasswordField.setTransformationMethod(PasswordTransformationMethod.getInstance());
        content.addView(machinePasswordField);

        LinearLayout rows = group();
        actionRow(rows, "导入/粘贴私钥", ACCENT, v -> importMachineKey());
        divider(rows);
        actionRow(rows, "保存机器", ACCENT, v -> saveMachine());
        if (index >= 0) {
            divider(rows);
            actionRow(rows, "删除机器", 0xFFFF6B6B, v -> deleteMachine());
        }
        content.addView(rows);
    }

    private void importMachineKey() {
        String keyRef = machineKeyRefField == null ? "" : machineKeyRefField.getText().toString().trim();
        if (keyRef.isEmpty()) {
            Toast.makeText(this, "先填 keyRef", Toast.LENGTH_SHORT).show();
            return;
        }
        EditText input = multilineField("粘贴 OpenSSH 私钥内容");
        input.setMinLines(6);
        new AlertDialog.Builder(this)
                .setTitle("导入私钥到 " + keyRef)
                .setView(input)
                .setNegativeButton("取消", null)
                .setPositiveButton("写入", (dialog, which) -> {
                    try {
                        File dir = new File(getFilesDir(), ".secrets");
                        if (!dir.exists() && !dir.mkdirs()) throw new Exception("无法创建 .secrets");
                        File file = new File(dir, keyRef);
                        try (FileOutputStream out = new FileOutputStream(file)) {
                            out.write(input.getText().toString().getBytes(StandardCharsets.UTF_8));
                        }
                        file.setReadable(false, false);
                        file.setReadable(true, true);
                        file.setWritable(false, false);
                        file.setWritable(true, true);
                        String pass = machinePassphraseField == null ? "" : machinePassphraseField.getText().toString();
                        if (!pass.isEmpty()) {
                            JSONObject meta = new JSONObject();
                            meta.put("passphrase", pass);
                            try (FileOutputStream out = new FileOutputStream(new File(dir, keyRef + ".meta"))) {
                                out.write(meta.toString().getBytes(StandardCharsets.UTF_8));
                            }
                        }
                        Toast.makeText(this, "已写入 .secrets/" + keyRef, Toast.LENGTH_SHORT).show();
                    } catch (Exception error) {
                        Toast.makeText(this, "导入失败：" + error.getMessage(), Toast.LENGTH_LONG).show();
                    }
                })
                .show();
    }

    /**
     * Persist the edited list, then ask the {@code :agent} process to re-read it.
     * A save is never rolled back just because the Host is not running: the
     * encrypted settings are the source of truth and the next boot picks them up.
     */
    private void reloadMachines(JSONObject previous, JSONObject next) {
        notifyAgentSshReload(next.optJSONArray("sshMachines"));
        Toast.makeText(this, "机器配置已保存，Host 正在热加载", Toast.LENGTH_SHORT).show();
        showMachinesPage();
    }

    /**
     * Ask the {@code :agent} process to reload the Rust Host's SSH config.
     *
     * <p>The machine list travels in the Intent: {@code :agent} caches its own
     * {@code SharedPreferences} instance, so it may not see the write the main
     * process just made. Passing the JSON avoids a stale read without enabling
     * the deprecated multi-process preference mode.
     */
    private void notifyAgentSshReload(JSONArray machines) {
        JSONArray payload = machines == null ? machineArray(SettingsStore.load(this)) : machines;
        try {
            Intent intent = new Intent(this, AgentService.class)
                    .setAction(AgentService.ACTION_RELOAD_SSH)
                    .putExtra(AgentService.EXTRA_SSH_MACHINES, payload.toString());
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
                startForegroundService(intent);
            } else {
                startService(intent);
            }
        } catch (Exception ignored) {
            // The next boot still picks the new settings up.
        }
    }

    private void saveMachine() {
        try {
            String name = machineNameField.getText().toString().trim();
            String user = machineUserField.getText().toString().trim();
            String keyRef = machineKeyRefField.getText().toString().trim();
            if (name.isEmpty() || user.isEmpty()) {
                Toast.makeText(this, "名称、用户不能为空", Toast.LENGTH_SHORT).show();
                return;
            }
            File keyFile = keyRef.isEmpty()
                    ? null
                    : new File(new File(getFilesDir(), ".secrets"), keyRef);
            boolean hasKey = keyFile != null && keyFile.isFile();
            String password = machinePasswordField == null ? "" : machinePasswordField.getText().toString();
            JSONObject configForPassword = SettingsStore.load(this);
            JSONObject current = machineEditIndex >= 0
                    ? machineArray(configForPassword).optJSONObject(machineEditIndex)
                    : null;
            boolean hasStoredPassword = current != null
                    && !current.optString("passwordRef", "").isEmpty()
                    && new File(new File(getFilesDir(), ".secrets"), current.optString("passwordRef")).isFile();
            if (!hasKey && password.isEmpty() && !hasStoredPassword) {
                Toast.makeText(this, "请先导入私钥，或填写机器密码", Toast.LENGTH_LONG).show();
                return;
            }
            JSONArray parsedHosts = new JSONArray();
            for (String line : machineHostsField.getText().toString().split("\\n")) {
                String[] parts = line.trim().split("\\s+");
                if (parts.length < 2) continue;
                JSONObject host = new JSONObject();
                if (parts.length >= 3) {
                    host.put("label", parts[0]);
                    host.put("host", parts[1]);
                    host.put("port", Integer.parseInt(parts[2]));
                } else {
                    host.put("label", "");
                    host.put("host", parts[0]);
                    host.put("port", Integer.parseInt(parts[1]));
                }
                parsedHosts.put(host);
            }
            if (parsedHosts.length() == 0) {
                Toast.makeText(this, "至少填一行 host", Toast.LENGTH_SHORT).show();
                return;
            }
            JSONObject config = SettingsStore.load(this);
            JSONObject previous = new JSONObject(config.toString());
            JSONArray machines = machineArray(config);
            JSONObject machine = machineEditIndex >= 0 ? machines.optJSONObject(machineEditIndex) : null;
            if (machine == null) machine = new JSONObject();
            String machineId = machine.optString("id", "machine-" + System.currentTimeMillis());
            machine.put("id", machineId);
            machine.put("name", name);
            machine.put("user", user);
            machine.put("keyRef", keyRef);
            if (!password.isEmpty()) {
                File secretDir = new File(getFilesDir(), ".secrets");
                if (!secretDir.exists() && !secretDir.mkdirs()) throw new Exception("无法创建 .secrets");
                String passwordRef = machineId + ".password";
                try (FileOutputStream out = new FileOutputStream(new File(secretDir, passwordRef))) {
                    out.write(password.getBytes(StandardCharsets.UTF_8));
                }
                machine.put("passwordRef", passwordRef);
            }
            machine.put("hosts", parsedHosts);
            machine.put("workspace", machine.optString("workspace", ""));
            if (machineEditIndex < 0) {
                machine.put("current", machines.length() == 0);
                machines.put(machine);
            } else {
                machines.put(machineEditIndex, machine);
            }
            config.put("sshMachines", machines);
            SettingsStore.save(this, config);
            reloadMachines(previous, config);
        } catch (Exception error) {
            Toast.makeText(this, "保存失败：" + error.getMessage(), Toast.LENGTH_LONG).show();
        }
    }

    private void deleteMachine() {
        try {
            JSONObject config = SettingsStore.load(this);
            JSONObject previous = new JSONObject(config.toString());
            JSONArray machines = machineArray(config);
            if (machineEditIndex < 0 || machineEditIndex >= machines.length()) return;
            machines.remove(machineEditIndex);
            config.put("sshMachines", machines);
            SettingsStore.save(this, config);
            reloadMachines(previous, config);
        } catch (Exception error) {
            Toast.makeText(this, "删除失败：" + error.getMessage(), Toast.LENGTH_LONG).show();
        }
    }

    private void useMachine(String id) {
        try {
            JSONObject config = SettingsStore.load(this);
            JSONArray machines = machineArray(config);
            for (int i = 0; i < machines.length(); i++) {
                JSONObject machine = machines.optJSONObject(i);
                if (machine != null) machine.put("current", machine.optString("id", "").equals(id));
            }
            config.put("sshMachines", machines);
            SettingsStore.save(this, config);
            notifyAgentSshReload(machines);
            Toast.makeText(this, "已切换当前机器", Toast.LENGTH_SHORT).show();
            showMachinesPage();
        } catch (Exception error) {
            Toast.makeText(this, "切换失败：" + error.getMessage(), Toast.LENGTH_LONG).show();
        }
    }

    private void showNotificationsPage() {
        LinearLayout content = page("通知", true);
        boolean enabled = AgentNotificationListener.isEnabled(this);
        Switch toggle = addSwitchRow(
                content,
                "通知访问",
                enabled ? "已开启，可捕获通知" : "未开启",
                enabled,
                v -> openNotificationAccess());
        toggle.setClickable(false);

        actionRow(content, "查看最近通知", ACCENT,
                v -> startActivity(new Intent(this, NotificationCaptureActivity.class)));
        TextView hint = text("通知访问由 Android 系统控制；在系统页面开启或关闭后返回即可刷新。",
                12, TEXT_DIM);
        hint.setPadding(dp(16), dp(10), dp(16), 0);
        content.addView(hint);
    }

    private void showOverlayPage() {
        LinearLayout content = page("悬浮球", true);
        boolean enabled = OverlayBubbleService.isEnabled(this);
        Switch toggle = addSwitchRow(
                content,
                "悬浮球",
                enabled ? "已开启" : "已关闭",
                enabled,
                v -> toggleOverlay());
        toggle.setClickable(false);

        LinearLayout group = group();
        addRow(group, "样式", overlayStyleLabel(), v -> cycleOverlayStyle());
        divider(group);
        addRow(group, "恢复隐藏的 App",
                OverlayBubbleService.hiddenAppCount(this) + " 个已隐藏",
                v -> {
                    OverlayBubbleService.clearHiddenApps(this);
                    Toast.makeText(this, "已恢复悬浮球显示", Toast.LENGTH_SHORT).show();
                    showSection(Page.OVERLAY);
                });
        content.addView(group);

        TextView hint = text(
                "拖动悬浮球可移动位置（会记住）；长按悬浮球可在当前 App 隐藏/恢复。",
                12,
                TEXT_DIM);
        hint.setPadding(dp(16), dp(12), dp(16), 0);
        content.addView(hint);
        TextView hidden = text(hiddenStatusText(), 12, TEXT_DIM);
        hidden.setPadding(dp(16), dp(8), dp(16), 0);
        content.addView(hidden);
    }

    private void showDevicePage() {
        LinearLayout content = page("设备操控", true);
        JSONObject ping = devicePing();
        String backend = ping.optString("backend", "none");

        TextView hint = text(
                "手机操控后端：Shizuku 提供 shell 级能力（uiautomator / input / screencap / pm / am），无障碍服务作为兜底（节点树 / 点击 / ACTION_SET_TEXT）。",
                12,
                TEXT_DIM);
        hint.setPadding(0, 0, 0, dp(10));
        content.addView(hint);

        groupTitle(content, "后端状态");
        LinearLayout statusGroup = group();
        addRow(statusGroup, "当前后端", backendLabel(backend), null);
        divider(statusGroup);
        String shizukuSummary;
        JSONObject shizuku = ping.optJSONObject("shizuku");
        boolean shizukuRunning = shizuku != null && shizuku.optBoolean("running", false);
        boolean shizukuGranted = shizuku != null && shizuku.optBoolean("granted", false);
        if (!shizukuRunning) {
            shizukuSummary = "未运行 · 点此行查看如何启动";
        } else if (!shizukuGranted) {
            shizukuSummary = "运行中 · 未授权 nearby-agent";
        } else {
            shizukuSummary = "运行中 · 已授权 · v" + shizuku.optInt("version", 0);
        }
        addRow(statusGroup, "Shizuku", shizukuSummary, v -> openShizukuApp());
        divider(statusGroup);
        addRow(statusGroup, "Shizuku 启动命令", "点此复制 adb 命令", v -> copyShizukuCommand());
        divider(statusGroup);
        boolean accessibility = ping.optBoolean("accessibility", false);
        addSwitchRow(
                statusGroup,
                "无障碍服务",
                accessibility ? "已连接" : "未开启 · 点此行跳系统设置",
                accessibility,
                v -> openAccessibilitySettings());
        divider(statusGroup);
        boolean screen = ping.optBoolean("screenCapture", false);
        addRow(
                statusGroup,
                "截图权限（MediaProjection）",
                screen ? "已授权（一次性）" : "未授权 · 点此为设备工具授权",
                v -> grantDeviceCapture());
        content.addView(statusGroup);

        String detail = ping.optString("detail", "");
        if (!detail.isEmpty()) {
            TextView detailView = text(detail, 12, TEXT_DIM);
            detailView.setPadding(dp(16), dp(10), dp(16), 0);
            content.addView(detailView);
        }
        if (!shizukuGranted) {
            groupTitle(content, "如何启动 / 授权 Shizuku");
            TextView steps = text(
                    "1. 手机打开「开发者选项 → USB 调试」或「无线调试」，连到电脑；\n"
                            + "2. 电脑执行：\n" + SHIZUKU_START_COMMAND + "\n"
                            + "3. 回到本页点「刷新状态」；首次会弹出 Shizuku 授权框，选「允许」。\n"
                            + "4. 若只看到「Shizuku 运行中 · 未授权」，打开 Shizuku 应用 → 授权 → 勾选 nearby-agent。",
                    12,
                    TEXT_DIM);
            steps.setTextIsSelectable(true);
            steps.setPadding(dp(16), dp(6), dp(16), dp(6));
            content.addView(steps);
        }

        LinearLayout actions = group();
        actionRow(actions, "刷新状态", ACCENT, v -> showSection(Page.DEVICE));
        divider(actions);
        actionRow(actions, "打开系统无障碍设置", TEXT_DIM, v -> openAccessibilitySettings());
        content.addView(actions);

        TextView note = text(
                "设备工具由本机 Host 里的模型调用（preset=device-operator）：先 device_ui_tree 观察再动手，禁止盲点坐标；intent → shell → 无障碍；破坏性或对外可见操作先确认；每次操作后重新观察验证；权限缺失会给出可读的下一步。",
                12,
                TEXT_DIM);
        note.setPadding(dp(16), dp(12), dp(16), 0);
        content.addView(note);
    }

    private JSONObject devicePing() {
        try {
            return new JSONObject(DeviceHost.statusJson());
        } catch (Throwable error) {
            return new JSONObject();
        }
    }

    private String backendLabel(String backend) {
        switch (backend) {
            case "shizuku":
                return "shizuku · 全能力";
            case "accessibility":
                return "accessibility · 兜底";
            default:
                return "none · 不可用";
        }
    }

    private String deviceSummary() {
        JSONObject ping = devicePing();
        String backend = ping.optString("backend", "none");
        switch (backend) {
            case "shizuku":
                return "Shizuku 就绪";
            case "accessibility":
                return "无障碍兜底";
            default:
                return "不可用 · 去开启";
        }
    }

    private void openShizukuApp() {
        try {
            Intent intent = getPackageManager()
                    .getLaunchIntentForPackage("moe.shizuku.privileged.api");
            if (intent == null) {
                Toast.makeText(this, "没有安装 Shizuku 应用", Toast.LENGTH_SHORT).show();
                return;
            }
            intent.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK);
            startActivity(intent);
            DeviceHost.requestShizuku(this);
        } catch (Throwable error) {
            Toast.makeText(this, "无法打开 Shizuku：" + error.getMessage(), Toast.LENGTH_LONG)
                    .show();
        }
    }

    private void copyShizukuCommand() {
        try {
            ClipboardManager clipboard =
                    (ClipboardManager) getSystemService(CLIPBOARD_SERVICE);
            clipboard.setPrimaryClip(ClipData.newPlainText("Shizuku", SHIZUKU_START_COMMAND));
            Toast.makeText(this, "已复制 Shizuku 启动命令", Toast.LENGTH_SHORT).show();
        } catch (Throwable error) {
            Toast.makeText(this, "复制失败：" + error.getMessage(), Toast.LENGTH_LONG).show();
        }
    }

    private void openAccessibilitySettings() {
        try {
            startActivity(new Intent(Settings.ACTION_ACCESSIBILITY_SETTINGS));
        } catch (Throwable error) {
            Toast.makeText(this, "无法打开无障碍设置", Toast.LENGTH_SHORT).show();
        }
    }

    private void grantDeviceCapture() {
        startActivity(new Intent(this, ScreenCaptureActivity.class)
                .putExtra(ScreenCaptureActivity.EXTRA_FOR_DEVICE_TOOL, true));
        Toast.makeText(this, "在系统弹窗点「开始录制」，授权只对下一次设备截图有效",
                Toast.LENGTH_LONG).show();
    }

    private void showPermissionsPage() {        LinearLayout content = page("权限与后台", true);
        LinearLayout group = group();
        boolean battery = batteryOptimized();
        addRow(group, "电池优化", battery ? "已允许后台运行" : "未允许",
                v -> requestIgnoreBattery());
        divider(group);
        boolean screen = screenGranted();
        addRow(group, "设备截图授权", screen ? "已授权 · 一次性" : "去授权 · 设备工具用",
                v -> grantDeviceCapture());
        divider(group);
        boolean voice = checkSelfPermission(Manifest.permission.RECORD_AUDIO)
                == PackageManager.PERMISSION_GRANTED;
        addRow(group, "语音权限", voice ? "已授权" : "去授权",
                v -> requestPermissions(
                        new String[] {Manifest.permission.RECORD_AUDIO}, 0x4102));
        content.addView(group);

        TextView hint = text(
                "设备截图授权是一次性系统授权，供 Shizuku 不可用时的 MediaProjection 兜底；"
                        + "语音权限用于语音输入。",
                12, TEXT_DIM);
        hint.setPadding(dp(16), dp(12), dp(16), 0);
        content.addView(hint);
    }

    private void showAppearancePage() {
        LinearLayout content = page("外观", true);
        LinearLayout group = group();
        int current = ThemeManager.mode(this);
        int[] modes = {ThemeManager.SYSTEM, ThemeManager.LIGHT, ThemeManager.DARK};
        String[] labels = {"跟随系统", "浅色", "深色"};
        for (int index = 0; index < modes.length; index++) {
            if (index > 0) {
                divider(group);
            }
            int chosen = modes[index];
            addRow(group, labels[index], chosen == current ? "✓" : "",
                    v -> {
                        ThemeManager.setMode(this, chosen);
                        recreate();
                    });
        }
        content.addView(group);
    }

    private void showAboutPage() {
        LinearLayout content = page("关于", true);

        LinearLayout group = group();
        addRow(group, "应用", "Nearby Agent", null);
        divider(group);
        addRow(group, "版本", BuildConfig.VERSION_NAME, null);
        divider(group);
        addRow(group, "界面", "官方 DSH 界面 · 本机 Host", null);
        content.addView(group);

        TextView hint = text(
                "手机在本机运行 DSH Host 并加载官方界面；模型、设备操控与权限在对应分组里设置。",
                12,
                TEXT_DIM);
        hint.setPadding(dp(16), dp(12), dp(16), 0);
        content.addView(hint);
    }

    private LinearLayout page(String title, boolean back) {
        ScrollView scroll = new ScrollView(this);
        scroll.setBackgroundColor(BG);
        scroll.setFillViewport(true);

        LinearLayout root = new LinearLayout(this);
        root.setOrientation(LinearLayout.VERTICAL);
        root.setBackgroundColor(BG);
        root.setPadding(dp(16), dp(24), dp(16), dp(28));

        LinearLayout top = new LinearLayout(this);
        top.setOrientation(LinearLayout.HORIZONTAL);
        top.setGravity(Gravity.CENTER_VERTICAL);
        top.setMinimumHeight(dp(48));
        if (back) {
            TextView arrow = text("←", 24, TEXT);
            arrow.setGravity(Gravity.CENTER);
            arrow.setMinWidth(dp(40));
            arrow.setOnClickListener(v -> showHome());
            top.addView(arrow);
        }
        TextView heading = text(title, back ? 18 : 26, TEXT);
        heading.setTypeface(heading.getTypeface(), Typeface.BOLD);
        top.addView(heading);
        root.addView(top);

        LinearLayout content = new LinearLayout(this);
        content.setOrientation(LinearLayout.VERTICAL);
        LinearLayout.LayoutParams contentParams = new LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT);
        contentParams.topMargin = back ? dp(8) : dp(4);
        root.addView(content, contentParams);

        scroll.addView(root);
        setContentView(scroll);
        getWindow().setLayout(
                WindowManager.LayoutParams.MATCH_PARENT,
                WindowManager.LayoutParams.MATCH_PARENT);
        ThemeManager.applyBars(this, palette);
        return content;
    }

    private void groupTitle(LinearLayout parent, String title) {
        TextView view = text(title, 12, TEXT_DIM);
        view.setPadding(dp(16), dp(18), dp(16), dp(6));
        parent.addView(view);
    }

    private LinearLayout group() {
        LinearLayout group = new LinearLayout(this);
        group.setOrientation(LinearLayout.VERTICAL);
        GradientDrawable background = new GradientDrawable();
        background.setColor(PANEL);
        background.setCornerRadius(dp(16));
        background.setStroke(dp(1), LINE);
        group.setBackground(background);
        return group;
    }

    private TextView addRow(
            LinearLayout parent, String title, String summary, View.OnClickListener click) {
        LinearLayout row = new LinearLayout(this);
        row.setOrientation(LinearLayout.HORIZONTAL);
        row.setGravity(Gravity.CENTER_VERTICAL);
        row.setMinimumHeight(dp(56));
        row.setPadding(dp(16), dp(12), dp(16), dp(12));

        TextView label = text(title, 15, TEXT);
        LinearLayout.LayoutParams labelParams = new LinearLayout.LayoutParams(
                0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f);
        row.addView(label, labelParams);

        TextView summaryView = text(summary == null ? "" : summary, 12, TEXT_DIM);
        summaryView.setSingleLine(true);
        summaryView.setEllipsize(TextUtils.TruncateAt.END);
        summaryView.setGravity(Gravity.END);
        summaryView.setPadding(dp(8), 0, 0, 0);
        LinearLayout.LayoutParams summaryParams = new LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.WRAP_CONTENT, ViewGroup.LayoutParams.WRAP_CONTENT);
        row.addView(summaryView, summaryParams);

        TextView chevron = text("›", 20, TEXT_DIM);
        chevron.setPadding(dp(6), 0, 0, 0);
        if (click != null) {
            row.addView(chevron);
            row.setOnClickListener(click);
        }
        parent.addView(row, new LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT));
        return summaryView;
    }

    private Switch addSwitchRow(
            LinearLayout parent,
            String title,
            String summary,
            boolean checked,
            View.OnClickListener click) {
        LinearLayout row = new LinearLayout(this);
        row.setOrientation(LinearLayout.HORIZONTAL);
        row.setGravity(Gravity.CENTER_VERTICAL);
        row.setMinimumHeight(dp(56));
        row.setPadding(dp(16), dp(8), dp(16), dp(8));

        LinearLayout labels = new LinearLayout(this);
        labels.setOrientation(LinearLayout.VERTICAL);
        TextView name = text(title, 15, TEXT);
        TextView desc = text(summary, 12, TEXT_DIM);
        labels.addView(name);
        labels.addView(desc);
        row.addView(labels, new LinearLayout.LayoutParams(
                0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f));

        Switch toggle = new Switch(this);
        toggle.setChecked(checked);
        toggle.setClickable(false);
        row.addView(toggle, new LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.WRAP_CONTENT, ViewGroup.LayoutParams.WRAP_CONTENT));
        row.setOnClickListener(click);
        parent.addView(row, new LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT));
        return toggle;
    }

    private void divider(LinearLayout parent) {
        View line = new View(this);
        line.setBackgroundColor(LINE);
        LinearLayout.LayoutParams params = new LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT, dp(1));
        params.leftMargin = dp(16);
        parent.addView(line, params);
    }

    private void actionRow(LinearLayout parent, String label, int color, View.OnClickListener click) {
        TextView action = text(label, 14, color);
        action.setGravity(Gravity.CENTER_VERTICAL);
        action.setMinimumHeight(dp(56));
        action.setPadding(dp(16), dp(12), dp(16), dp(12));
        action.setOnClickListener(click);
        parent.addView(action, new LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT));
    }

    private void addLabel(LinearLayout parent, String label) {
        TextView view = text(label, 12, TEXT_DIM);
        view.setPadding(0, dp(14), 0, dp(4));
        parent.addView(view);
    }

    private EditText field(String hint, int inputType) {
        EditText view = new EditText(this);
        view.setHint(hint);
        view.setTextSize(14);
        view.setTextColor(TEXT);
        view.setHintTextColor(TEXT_DIM);
        view.setInputType(inputType);
        view.setSingleLine(true);
        view.setBackgroundTintList(android.content.res.ColorStateList.valueOf(ACCENT));
        return view;
    }

    private EditText multilineField(String hint) {
        EditText view = new EditText(this);
        view.setHint(hint);
        view.setTextSize(12);
        view.setTypeface(Typeface.MONOSPACE);
        view.setTextColor(TEXT);
        view.setHintTextColor(TEXT_DIM);
        view.setInputType(
                InputType.TYPE_CLASS_TEXT
                        | InputType.TYPE_TEXT_VARIATION_VISIBLE_PASSWORD
                        | InputType.TYPE_TEXT_FLAG_MULTI_LINE
                        | InputType.TYPE_TEXT_FLAG_NO_SUGGESTIONS);
        view.setSingleLine(false);
        view.setMinLines(4);
        view.setGravity(Gravity.TOP | Gravity.START);
        view.setBackgroundTintList(android.content.res.ColorStateList.valueOf(ACCENT));
        return view;
    }

    private TextView text(String value, float size, int color) {
        TextView view = new TextView(this);
        view.setText(value);
        view.setTextSize(size);
        view.setTextColor(color);
        return view;
    }

    private String runtimeStatus() {
        if (!RustHostManager.enabled(this)) {
            return "本机 Host 未启用";
        }
        int port = RustHostManager.port(this);
        if (RustHostManager.healthy(port, 800)) {
            return "运行中 · 端口 " + port;
        }
        return "本机 Host 未就绪 · 端口 " + port;
    }

    private String permissionSummary() {
        int missing = 0;
        if (!batteryOptimized()) {
            missing++;
        }
        if (!screenGranted()) {
            missing++;
        }
        if (checkSelfPermission(Manifest.permission.RECORD_AUDIO)
                != PackageManager.PERMISSION_GRANTED) {
            missing++;
        }
        return missing == 0 ? "都已授权" : "缺 " + missing + " 项";
    }

    private boolean batteryOptimized() {
        PowerManager power = getSystemService(PowerManager.class);
        return power != null && power.isIgnoringBatteryOptimizations(getPackageName());
    }

    private boolean screenGranted() {
        return getSharedPreferences("settings", MODE_PRIVATE)
                .getBoolean("screen_granted", false);
    }

    private String overlayStyleLabel() {
        return OverlayBubbleService.style(this) == 1 ? "极简 · ●" : "经典 · N";
    }

    private void requestIgnoreBattery() {
        if (batteryOptimized()) {
            Toast.makeText(this, "已经忽略电池优化，Agent 可后台长跑", Toast.LENGTH_SHORT).show();
            return;
        }
        try {
            Intent intent = new Intent(Settings.ACTION_REQUEST_IGNORE_BATTERY_OPTIMIZATIONS);
            intent.setData(Uri.parse("package:" + getPackageName()));
            startActivity(intent);
        } catch (Exception error) {
            try {
                startActivity(new Intent(Settings.ACTION_IGNORE_BATTERY_OPTIMIZATION_SETTINGS));
            } catch (Exception ignored) {
                Toast.makeText(this, "无法打开电池优化设置", Toast.LENGTH_SHORT).show();
            }
        }
    }

    private void openNotificationAccess() {
        try {
            startActivity(new Intent(Settings.ACTION_NOTIFICATION_LISTENER_SETTINGS));
        } catch (Exception error) {
            Toast.makeText(this, "无法打开通知访问设置", Toast.LENGTH_SHORT).show();
        }
    }

    private void toggleOverlay() {
        if (OverlayBubbleService.isEnabled(this)) {
            OverlayBubbleService.stop(this);
            Toast.makeText(this, "悬浮球已关闭", Toast.LENGTH_SHORT).show();
            showSection(Page.OVERLAY);
            return;
        }
        if (!OverlayBubbleService.canDrawOverlays(this)) {
            Toast.makeText(this, "先允许「显示在其他应用上层」", Toast.LENGTH_LONG).show();
            try {
                startActivity(new Intent(
                        Settings.ACTION_MANAGE_OVERLAY_PERMISSION,
                        Uri.parse("package:" + getPackageName())));
            } catch (Exception error) {
                Toast.makeText(this, "无法打开悬浮窗权限设置", Toast.LENGTH_SHORT).show();
            }
            return;
        }
        OverlayBubbleService.setEnabled(this, true);
        OverlayBubbleService.start(this);
        showSection(Page.OVERLAY);
    }

    private void cycleOverlayStyle() {
        OverlayBubbleService.setStyle(this, OverlayBubbleService.style(this) == 1 ? 0 : 1);
        if (OverlayBubbleService.isEnabled(this) && OverlayBubbleService.canDrawOverlays(this)) {
            OverlayBubbleService.stop(this);
            OverlayBubbleService.start(this);
        }
        showSection(Page.OVERLAY);
    }

    private String hiddenStatusText() {
        int count = OverlayBubbleService.hiddenAppCount(this);
        if (count == 0) {
            return "当前没有隐藏的 App。";
        }
        return "已隐藏 " + count + " 个 App。";
    }

    private String themeLabel(int mode) {
        if (mode == ThemeManager.LIGHT) {
            return "浅色";
        }
        if (mode == ThemeManager.DARK) {
            return "深色";
        }
        return "跟随系统";
    }

    private String meshSummary(boolean enabled) {
        if (!enabled) {
            return "已关 · 仅本机 127.0.0.1";
        }
        String bind = MeshAddress.detectBind();
        if (bind.isEmpty()) {
            bind = "0.0.0.0";
        }
        return "已开 · " + bind + ":" + MeshAddress.PORT;
    }

    /**
     * Toggles the in-process Rust Host. Host lifecycle lives in the {@code :agent}
     * process, so the switch is persisted first and then that process is
     * restarted (the existing "apply new settings" path); the Host re-reads
     * {@code rhostEnabled} on boot and either starts or stays disabled.
     */
    private void toggleHost() {
        boolean target = hostSwitch == null || !hostSwitch.isChecked();
        if (hostSwitch != null) {
            hostSwitch.setChecked(target);
        }
        JSONObject config = SettingsStore.load(this);
        try {
            config.put("rhostEnabled", target);
        } catch (Exception ignored) {
            // JSONObject.put with a boolean never throws.
        }
        SettingsStore.save(this, config);
        Log.i("SettingsActivity", "[rhost] host switch -> " + target);
        Toast.makeText(
                        this,
                        target ? "已开启本机 Host，正在重启 Host 进程…" : "已关闭本机 Host，正在重启 Host 进程…",
                        Toast.LENGTH_SHORT)
                .show();
        refreshHostRows();
        AgentService.restart(this);
    }

    /**
     * Fills the key {@code nativeStatus} fields (listening / port / sessions)
     * plus a live reachability probe.
     *
     * <p>The 6-digit code is intentionally **not** shown here any more: the
     * phone's 「设备」 panel owns it (`/__host/pair/state`), so the Settings page
     * cannot show a stale copy. JNI state belongs to the {@code :agent}
     * process, so it is read from the snapshot that process writes
     * ({@code files/rhost/status.json}) and paired with an unauthenticated
     * {@code /__host/health} probe from this process.
     */
    private void refreshHostRows() {
        if (hostStatusView == null) {
            return;
        }
        if (!RustHostManager.enabled(this)) {
            hostStatusView.setText("未启用");
            if (hostUnpairView != null) {
                hostUnpairView.setText(pairedSummary());
            }
            return;
        }
        hostStatusView.setText("读取中…");
        final int port = RustHostManager.port(this);
        new Thread(
                        () -> {
                            JSONObject status = RustHostManager.statusSnapshot(this);
                            boolean listening = status.optBoolean("listening", false);
                            boolean healthy = status.optBoolean("healthy", false);
                            int sessions = status.optInt("sessions", 0);
                            String statusText = (listening ? "true" : "false")
                                    + " · " + port
                                    + " · " + sessions + " 会话"
                                    + " · " + (healthy ? "可达" : "不可达");
                            String pairedText = pairedSummary();
                            runOnUiThread(
                                    () -> {
                                        if (isFinishing() || isDestroyed()) {
                                            return;
                                        }
                                        if (hostStatusView != null) {
                                            hostStatusView.setText(statusText);
                                        }
                                        if (hostUnpairView != null) {
                                            hostUnpairView.setText(pairedText);
                                        }
                                    });
                        },
                        "host-status")
                .start();
    }

    private String pairCodeLabel(JSONObject info) {
        String code = info.optString("code", "");
        if (code.isEmpty()) {
            return "未生成（启用并重启 Host 后显示）";
        }
        String pretty = code.length() == 6
                ? code.substring(0, 3) + " " + code.substring(3)
                : code;
        long expiresIn = info.optLong("expiresIn", 0);
        if (expiresIn <= 0) {
            return pretty + " · 已过期，等待 Host 轮换";
        }
        return pretty + " · " + pairLeftLabel(expiresIn) + " 后轮换";
    }

    private String pairedSummary() {
        // The pairing record is owned by the Rust Host (`rhost/pairing.json`)
        // and survives Host/app restarts. `mesh-status.json` is only a mirror
        // that can be briefly stale or an error snapshot, so it is a fallback.
        int paired = RustHostManager.pairedCount(this);
        if (paired < 0) {
            paired = AgentService.readMeshStatus(this).optInt("paired", 0);
        }
        return paired > 0 ? "已配对 " + paired + " 台" : "未配对";
    }

    /** Cheap 3 s refresh of the paired row, independent of the mirror ticker. */
    private void refreshHostPairedRow() {
        if (hostUnpairView == null) {
            return;
        }
        hostUnpairView.setText(pairedSummary());
    }

    /** Starts/stops the agentd mesh listener through the {@code :agent} process. */
    private void toggleMesh() {
        boolean target = meshSwitch == null || !meshSwitch.isChecked();
        if (meshSwitch != null) {
            meshSwitch.setChecked(target);
        }
        String bind = MeshAddress.detectBind();
        JSONObject config = SettingsStore.load(this);
        try {
            config.put("meshEnabled", target);
        } catch (Exception ignored) {
            // JSONObject.put with a boolean never throws.
        }
        SettingsStore.save(this, config);
        startAgentAction(new Intent(this, AgentService.class)
                .setAction(AgentService.ACTION_MESH_SET)
                .putExtra(AgentService.EXTRA_MESH_ENABLED, target)
                .putExtra(AgentService.EXTRA_MESH_BIND, bind)
                .putExtra(AgentService.EXTRA_MESH_PORT, MeshAddress.PORT));
        Toast.makeText(
                        this,
                        target ? "正在开启电脑连接…" : "正在关闭电脑连接…",
                        Toast.LENGTH_SHORT)
                .show();
        showHome();
        pairHandler.postDelayed(this::refreshHostRows, 2500);
        pairHandler.postDelayed(this::refreshHostRows, 5000);
    }

    private void startAgentAction(Intent intent) {
        try {
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
                startForegroundService(intent);
            } else {
                startService(intent);
            }
        } catch (Exception ignore) {
            // The next boot still applies the persisted setting.
        }
    }

    private String pairLeftLabel(long seconds) {
        if (seconds <= 0) {
            return "0:00";
        }
        return String.format(Locale.getDefault(), "%d:%02d", seconds / 60, seconds % 60);
    }

    private void confirmResetPairing() {
        new AlertDialog.Builder(this)
                .setTitle("解除配对所有设备")
                .setMessage("会清空已配对记录、立刻轮换这 6 位配对码，并吊销已发出的长期令牌。"
                        + "旧码与旧令牌随即失效（桌面 /api/* 与 /dist/* 返回 401），"
                        + "已配对的电脑需要重新配对。")
                .setNegativeButton("取消", null)
                .setPositiveButton("解除", (dialog, which) -> resetPairing())
                .show();
    }

    private void resetPairing() {
        startAgentAction(new Intent(this, AgentService.class)
                .setAction(AgentService.ACTION_MESH_RESET));
        Toast.makeText(this, "已请求解除配对，正在轮换配对码…", Toast.LENGTH_SHORT).show();
        pairHandler.postDelayed(this::refreshHostRows, 1500);
        pairHandler.postDelayed(this::refreshHostRows, 3500);
    }

    private void saveModel() {
        if (keyField == null) {
            return;
        }
        String key = keyField.getText().toString().trim();
        if (key.isEmpty()) {
            key = storedKey;
        }
        if (key.isEmpty()) {
            Toast.makeText(this, "先填写 DeepSeek API Key", Toast.LENGTH_SHORT).show();
            return;
        }
        try {
            JSONObject config = SettingsStore.load(this);
            config.put("apiKey", key);
            // SettingsStore.save() pins baseUrl/model/protocol to the fixed
            // DeepSeek Anthropic configuration; there is nothing else to edit.
            SettingsStore.save(this, config);
        } catch (Exception error) {
            Toast.makeText(this, String.valueOf(error.getMessage()), Toast.LENGTH_LONG).show();
            return;
        }
        Toast.makeText(
                        this,
                        "已保存（固定 " + SettingsStore.FIXED_MODEL + "），正在重启 Host…",
                        Toast.LENGTH_SHORT)
                .show();
        AgentService.restart(this);
        showHome();
    }

    private void clearKey() {
        try {
            JSONObject config = SettingsStore.load(this);
            config.put("apiKey", "");
            SettingsStore.save(this, config);
        } catch (Exception error) {
            Toast.makeText(this, String.valueOf(error.getMessage()), Toast.LENGTH_LONG).show();
            return;
        }
        Toast.makeText(this, "已清除 Key，正在重启 Host", Toast.LENGTH_SHORT).show();
        AgentService.restart(this);
        showHome();
    }

    @Override
    protected void onResume() {
        super.onResume();
        if (page == null) {
            showHome();
        } else if (page == Page.NOTIFICATIONS
                || page == Page.OVERLAY
                || page == Page.PERMISSIONS
                || page == Page.ABOUT
                || page == Page.INSTALL) {
            showSection(page);
        }
        startPairPolling();
    }

    @Override
    protected void onPause() {
        pairHandler.removeCallbacks(pairTick);
        super.onPause();
    }

    /** Keeps the 6 digit code and its countdown in sync while the home page is up. */
    private void startPairPolling() {
        pairHandler.removeCallbacks(pairTick);
        if (page == null || page == Page.INSTALL) {
            pairHandler.post(pairTick);
        }
    }

    @Override
    public void onBackPressed() {
        if (page != null) {
            showHome();
            return;
        }
        super.onBackPressed();
    }

    private int dp(int value) {
        return Math.round(TypedValue.applyDimension(
                TypedValue.COMPLEX_UNIT_DIP,
                value,
                getResources().getDisplayMetrics()));
    }
}
