package com.nearby.agent;

import androidx.activity.ComponentActivity;
import androidx.activity.OnBackPressedCallback;
import android.app.AlertDialog;
import android.content.Intent;
import android.content.pm.PackageManager;
import android.graphics.Insets;
import android.net.Uri;
import android.os.Build;
import android.os.Bundle;
import android.os.Handler;
import android.os.Looper;
import android.speech.tts.TextToSpeech;
import android.speech.tts.UtteranceProgressListener;
import android.util.Log;
import android.view.Gravity;
import android.view.View;
import android.view.ViewGroup;
import android.view.Window;
import android.view.WindowInsets;
import android.view.WindowManager;
import android.webkit.CookieManager;
import android.webkit.JsResult;
import android.webkit.PermissionRequest;
import android.webkit.RenderProcessGoneDetail;
import android.webkit.ValueCallback;
import android.webkit.WebChromeClient;
import android.webkit.WebResourceError;
import android.webkit.WebResourceRequest;
import android.webkit.WebResourceResponse;
import android.webkit.JavascriptInterface;
import android.webkit.WebSettings;
import android.webkit.WebView;
import android.webkit.WebViewClient;
import android.widget.Button;
import android.widget.FrameLayout;
import android.widget.LinearLayout;
import android.widget.TextView;
import android.widget.Toast;

import com.nearby.agent.core.DeviceHost;
import com.nearby.agent.rhost.RustHostManager;

import org.json.JSONArray;
import org.json.JSONObject;

import java.io.File;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.text.SimpleDateFormat;
import java.util.ArrayDeque;
import java.util.ArrayList;
import java.util.Date;
import java.util.List;
import java.util.Locale;
import java.util.concurrent.atomic.AtomicInteger;
import java.util.concurrent.atomic.AtomicLong;

/**
 * The app's only surface: **one WebView pointed at the phone's own DSH Host**.
 *
 * <p>When the "本机 Host" switch is on, {@code :agent} runs the Rust Host on
 * {@code 127.0.0.1:18080} and this activity loads
 * {@code http://127.0.0.1:<port>/?token=<pairCode>}; the Host answers with
 * {@code 303 See Other} + {@code Set-Cookie}, so authentication completes inside
 * the WebView and the official DeepSeek Harness shell renders unchanged.
 *
 * <p>The previous local SPA, the multi-backend hub, the desktop DSH tunnel and
 * the dual-backend switch are gone. What remains native is exactly what the
 * official shell cannot do itself: {@link NativeBridge} (settings, TTS, voice),
 * the splash/error surface, and the insets-aware window.
 */
public class MainActivity extends ComponentActivity {
    private static final String TAG = "MainActivity";
    private int BG;
    private int ACCENT;
    private int TEXT;
    private int TEXT_DIM;
    private ThemeManager.Palette palette;
    private boolean lightTheme;
    private static final int REQUEST_RECORD_AUDIO = 0x4D01;
    /**
     * The official voice-stream plugin calls {@code getUserMedia} inside the
     * WebView, which needs the page's own permission grant (separate request
     * code so it never starts the native {@link DashScopeAsr} path by mistake).
     */
    private static final int REQUEST_WEBVIEW_MIC = 0x4D02;
    /**
     * The official composer's "文件/图片" entry is an {@code <input type=file>}
     * inside the WebView. Without this override WebView drops the event and the
     * picker never opens, so images can never reach the Host upload route.
     */
    private static final int REQUEST_FILE_CHOOSER = 0x4D03;
    /** A WebView {@code getUserMedia} grant waiting for the OS permission dialog. */
    private PermissionRequest pendingWebMicRequest;
    /** A WebView file-chooser callback waiting for the picker result. */
    private ValueCallback<Uri[]> pendingFileChooser;

    /** How long the official loader waits for the Host listener / pairing code. */
    private static final long OFFICIAL_WAIT_MS = 20000;

    private FrameLayout root;
    private FrameLayout content;
    private WebView webView;
    private LinearLayout splash;
    private TextView splashText;
    private Button retryButton;
    private Button settingsButton;
    private final Handler handler = new Handler(Looper.getMainLooper());

    /** True once the official Host page has been requested (drives retry/reload). */
    private boolean officialUiActive;
    /** Splash represents "loading or failed", independent of the WebView. */
    private boolean splashActive;
    /**
     * A real error is on the splash. {@link #hideSplash()} refuses to clear it,
     * because WebView fires {@code onPageFinished} for its own error page too.
     */
    private boolean splashErrorActive;
    private boolean loaded;
    private boolean rendererGone;
    private volatile boolean destroyed;
    private int loadGeneration;

    // Experimental voice page: local TTS so a spoken reply needs no network hop.
    private volatile TextToSpeech tts;
    private volatile boolean ttsReady;
    private final ArrayDeque<Utterance> pendingSpeech = new ArrayDeque<>();
    private final AtomicLong speechSeq = new AtomicLong();

    /** Ignore late callbacks from an ASR session the user already replaced. */
    private final AtomicInteger asrGeneration = new AtomicInteger();

    @Override
    protected void onCreate(Bundle state) {
        ThemeManager.apply(this);
        palette = ThemeManager.palette(this);
        BG = palette.bg;
        ACCENT = palette.accent;
        TEXT = palette.text;
        TEXT_DIM = palette.dim;
        lightTheme = palette.light;
        super.onCreate(state);
        configureWindow();

        root = new FrameLayout(this);
        root.setBackgroundColor(BG);

        content = new FrameLayout(this);
        content.setBackgroundColor(BG);
        root.addView(content, matchParent());

        initTts();
        webView = buildWebView();
        content.addView(webView, matchParent());
        splash = buildSplash();
        splashActive = true;
        content.addView(splash, matchParent());
        setContentView(root);
        getOnBackPressedDispatcher()
                .addCallback(
                        this,
                        new OnBackPressedCallback(true) {
                            @Override
                            public void handleOnBackPressed() {
                                handleWebBack();
                            }
                        });
        ThemeManager.applyBars(this, palette);
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
            applyInsets(root);
        }

        requestNotificationPermission();
        DeviceHost.requestShizuku(this);
        AgentService.start(this);
        OverlayBubbleService.startIfEnabled(this);
        loadInitial();
    }

    private FrameLayout.LayoutParams matchParent() {
        return new FrameLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.MATCH_PARENT);
    }

    private void configureWindow() {
        Window window = getWindow();
        window.setStatusBarColor(BG);
        window.setNavigationBarColor(BG);
        window.setSoftInputMode(WindowManager.LayoutParams.SOFT_INPUT_ADJUST_RESIZE);
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
            window.setStatusBarContrastEnforced(false);
            window.setNavigationBarContrastEnforced(false);
        }
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
            window.setDecorFitsSystemWindows(false);
        }
    }

    private WebView buildWebView() {
        WebView view = new WebView(this);
        view.setBackgroundColor(BG);
        WebSettings settings = view.getSettings();
        settings.setJavaScriptEnabled(true);
        settings.setDomStorageEnabled(true);
        settings.setDatabaseEnabled(true);
        settings.setAllowFileAccess(false);
        settings.setAllowContentAccess(false);
        settings.setMixedContentMode(WebSettings.MIXED_CONTENT_NEVER_ALLOW);
        settings.setMediaPlaybackRequiresUserGesture(true);
        settings.setSupportZoom(false);
        settings.setTextZoom(100);
        if (BuildConfig.DEBUG) {
            WebView.setWebContentsDebuggingEnabled(true);
        }
        view.addJavascriptInterface(new NativeBridge(), "nearbyNative");

        view.setWebViewClient(new WebViewClient() {
            @Override
            public void onPageFinished(WebView web, String url) {
                super.onPageFinished(web, url);
                // The token URL answers 303 and the WebView follows it, so the
                // finished document is the plain shell origin. A URL that still
                // carries ?token= means the exchange did not happen.
                boolean tokenExchange = url != null && url.contains("token=");
                if (web == webView && !tokenExchange) {
                    hideSplash();
                }
                web.clearHistory();
                if (web == webView) {
                    applyWebTheme();
                }
            }

            @Override
            public void onReceivedError(
                    WebView web, WebResourceRequest request, WebResourceError error) {
                super.onReceivedError(web, request, error);
                if (!request.isForMainFrame()) {
                    return;
                }
                int port = RustHostManager.port(MainActivity.this);
                Log.w(TAG, "[official] main frame error on 127.0.0.1:" + port
                        + ": " + error.getDescription());
                showError("无法连接本机 Host（127.0.0.1:" + port + "）："
                        + error.getDescription()
                        + "\n请点「重试」；若仍失败，查看 logcat 的 [rhost] 行。");
            }

            @Override
            public void onReceivedHttpError(
                    WebView web, WebResourceRequest request, WebResourceResponse errorResponse) {
                super.onReceivedHttpError(web, request, errorResponse);
                if (!request.isForMainFrame()) {
                    return;
                }
                int status = errorResponse.getStatusCode();
                Log.w(TAG, "[official] host http " + status + " on "
                        + safeUrl(request.getUrl().toString()));
                String hint = status == 401 || status == 403
                        ? "（配对码无效或已轮换，App 下次启动会重新交换）" : "";
                showError("本机 Host 返回 HTTP " + status + hint + "。");
            }

            @Override
            public boolean onRenderProcessGone(WebView web, RenderProcessGoneDetail detail) {
                Log.e(TAG, "[official] WebView renderer gone, didCrash=" + detail.didCrash());
                if (web != webView) {
                    return true;
                }
                rendererGone = true;
                loaded = false;
                showError("官方界面渲染进程已退出，点「重试」重新加载。");
                return true;
            }
        });

        view.setWebChromeClient(new WebChromeClient() {
            /**
             * Live dictation: the official voice-stream plugin records through
             * {@code navigator.mediaDevices.getUserMedia} in the page. Without
             * this override WebView denies the request and the plugin reports
             * "microphone permission denied" instead of transcribing.
             */
            @Override
            public void onPermissionRequest(final PermissionRequest request) {
                boolean audio = false;
                for (String resource : request.getResources()) {
                    if (PermissionRequest.RESOURCE_AUDIO_CAPTURE.equals(resource)) {
                        audio = true;
                        break;
                    }
                }
                if (!audio) {
                    request.deny();
                    return;
                }
                if (checkSelfPermission("android.permission.RECORD_AUDIO")
                        == PackageManager.PERMISSION_GRANTED) {
                    request.grant(new String[] {PermissionRequest.RESOURCE_AUDIO_CAPTURE});
                    Log.i(TAG, "[webview] microphone granted to " + request.getOrigin());
                    return;
                }
                pendingWebMicRequest = request;
                requestPermissions(
                        new String[] {"android.permission.RECORD_AUDIO"}, REQUEST_WEBVIEW_MIC);
            }

            @Override
            public boolean onShowFileChooser(
                    WebView web, ValueCallback<Uri[]> callback, FileChooserParams params) {
                if (pendingFileChooser != null) {
                    pendingFileChooser.onReceiveValue(null);
                    pendingFileChooser = null;
                }
                pendingFileChooser = callback;
                try {
                    Intent intent = params.createIntent();
                    intent.addCategory(Intent.CATEGORY_OPENABLE);
                    startActivityForResult(intent, REQUEST_FILE_CHOOSER);
                    Log.i(TAG, "[webview] file chooser opened for " + params.getAcceptTypes().length
                            + " accept type(s)");
                    return true;
                } catch (Throwable error) {
                    pendingFileChooser = null;
                    Log.w(TAG, "[webview] cannot open the file chooser: " + error);
                    Toast.makeText(MainActivity.this, "无法打开文件选择器", Toast.LENGTH_SHORT).show();
                    return false;
                }
            }

            @Override
            public boolean onConsoleMessage(android.webkit.ConsoleMessage message) {
                if (BuildConfig.DEBUG) {
                    Log.d(
                            "WebViewConsole",
                            message.message() + " @" + message.sourceId() + ":" + message.lineNumber());
                }
                return true;
            }

            @Override
            public boolean onJsConfirm(
                    WebView web, String url, String message, final JsResult result) {
                // The shell uses window.confirm for destructive actions; without
                // this override WebView silently returns false.
                new AlertDialog.Builder(MainActivity.this)
                        .setMessage(message)
                        .setPositiveButton(
                                android.R.string.ok, (dialog, which) -> result.confirm())
                        .setNegativeButton(
                                android.R.string.cancel, (dialog, which) -> result.cancel())
                        .setOnCancelListener(dialog -> result.cancel())
                        .show();
                return true;
            }
        });
        return view;
    }

    private void applyWebTheme() {
        if (webView == null) {
            return;
        }
        String theme = lightTheme ? "light" : "dark";
        webView.evaluateJavascript(
                "document.documentElement.dataset.theme='" + theme + "'", null);
    }

    /** Replaces a WebView whose renderer died; the page must be loaded again. */
    private void replaceWebView() {
        if (webView != null) {
            content.removeView(webView);
            webView.destroy();
        }
        webView = buildWebView();
        content.addView(webView, 0, matchParent());
        rendererGone = false;
    }

    private LinearLayout buildSplash() {
        LinearLayout box = new LinearLayout(this);
        box.setOrientation(LinearLayout.VERTICAL);
        box.setGravity(Gravity.CENTER);
        box.setBackgroundColor(BG);
        int pad = dp(32);
        box.setPadding(pad, pad, pad, pad);

        TextView orb = new TextView(this);
        orb.setText("◈");
        orb.setTextSize(56);
        orb.setTextColor(ACCENT);
        orb.setGravity(Gravity.CENTER);

        TextView title = new TextView(this);
        title.setText("Nearby Agent");
        title.setTextSize(20);
        title.setTextColor(TEXT);
        title.setGravity(Gravity.CENTER);
        title.setPadding(0, dp(14), 0, 0);

        splashText = new TextView(this);
        splashText.setText("正在启动本机 Host…");
        splashText.setTextSize(13);
        splashText.setTextColor(TEXT_DIM);
        splashText.setGravity(Gravity.CENTER);
        splashText.setPadding(0, dp(10), 0, 0);

        retryButton = new Button(this);
        retryButton.setText("重试");
        retryButton.setVisibility(View.GONE);
        retryButton.setOnClickListener(v -> retry());

        settingsButton = new Button(this);
        settingsButton.setText("打开设置");
        settingsButton.setVisibility(View.GONE);
        settingsButton.setOnClickListener(
                v -> startActivity(new Intent(MainActivity.this, SettingsActivity.class)));

        LinearLayout.LayoutParams buttonParams =
                new LinearLayout.LayoutParams(dp(160), ViewGroup.LayoutParams.WRAP_CONTENT);
        buttonParams.topMargin = dp(18);
        LinearLayout.LayoutParams settingsParams =
                new LinearLayout.LayoutParams(dp(160), ViewGroup.LayoutParams.WRAP_CONTENT);
        settingsParams.topMargin = dp(10);

        box.addView(orb);
        box.addView(title);
        box.addView(splashText);
        box.addView(retryButton, buttonParams);
        box.addView(settingsButton, settingsParams);
        return box;
    }

    /** Safe to log: the query string (it carries the pairing code) is dropped. */
    private static String safeUrl(String url) {
        if (url == null) {
            return "";
        }
        try {
            Uri uri = Uri.parse(url);
            StringBuilder out = new StringBuilder();
            if (uri.getScheme() != null) {
                out.append(uri.getScheme()).append("://");
            }
            if (uri.getAuthority() != null) {
                out.append(uri.getAuthority());
            }
            if (uri.getPath() != null) {
                out.append(uri.getPath());
            }
            return out.length() == 0 ? "<empty>" : out.toString();
        } catch (Exception error) {
            return "<unparsable>";
        }
    }

    private void hideSplash() {
        // A WebView also fires onPageFinished for its own error page; do not let
        // that late callback cover the real error UI with a blank page.
        if (splashErrorActive) {
            return;
        }
        splashActive = false;
        splash.setVisibility(View.GONE);
    }

    private void showError(String message) {
        splashActive = true;
        splashErrorActive = true;
        splash.setVisibility(View.VISIBLE);
        splashText.setText(message);
        retryButton.setText("重试");
        retryButton.setVisibility(View.VISIBLE);
        settingsButton.setVisibility(View.VISIBLE);
    }

    private void retry() {
        destroyed = false;
        retryButton.setVisibility(View.GONE);
        settingsButton.setVisibility(View.GONE);
        if (rendererGone) {
            replaceWebView();
        }
        loadInitial();
    }

    /**
     * The only start path: wait (off the main thread) for the Host's
     * unauthenticated {@code /__host/health}, read the 6-digit pairing code the
     * Host process wrote, then load
     * {@code http://127.0.0.1:<port>/?token=<code>}. The Host answers with
     * {@code 303} + {@code Set-Cookie}, so the redirect authenticates the
     * WebView. Every failure lands on the splash with a readable reason.
     */
    private void loadInitial() {
        if (!RustHostManager.enabled(this)) {
            officialUiActive = false;
            showError("本机 Host 未启用。\n请点「打开设置」→ 本机 Host → 启用本机 Host。");
            return;
        }
        loadOfficialUi();
    }

    private void loadOfficialUi() {
        officialUiActive = true;
        final int port = RustHostManager.port(this);
        loaded = false;
        splashActive = true;
        splashErrorActive = false;
        splash.setVisibility(View.VISIBLE);
        splashText.setText("正在启动本机 Host…");
        retryButton.setVisibility(View.GONE);
        settingsButton.setVisibility(View.GONE);
        final int generation = ++loadGeneration;
        Log.i(TAG, "[official] waiting for host listener on 127.0.0.1:" + port);
        new Thread(
                        () -> {
                            long deadline = System.currentTimeMillis() + OFFICIAL_WAIT_MS;
                            boolean healthy = false;
                            while (System.currentTimeMillis() < deadline) {
                                if (destroyed) {
                                    return;
                                }
                                if (RustHostManager.healthy(port, 700)) {
                                    healthy = true;
                                    break;
                                }
                                try {
                                    Thread.sleep(250);
                                } catch (InterruptedException interrupted) {
                                    Thread.currentThread().interrupt();
                                    break;
                                }
                            }
                            final boolean reachable = healthy;
                            final String code = RustHostManager.readPairCode(this);
                            runOnUiThread(
                                    () -> applyOfficialHostResult(generation, port, reachable, code));
                        },
                        "official-host-wait")
                .start();
    }

    private void applyOfficialHostResult(
            int generation, int port, boolean reachable, String code) {
        if (destroyed || generation != loadGeneration) {
            Log.i(TAG, "[official] stale host result dropped (gen " + generation + ")");
            return;
        }
        if (!reachable) {
            Log.w(TAG, "[official] host not listening on 127.0.0.1:" + port);
            showError("无法连接本机 Host（127.0.0.1:" + port + "）。\n"
                    + "本机 Host 开关已开启，但 Host 未能在 "
                    + (OFFICIAL_WAIT_MS / 1000) + " 秒内开始监听。\n"
                    + "请点「重试」；若仍失败，查看 logcat 的 [rhost] 行。");
            return;
        }
        if (code == null || !code.matches("\\d{6}")) {
            Log.w(TAG, "[official] host is up but no pairing code is available");
            showError("本机 Host 已在监听 127.0.0.1:" + port + "，但没有读到 6 位配对码。\n"
                    + "请到设置 → 本机 Host 重启一次，或点「重试」。");
            return;
        }
        loaded = true;
        // Cookies are scoped by host, not port; a stale jar from a previous
        // install must not be presented to the fresh Host.
        CookieManager cookies = CookieManager.getInstance();
        cookies.setAcceptCookie(true);
        cookies.removeAllCookies(null);
        cookies.flush();
        String url = "http://127.0.0.1:" + port + "/?token=" + Uri.encode(code);
        Log.i(TAG, "[official] loadUrl http://127.0.0.1:" + port
                + "/?token=<redacted> (303 + Set-Cookie)");
        splashText.setText("正在加载官方界面…");
        webView.loadUrl(url);
        openSessionFromIntentIfAny();
    }

    /**
     * The shell's own deep link is {@code /?session=<id>} (the session-link
     * plugin consumes it), so an intent just navigates the authenticated
     * WebView. Re-authentication is not needed: the cookie is already set.
     */
    private void openSessionFromIntentIfAny() {
        Intent intent = getIntent();
        if (intent == null) {
            return;
        }
        String sessionId = intent.getStringExtra("sessionId");
        if (sessionId == null || sessionId.isEmpty()) {
            return;
        }
        intent.removeExtra("sessionId");
        int port = RustHostManager.port(this);
        String url = "http://127.0.0.1:" + port + "/?session=" + Uri.encode(sessionId);
        Log.i(TAG, "[official] deep link session=" + sessionId);
        webView.loadUrl(url);
    }

    @Override
    protected void onNewIntent(Intent intent) {
        super.onNewIntent(intent);
        setIntent(intent);
        if (intent == null) {
            return;
        }
        if (intent.getBooleanExtra("reload", false)) {
            // A capture just created a newer session; reload the shell.
            webView.reload();
        }
        openSessionFromIntentIfAny();
    }

    @Override
    protected void onResume() {
        super.onResume();
        if (lightTheme != ThemeManager.isLight(this)) {
            recreate();
            return;
        }
        if (webView != null) {
            webView.onResume();
        }
        boolean wantOfficial = RustHostManager.enabled(this);
        if (wantOfficial != officialUiActive) {
            Log.i(TAG, "[official] host switch changed while away -> "
                    + (wantOfficial ? "official UI" : "disabled"));
            loadInitial();
        }
    }

    @Override
    protected void onPause() {
        if (webView != null) {
            webView.onPause();
        }
        super.onPause();
    }

    @Override
    protected void onDestroy() {
        destroyed = true;
        asrGeneration.incrementAndGet();
        DashScopeAsr.abort();
        handler.removeCallbacksAndMessages(null);
        shutdownTts();
        if (webView != null) {
            content.removeView(webView);
            webView.destroy();
            webView = null;
        }
        super.onDestroy();
    }

    private void handleWebBack() {
        WebView view = webView;
        if (view != null && view.canGoBack()) {
            view.goBack();
            return;
        }
        moveTaskToBack(true);
    }

    private int dp(int value) {
        return Math.round(value * getResources().getDisplayMetrics().density);
    }

    private void applyInsets(View view) {
        view.setOnApplyWindowInsetsListener((target, insets) -> {
            Insets bars =
                    insets.getInsets(
                            WindowInsets.Type.systemBars() | WindowInsets.Type.displayCutout());
            int bottom = bars.bottom;
            if (insets.isVisible(WindowInsets.Type.ime())) {
                bottom = Math.max(bottom, insets.getInsets(WindowInsets.Type.ime()).bottom);
            }
            target.setPadding(bars.left, bars.top, bars.right, bottom);
            return insets;
        });
        view.requestApplyInsets();
    }

    private void requestNotificationPermission() {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU
                && checkSelfPermission("android.permission.POST_NOTIFICATIONS")
                        != PackageManager.PERMISSION_GRANTED) {
            requestPermissions(
                    new String[] {"android.permission.POST_NOTIFICATIONS"}, 0x4E42);
        }
    }

    // ---------------------------------------------------------------- permissions

    @Override
    protected void onActivityResult(int requestCode, int resultCode, Intent data) {
        super.onActivityResult(requestCode, resultCode, data);
        if (requestCode == REQUEST_RECORD_AUDIO) {
            if (checkSelfPermission("android.permission.RECORD_AUDIO")
                    == PackageManager.PERMISSION_GRANTED) {
                beginVoice();
            } else {
                reportNoMicPermission();
            }
        } else if (requestCode == REQUEST_FILE_CHOOSER) {
            ValueCallback<Uri[]> pending = pendingFileChooser;
            pendingFileChooser = null;
            if (pending != null) {
                Uri[] picked = WebChromeClient.FileChooserParams.parseResult(resultCode, data);
                pending.onReceiveValue(picked);
                Log.i(TAG, "[webview] file chooser returned "
                        + (picked == null ? "nothing" : picked.length + " item(s)"));
            }
        }
    }

    @Override
    public void onRequestPermissionsResult(
            int requestCode, String[] permissions, int[] grantResults) {
        super.onRequestPermissionsResult(requestCode, permissions, grantResults);
        if (requestCode == REQUEST_RECORD_AUDIO) {
            if (grantResults.length > 0 && grantResults[0] == PackageManager.PERMISSION_GRANTED) {
                beginVoice();
            } else {
                reportNoMicPermission();
            }
        } else if (requestCode == REQUEST_WEBVIEW_MIC) {
            PermissionRequest pending = pendingWebMicRequest;
            pendingWebMicRequest = null;
            boolean granted =
                    grantResults.length > 0
                            && grantResults[0] == PackageManager.PERMISSION_GRANTED;
            if (pending != null) {
                try {
                    if (granted) {
                        pending.grant(new String[] {PermissionRequest.RESOURCE_AUDIO_CAPTURE});
                        Log.i(TAG, "[webview] microphone granted to " + pending.getOrigin());
                    } else {
                        pending.deny();
                        Log.w(TAG, "[webview] microphone denied by the user");
                    }
                } catch (Throwable error) {
                    Log.w(TAG, "[webview] microphone grant failed: " + error);
                }
            }
        }
    }

    /** The voice page needs an explicit error, not only a native toast. */
    private void reportNoMicPermission() {
        Toast.makeText(this, "没有麦克风权限", Toast.LENGTH_SHORT).show();
        eval("window.__nearbyAsrError && window.__nearbyAsrError("
                + JSONObject.quote("没有麦克风权限")
                + ")");
    }

    private void beginVoice() {
        final int generation = asrGeneration.incrementAndGet();
        DashScopeAsr.startWithVad(
                this,
                new DashScopeAsr.Listener() {
                    private boolean stale() {
                        return generation != asrGeneration.get() || destroyed;
                    }

                    @Override
                    public void onStarted() {
                        if (stale()) return;
                        eval("window.__nearbyAsrStarted && window.__nearbyAsrStarted()");
                    }

                    @Override
                    public void onPartial(String text) {
                        if (stale()) return;
                        eval("window.__nearbyAsrPartial && window.__nearbyAsrPartial("
                                + JSONObject.quote(text) + ")");
                    }

                    @Override
                    public void onFinal(String text) {
                        if (stale()) return;
                        eval("window.__nearbyVoice && window.__nearbyVoice("
                                + JSONObject.quote(text) + ")");
                    }

                    @Override
                    public void onDone() {
                        if (stale()) return;
                        eval("window.__nearbyAsrDone && window.__nearbyAsrDone()");
                    }

                    @Override
                    public void onError(String message) {
                        if (stale()) return;
                        eval("window.__nearbyAsrError && window.__nearbyAsrError("
                                + JSONObject.quote(message) + ")");
                    }
                });
    }

    private void eval(String script) {
        // ASR and TTS callbacks can arrive on a worker thread after the activity
        // was destroyed; never touch a torn-down WebView.
        runOnUiThread(
                () -> {
                    if (destroyed || webView == null) {
                        return;
                    }
                    webView.evaluateJavascript(script, null);
                });
    }


    // -------------------------------------------------------------------- tts

    private static final class Utterance {
        final String id;
        final String text;

        Utterance(String id, String text) {
            this.id = id;
            this.text = text;
        }
    }

    /**
     * One engine per activity, created after super.onCreate and shut down in
     * onDestroy. The callback can arrive after the activity is gone, so it
     * re-checks the field before touching it.
     */
    private void initTts() {
        if (tts != null) {
            return;
        }
        tts =
                new TextToSpeech(
                        getApplicationContext(),
                        status -> runOnUiThread(() -> onTtsInit(status)));
    }

    /** Runs on the UI thread so ttsReady and pendingSpeech have one owner. */
    private void onTtsInit(int status) {
        TextToSpeech engine = tts;
        if (destroyed || engine == null) {
            if (engine != null) {
                engine.shutdown();
                if (tts == engine) {
                    tts = null;
                }
            }
            return;
        }
        if (status != TextToSpeech.SUCCESS) {
            Log.w(TAG, "TTS unavailable, status=" + status);
            engine.shutdown();
            tts = null;
            while (!pendingSpeech.isEmpty()) {
                Utterance pending = pendingSpeech.poll();
                if (pending != null) {
                    notifyTts("error", pending.id);
                }
            }
            return;
        }
        int language = engine.setLanguage(Locale.SIMPLIFIED_CHINESE);
        if (language == TextToSpeech.LANG_MISSING_DATA
                || language == TextToSpeech.LANG_NOT_SUPPORTED) {
            int fallback = engine.setLanguage(Locale.getDefault());
            if (fallback == TextToSpeech.LANG_MISSING_DATA
                    || fallback == TextToSpeech.LANG_NOT_SUPPORTED) {
                Log.w(TAG, "no usable TTS language installed");
            }
        }
        engine.setSpeechRate(1.05f);
        engine.setOnUtteranceProgressListener(
                new UtteranceProgressListener() {
                    @Override
                    public void onStart(String utteranceId) {
                        notifyTts("start", utteranceId);
                    }

                    @Override
                    public void onDone(String utteranceId) {
                        notifyTts("done", utteranceId);
                    }

                    @Override
                    public void onError(String utteranceId) {
                        notifyTts("error", utteranceId);
                    }

                    @Override
                    public void onError(String utteranceId, int errorCode) {
                        Log.w(TAG, "TTS error " + errorCode + " for " + utteranceId);
                        notifyTts("error", utteranceId);
                    }
                });
        ttsReady = true;
        while (!pendingSpeech.isEmpty()) {
            Utterance pending = pendingSpeech.poll();
            if (pending != null) {
                speakNow(pending);
            }
        }
        Log.i(TAG, "TTS ready");
    }

    private void shutdownTts() {
        ttsReady = false;
        pendingSpeech.clear();
        TextToSpeech engine = tts;
        tts = null;
        if (engine != null) {
            engine.stop();
            engine.shutdown();
        }
    }

    /** Queues before the engine is ready, then flushes in order. */
    private void speakWhenReady(Utterance utterance) {
        if (tts == null) {
            // The engine died between speak() and this UI-thread hop; tell the
            // page so it can stop counting the sentence as outstanding.
            notifyTts("error", utterance.id);
            return;
        }
        if (!ttsReady) {
            // A whole reply can arrive while a slow engine initialises; the
            // page sends short sentences, so keeping all of them is cheap and
            // avoids losing the start of the answer.
            pendingSpeech.add(utterance);
            return;
        }
        speakNow(utterance);
    }

    private void speakNow(Utterance utterance) {
        TextToSpeech engine = tts;
        if (engine == null || !ttsReady) {
            return;
        }
        engine.speak(utterance.text, TextToSpeech.QUEUE_ADD, null, utterance.id);
    }

    /**
     * Utterance callbacks arrive on a binder thread; marshal to the WebView
     * thread and tell the page which sentence actually started playing.
     */
    private void notifyTts(String event, String utteranceId) {
        if (destroyed || utteranceId == null || utteranceId.isEmpty()) {
            return;
        }
        String quoted = JSONObject.quote(utteranceId);
        String script;
        if ("start".equals(event)) {
            script = "window.__nearbyTtsStart && window.__nearbyTtsStart(" + quoted + ")";
        } else if ("done".equals(event)) {
            script = "window.__nearbyTtsDone && window.__nearbyTtsDone(" + quoted + ")";
        } else {
            script = "window.__nearbyTtsError && window.__nearbyTtsError(" + quoted + ")";
        }
        eval(script);
    }

    // ---------------------------------------------------------------- sidebar

    /**
     * JavaScript that opens the official shell's left sidebar.
     *
     * <p>It no longer depends on {@code button[aria-label="打开侧边栏"]}: that
     * label is localized and can change with the UI language or a shell
     * release. The stable contract is the shell's own {@code data-sidebar-opener}
     * / {@code data-sidebar-toggle} attributes (the shell uses them to restore
     * focus after the drawer closes); the localized labels are only a fallback.
     * The returned string tells the Java side which path was taken.
     */
    private static final String OPEN_SIDEBAR_JS =
            "(function(){"
                    + "function vis(el){if(!el)return false;var r=el.getBoundingClientRect();"
                    + "if(r.width<4||r.height<4)return false;var s=window.getComputedStyle(el);"
                    + "if(s.display==='none'||s.visibility==='hidden')return false;"
                    + "if(parseFloat(s.opacity||'1')<0.05)return false;"
                    + "return s.pointerEvents!=='none';}"
                    + "function fire(el){if(!el)return false;"
                    + "if(typeof el.click==='function'){el.click();}"
                    + "else{el.dispatchEvent(new MouseEvent('click',"
                    + "{bubbles:true,cancelable:true,view:window}));}return true;}"
                    + "function label(el){return (el&&el.getAttribute&&"
                    + "el.getAttribute('aria-label'))||'';}"
                    + "try{"
                    + "var mask=document.querySelector('[data-sidebar-mask]');"
                    + "if(vis(mask))return 'already-open';"
                    + "var openers=['[data-sidebar-opener]',"
                    + "'button[aria-label=\"打开侧边栏\"]',"
                    + "'button[aria-label=\"Open sidebar\"]'];"
                    + "for(var i=0;i<openers.length;i++){"
                    + "var list=document.querySelectorAll(openers[i]);"
                    + "for(var j=0;j<list.length;j++){if(vis(list[j])){"
                    + "fire(list[j]);return 'opened:'+openers[i];}}}"
                    + "var toggles=document.querySelectorAll('[data-sidebar-toggle]');"
                    + "for(var k=0;k<toggles.length;k++){if(!vis(toggles[k]))continue;"
                    + "if(/收起|collapse/i.test(label(toggles[k])))return 'already-open';"
                    + "fire(toggles[k]);return 'opened:toggle';}"
                    + "var buttons=document.querySelectorAll('button[aria-label]');"
                    + "for(var n=0;n<buttons.length;n++){var b=buttons[n];"
                    + "var text=label(b);if(!vis(b))continue;"
                    + "if(b.hasAttribute&&b.hasAttribute('data-sidebar-right-toggle'))continue;"
                    + "if(/右侧|right/i.test(text))continue;"
                    + "if(!/侧边栏|sidebar/i.test(text))continue;"
                    + "if(/收起|collapse/i.test(text))return 'already-open';"
                    + "if(/打开|open/i.test(text)){fire(b);return 'opened:label';}}"
                    + "return 'missing';"
                    + "}catch(e){return 'error:'+(e&&e.message?e.message:String(e));}"
                    + "})()";

    /** Runs {@link #OPEN_SIDEBAR_JS} and falls back to a native session list. */
    private void openOfficialSidebar() {
        if (destroyed || webView == null) {
            return;
        }
        webView.evaluateJavascript(
                OPEN_SIDEBAR_JS,
                result -> {
                    if (destroyed) {
                        return;
                    }
                    String value = result == null ? "" : result.trim();
                    if (value.length() >= 2
                            && value.charAt(0) == '"'
                            && value.charAt(value.length() - 1) == '"') {
                        value = value.substring(1, value.length() - 1);
                    }
                    if (value.startsWith("opened")) {
                        Log.i(TAG, "[official] sidebar opened via " + value);
                    } else if (value.equals("already-open")) {
                        Log.i(TAG, "[official] sidebar already open");
                    } else {
                        Log.w(TAG, "[official] sidebar toggle not found (" + value
                                + "); showing the native session list");
                        showNativeSessionDrawer();
                    }
                });
    }

    /**
     * Native fallback for {@link #openOfficialSidebar()}. The old aggregated hub
     * is gone, so this is deliberately small: list the Host's sessions in a
     * native dialog and open the chosen one through the shell's
     * {@code /?session=<id>} deep link. It is only reached when the shell no
     * longer exposes any sidebar toggle, so the menu entry still does something.
     */
    private void showNativeSessionDrawer() {
        if (destroyed || isFinishing()) {
            return;
        }
        final List<String> ids = new ArrayList<>();
        final List<String> labels = new ArrayList<>();
        readHostSessions(ids, labels);
        AlertDialog.Builder builder = new AlertDialog.Builder(this);
        if (ids.isEmpty()) {
            builder.setTitle("会话")
                    .setMessage("官方界面没有找到侧栏开关，本机 Host 也还没有会话。")
                    .setPositiveButton(
                            "重新加载界面",
                            (dialog, which) -> {
                                if (webView != null) {
                                    webView.reload();
                                }
                            })
                    .setNegativeButton("关闭", null)
                    .show();
            return;
        }
        builder.setTitle("会话（原生备用列表）")
                .setItems(
                        labels.toArray(new String[0]),
                        (dialog, which) -> {
                            int port = RustHostManager.port(MainActivity.this);
                            String sessionId = ids.get(which);
                            Log.i(TAG, "[official] native drawer -> session=" + sessionId);
                            if (webView != null) {
                                webView.loadUrl(
                                        "http://127.0.0.1:" + port + "/?session="
                                                + Uri.encode(sessionId));
                            }
                        })
                .setNegativeButton("关闭", null)
                .show();
    }

    /** Reads {@code files/rhost/sessions.json} into ids + display labels. */
    private void readHostSessions(List<String> ids, List<String> labels) {
        File file = new File(getFilesDir(), "rhost/sessions.json");
        if (!file.isFile()) {
            return;
        }
        try {
            String text = new String(Files.readAllBytes(file.toPath()), StandardCharsets.UTF_8);
            JSONArray sessions = new JSONObject(text).optJSONArray("sessions");
            if (sessions == null) {
                return;
            }
            List<JSONObject> rows = new ArrayList<>();
            for (int i = 0; i < sessions.length(); i++) {
                JSONObject row = sessions.optJSONObject(i);
                if (row != null) {
                    rows.add(row);
                }
            }
            rows.sort(
                    (a, b) -> Long.compare(b.optLong("updated_at"), a.optLong("updated_at")));
            SimpleDateFormat format = new SimpleDateFormat("MM-dd HH:mm", Locale.getDefault());
            for (JSONObject row : rows) {
                String id = row.optString("session_id", "");
                if (id.isEmpty()) {
                    continue;
                }
                String title = row.isNull("title") ? "" : row.optString("title", "").trim();
                if (title.isEmpty()) {
                    title = "未命名会话";
                }
                long updated = row.optLong("updated_at");
                ids.add(id);
                labels.add(updated > 0
                        ? title + " · " + format.format(new Date(updated))
                        : title);
            }
        } catch (Throwable error) {
            Log.w(TAG, "[official] cannot read sessions.json for the native fallback", error);
        }
    }

    // ----------------------------------------------------------------- bridge

    private class NativeBridge {
        @JavascriptInterface
        public void openSettings() {
            runOnUiThread(
                    () -> startActivity(new Intent(MainActivity.this, SettingsActivity.class)));
        }

        /**
         * Compatibility for the phone-bridge plugin's "手机 · 全部会话" entry.
         * The old aggregated hub is gone; the official shell has its own
         * session sidebar, so this opens that instead (same user intent).
         * Selection never relies on the localized aria-label alone: see
         * {@link MainActivity#openOfficialSidebar()}.
         */
        @JavascriptInterface
        public void openSessionsHub() {
            runOnUiThread(MainActivity.this::openOfficialSidebar);
        }

        /**
         * Returns the utterance id immediately so the page can measure when
         * that exact sentence starts playing. Returns "" when there is
         * nothing to say.
         */
        @JavascriptInterface
        public String speak(String text) {
            if (text == null || text.trim().isEmpty() || destroyed || tts == null) {
                return "";
            }
            final String value = text.trim();
            final String id = "nearby-" + speechSeq.incrementAndGet();
            runOnUiThread(() -> speakWhenReady(new Utterance(id, value)));
            return id;
        }

        @JavascriptInterface
        public void stopSpeak() {
            runOnUiThread(
                    () -> {
                        pendingSpeech.clear();
                        if (tts != null) {
                            tts.stop();
                        }
                    });
        }

        /** Lets the page show whether speech is actually available. */
        @JavascriptInterface
        public boolean ttsAvailable() {
            return ttsReady;
        }

        @JavascriptInterface
        public void startVoice() {
            runOnUiThread(
                    () -> {
                        if (checkSelfPermission("android.permission.RECORD_AUDIO")
                                != PackageManager.PERMISSION_GRANTED) {
                            requestPermissions(
                                    new String[] {"android.permission.RECORD_AUDIO"},
                                    REQUEST_RECORD_AUDIO);
                            return;
                        }
                        beginVoice();
                    });
        }

        @JavascriptInterface
        public void stopVoice() {
            runOnUiThread(DashScopeAsr::stop);
        }

        /** Drops the current utterance without delivering a final transcript. */
        @JavascriptInterface
        public void abortVoice() {
            asrGeneration.incrementAndGet();
            runOnUiThread(DashScopeAsr::abort);
        }
    }
}
