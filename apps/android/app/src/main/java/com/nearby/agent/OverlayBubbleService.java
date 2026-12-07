package com.nearby.agent;

import android.app.Notification;
import android.app.NotificationChannel;
import android.app.NotificationManager;
import android.app.PendingIntent;
import android.app.Service;
import android.content.Context;
import android.content.Intent;
import android.content.SharedPreferences;
import android.content.res.Configuration;
import android.graphics.Bitmap;
import android.graphics.BitmapFactory;
import android.graphics.Color;
import android.graphics.PixelFormat;
import android.graphics.Typeface;
import android.graphics.drawable.GradientDrawable;
import android.os.Handler;
import android.os.IBinder;
import android.os.Looper;
import android.provider.Settings;
import android.text.TextUtils;
import android.util.Base64;
import android.util.DisplayMetrics;
import android.util.Log;
import android.view.Gravity;
import android.view.MotionEvent;
import android.view.View;
import android.view.ViewGroup;
import android.view.WindowManager;
import android.view.inputmethod.EditorInfo;
import android.view.inputmethod.InputMethodManager;
import android.widget.EditText;
import android.widget.FrameLayout;
import android.widget.ImageView;
import android.widget.LinearLayout;
import android.widget.ScrollView;
import android.widget.TextView;
import android.widget.Toast;

import org.json.JSONArray;
import org.json.JSONObject;

import com.nearby.agent.core.DeviceBridge;

import java.io.ByteArrayOutputStream;
import java.io.File;
import java.util.ArrayList;
import java.util.HashSet;
import java.util.List;
import java.util.Set;

/**
 * 悬浮球：在其他应用之上留一个小球，点开即可对着 Agent 说话或打字，
 * 直接创建 capture + task 并派发，不需要切回 Nearby Agent。
 */
public class OverlayBubbleService extends Service {
    public static final String TAG = "OverlayBubble";

    private static final String PREFS = "overlay";
    private static final String KEY_ENABLED = "enabled";
    private static final String KEY_X = "x";
    private static final String KEY_Y = "y";
    private static final String KEY_LANDSCAPE = "landscape";
    private static final String KEY_SIDE = "side";
    private static final String KEY_HIDDEN_APPS = "hidden_apps";
    private static final int NOTIFICATION_ID = 0x4E42;
    private static final String CHANNEL = "overlay-bubble";
    private static final String ACTION_STOP = "com.nearby.agent.action.OVERLAY_STOP";
    public static final String ACTION_ATTACH = "com.nearby.agent.action.OVERLAY_ATTACH";

    private static final int BUBBLE_DP = 52;

    private final Handler main = new Handler(Looper.getMainLooper());
    private final StringBuilder voiceBuffer = new StringBuilder();

    private WindowManager windowManager;
    private TextView bubble;
    private LinearLayout panel;
    private EditText input;
    private ImageView micButton;
    private LinearLayout statusRow;
    private TextView voiceStatus;
    private View voiceDot;
    private boolean recording;
    private volatile boolean snapshotInFlight;
    private volatile boolean pendingPanel;
    private volatile boolean snapshotDiscard;
    private String snapshotPath = "";
    private LinearLayout snapshotRow;
    private ImageView snapshotThumb;
    private View snapshotPreview;

    private final Runnable chatPoll =
            new Runnable() {
                @Override
                public void run() {
                    refreshOverlayChat();
                    main.postDelayed(this, 3000);
                }
            };
    private final Runnable visibilityTick =
            new Runnable() {
                @Override
                public void run() {
                    syncBubbleVisibility();
                    main.postDelayed(this, 800);
                }
            };

    private final Runnable panelFallback =
            new Runnable() {
                @Override
                public void run() {
                    if (panel != null || !pendingPanel) {
                        return;
                    }
                    snapshotDiscard = true;
                    pendingPanel = false;
                    if (bubble != null) {
                        bubble.setVisibility(View.VISIBLE);
                    }
                    showPanel();
                }
            };
    private String attachmentPath = "";
    private LinearLayout attachmentRow;
    private ImageView attachmentThumb;
    private WindowManager.LayoutParams bubbleParams;
    private WindowManager.LayoutParams panelParams;
    private ThemeManager.Palette palette;

    private LinearLayout progressCard;
    private TextView progressStatus;
    private TextView progressBody;
    private View progressDot;
    private String progressSessionId = "";
    private long progressSeq;
    private String progressLatest = "";
    private String progressState = "running";
    private final List<String> progressMessages = new ArrayList<>();
    private boolean progressExpanded;
    private boolean progressRunning;

    private LinearLayout messageList;
    private TextView newMessageChip;
    private boolean chatStickToBottom = true;
    private boolean chatHasNew;
    private String chatSignature = "";
    private ScrollView messageScroll;
    private final List<ChatLine> chatLines = new ArrayList<>();
    private String chatSessionId = "";
    private long chatLatestSeq;
    private long chatSeenSeq;
    private boolean chatInitialized;
    private boolean chatRunning;
    private boolean chatUnread;
    private boolean chatLoading;

    private static final class ChatLine {
        final String role;
        final String text;

        ChatLine(String role, String text) {
            this.role = role;
            this.text = text;
        }
    }
    // ---- public API -------------------------------------------------------

    public static boolean isEnabled(Context context) {
        return prefs(context).getBoolean(KEY_ENABLED, false);
    }

    public static void setEnabled(Context context, boolean enabled) {
        prefs(context).edit().putBoolean(KEY_ENABLED, enabled).apply();
    }

    public static int style(Context context) {
        return prefs(context).getInt("style", 0);
    }

    public static void setStyle(Context context, int style) {
        prefs(context).edit().putInt("style", style == 1 ? 1 : 0).apply();
    }

    public static Set<String> hiddenApps(Context context) {
        Set<String> stored = prefs(context).getStringSet(KEY_HIDDEN_APPS, null);
        return stored == null ? new HashSet<>() : new HashSet<>(stored);
    }

    public static int hiddenAppCount(Context context) {
        return hiddenApps(context).size();
    }

    public static void clearHiddenApps(Context context) {
        prefs(context).edit().remove(KEY_HIDDEN_APPS).apply();
    }

    public static boolean canDrawOverlays(Context context) {
        return Settings.canDrawOverlays(context);
    }

    /** Starts the bubble; the caller must be foreground (Android 12+ FGS rule). */
    public static void start(Context context) {
        Intent intent = new Intent(context, OverlayBubbleService.class);
        try {
            context.startForegroundService(intent);
        } catch (Exception error) {
            Log.w(TAG, "cannot start overlay service", error);
            Toast.makeText(context, "悬浮球启动失败：" + error.getMessage(), Toast.LENGTH_LONG).show();
        }
    }

    /** Called from the app UI: honours the persisted toggle. */
    public static void startIfEnabled(Context context) {
        if (isEnabled(context) && canDrawOverlays(context)) {
            start(context);
        }
    }

    public static void stop(Context context) {
        setEnabled(context, false);
        context.stopService(new Intent(context, OverlayBubbleService.class));
    }

    // ---- lifecycle --------------------------------------------------------

    @Override
    public void onCreate() {
        super.onCreate();
        windowManager = (WindowManager) getSystemService(WINDOW_SERVICE);
        startForeground(NOTIFICATION_ID, notification());
        addBubble();
        cleanupSnapshots();
        main.post(visibilityTick);
        main.post(chatPoll);
    }

    @Override
    public int onStartCommand(Intent intent, int flags, int startId) {
        if (intent != null && ACTION_ATTACH.equals(intent.getAction())) {
            String path = intent.getStringExtra("path");
            main.post(() -> setAttachment(path));
            return START_NOT_STICKY;
        }
        if (intent != null && ACTION_STOP.equals(intent.getAction())) {
            stop(this);
            return START_NOT_STICKY;
        }
        if (!canDrawOverlays(this)) {
            Log.w(TAG, "overlay permission missing");
            setEnabled(this, false);
            stopSelf();
            return START_NOT_STICKY;
        }
        if (bubble == null) {
            addBubble();
        }
        return START_NOT_STICKY;
    }

    @Override
    public IBinder onBind(Intent intent) {
        return null;
    }

    @Override
    public void onDestroy() {
        main.removeCallbacksAndMessages(null);
        hidePanel();
        hideProgress();
        removeSnapshotPreview();
        if (bubble != null) {
            try {
                windowManager.removeView(bubble);
            } catch (Exception ignored) {
                // Already detached.
            }
            bubble = null;
        }
        super.onDestroy();
    }

    // ---- bubble -----------------------------------------------------------

    private void addBubble() {
        if (bubble != null || windowManager == null) {
            return;
        }
        bubble = new TextView(this);
        palette = ThemeManager.palette(this);
        boolean minimal = style(this) == 1;
        bubble.setText(minimal ? "●" : "N");
        bubble.setTextColor(palette.light ? Color.WHITE : 0xFF0B1020);
        bubble.setTextSize(minimal ? 12 : 18);
        bubble.setTypeface(null, Typeface.BOLD);
        bubble.setGravity(Gravity.CENTER);
        GradientDrawable shape = new GradientDrawable();
        shape.setShape(GradientDrawable.OVAL);
        shape.setColor(palette.accent);
        shape.setStroke(dp(1), palette.light ? 0x22000000 : 0x55FFFFFF);
        bubble.setBackground(shape);
        bubble.setElevation(dp(8));

        bubbleParams =
                new WindowManager.LayoutParams(
                        dp(BUBBLE_DP),
                        dp(BUBBLE_DP),
                        WindowManager.LayoutParams.TYPE_APPLICATION_OVERLAY,
                        WindowManager.LayoutParams.FLAG_NOT_FOCUSABLE,
                        PixelFormat.TRANSLUCENT);
        bubbleParams.gravity = Gravity.TOP | Gravity.START;
        bubbleParams.x =
                clamp(
                        prefs().getInt(KEY_X, screenWidth() - dp(BUBBLE_DP + 12)),
                        0,
                        Math.max(0, screenWidth() - dp(BUBBLE_DP)));
        bubbleParams.y =
                clamp(
                        prefs().getInt(KEY_Y, dp(180)),
                        0,
                        Math.max(0, screenHeight() - dp(BUBBLE_DP)));
        snapToEdge(true);
        bubble.setOnTouchListener(new DragListener());
        try {
            windowManager.addView(bubble, bubbleParams);
            snapToEdge(true);
        } catch (Exception error) {
            Log.w(TAG, "cannot add bubble", error);
            bubble = null;
        }
    }

    private void syncBubbleVisibility() {
        if (bubble == null) {
            return;
        }
        String pkg = NearbyAccessibilityService.currentPackage();
        boolean hidden =
                pkg != null
                        && !pkg.isEmpty()
                        && hiddenApps(this).contains(pkg);
        if (hidden) {
            if (panel != null) {
                hidePanel();
            }
            if (bubble.getVisibility() != View.GONE) {
                bubble.setVisibility(View.GONE);
            }
            return;
        }
        if (panel == null
                && !snapshotInFlight
                && !pendingPanel
                && bubble.getVisibility() != View.VISIBLE) {
            bubble.setVisibility(View.VISIBLE);
        }
    }

    /** Long-press on the bubble hides it in the current foreground app (or restores it). */
    private void toggleHiddenCurrentApp() {
        String pkg = NearbyAccessibilityService.currentPackage();
        if (pkg == null || pkg.isEmpty()) {
            toast("需要开启无障碍才能识别当前 App");
            return;
        }
        Set<String> hidden = hiddenApps(this);
        boolean nowHidden;
        if (hidden.remove(pkg)) {
            nowHidden = false;
        } else {
            hidden.add(pkg);
            nowHidden = true;
        }
        prefs().edit().putStringSet(KEY_HIDDEN_APPS, hidden).apply();
        if (nowHidden) {
            if (panel != null) {
                hidePanel();
            }
            if (bubble != null) {
                bubble.setVisibility(View.GONE);
            }
            toast("已在此 App 隐藏悬浮球（设置里可恢复）");
        } else {
            if (bubble != null) {
                bubble.setVisibility(View.VISIBLE);
            }
            toast("已在此 App 显示悬浮球");
        }
    }

    private final class DragListener implements View.OnTouchListener {
        private int startX;
        private int startY;
        private float downX;
        private float downY;
        private boolean moved;
        private boolean longPressed;

        private final Runnable longPress =
                new Runnable() {
                    @Override
                    public void run() {
                        if (moved || longPressed) {
                            return;
                        }
                        longPressed = true;
                        if (bubble != null) {
                            bubble.performHapticFeedback(
                                    android.view.HapticFeedbackConstants.LONG_PRESS);
                        }
                        toggleHiddenCurrentApp();
                    }
                };

        @Override
        public boolean onTouch(View view, MotionEvent event) {
            switch (event.getActionMasked()) {
                case MotionEvent.ACTION_DOWN:
                    startX = bubbleParams.x;
                    startY = bubbleParams.y;
                    downX = event.getRawX();
                    downY = event.getRawY();
                    moved = false;
                    longPressed = false;
                    view.postDelayed(longPress, 650);
                    return true;
                case MotionEvent.ACTION_MOVE:
                    int dx = (int) (event.getRawX() - downX);
                    int dy = (int) (event.getRawY() - downY);
                    if (!moved && Math.abs(dx) + Math.abs(dy) > dp(6)) {
                        moved = true;
                        view.removeCallbacks(longPress);
                    }
                    if (moved) {
                        bubbleParams.x = clamp(startX + dx, 0, screenWidth() - dp(BUBBLE_DP));
                        bubbleParams.y = clamp(startY + dy, 0, screenHeight() - dp(BUBBLE_DP));
                        try {
                            windowManager.updateViewLayout(bubble, bubbleParams);
                        } catch (Exception ignored) {
                            // View detached mid-drag.
                        }
                    }
                    return true;
                case MotionEvent.ACTION_UP:
                    view.removeCallbacks(longPress);
                    if (moved) {
                        snapToEdge(false);
                        return true;
                    }
                    if (longPressed) {
                        return true;
                    }
                    if (panel == null) {
                        if (!snapshotInFlight) {
                            pendingPanel = true;
                            snapshotDiscard = false;
                            if (bubble != null) {
                                bubble.setVisibility(View.INVISIBLE);
                            }
                            captureSnapshot();
                            main.postDelayed(panelFallback, 1500);
                        }
                    } else {
                        hidePanel();
                    }
                    return true;
                case MotionEvent.ACTION_CANCEL:
                    view.removeCallbacks(longPress);
                    if (bubble != null && panel == null && !pendingPanel) {
                        bubble.setVisibility(View.VISIBLE);
                    }
                    return true;
                default:
                    return false;
            }
        }
    }

    // ---- snapshots --------------------------------------------------------

    /** Grab one frame on tap, before the panel covers the screen. */
    private void captureSnapshot() {
        if (snapshotInFlight) {
            return;
        }
        File dir = getExternalFilesDir(null);
        if (dir == null) {
            return;
        }
        File snapshots = new File(dir, "overlay_snapshots");
        if (!snapshots.isDirectory() && !snapshots.mkdirs()) {
            return;
        }
        File target = new File(snapshots, "snap-" + System.currentTimeMillis() + ".png");
        snapshotInFlight = true;
        new Thread(
                        () -> {
                            File captured = null;
                            try {
                                String command =
                                        "screencap -p '" + target.getAbsolutePath() + "'";
                                String raw = DeviceBridge.shizukuExec(command, "8000");
                                JSONObject result = new JSONObject(raw);
                                if (result.optBoolean("ok", false) && target.isFile()) {
                                    captured = target;
                                } else {
                                    Log.w(TAG, "shizuku snapshot unavailable: "
                                            + result.optString("error"));
                                }
                            } catch (Exception error) {
                                Log.w(TAG, "shizuku snapshot failed", error);
                            }
                            if (captured == null) {
                                // No Shizuku on the device: reuse the device-tool
                                // MediaProjection armed from Settings.
                                try {
                                    captured = ScreenCaptureService.captureToolFrame("overlay");
                                } catch (Exception fallback) {
                                    Log.w(TAG, "projection snapshot failed: "
                                            + fallback.getMessage());
                                }
                            }
                            final File frame = captured;
                            main.post(
                                    () -> {
                                        snapshotInFlight = false;
                                        main.removeCallbacks(panelFallback);
                                        boolean discard =
                                                snapshotDiscard
                                                        || panel != null
                                                        || frame == null
                                                        || !frame.isFile()
                                                        || frame.length() <= 0;
                                        if (discard) {
                                            // Never keep a frame that raced with our panel/bubble.
                                            //noinspection ResultOfMethodCallIgnored
                                            target.delete();
                                            snapshotDiscard = false;
                                        } else {
                                            snapshotPath = frame.getAbsolutePath();
                                            renderSnapshot();
                                        }
                                        if (bubble != null) {
                                            bubble.setVisibility(View.VISIBLE);
                                        }
                                        if (pendingPanel && panel == null) {
                                            pendingPanel = false;
                                            showPanel();
                                        }
                                    });
                        },
                        "overlay-snapshot")
                .start();
    }

    /** Drop unclaimed snapshots after a few hours so the private dir does not grow. */
    private void cleanupSnapshots() {
        File dir = getExternalFilesDir(null);
        if (dir == null) {
            return;
        }
        File snapshots = new File(dir, "overlay_snapshots");
        File[] files = snapshots.listFiles();
        if (files == null) {
            return;
        }
        long cutoff = System.currentTimeMillis() - 2 * 60 * 60 * 1000L;
        for (File file : files) {
            if (file.isFile() && file.lastModified() < cutoff) {
                //noinspection ResultOfMethodCallIgnored
                file.delete();
            }
        }
    }

    // ---- panel ------------------------------------------------------------

    private void showPanel() {
        if (panel != null || windowManager == null) {
            return;
        }
        palette = ThemeManager.palette(this);
        LinearLayout box = new LinearLayout(this);
        box.setOrientation(LinearLayout.VERTICAL);
        box.setBackground(round(palette.panel, 24, palette.light ? 0xFFDCE3EE : 0xFF2C3A52));
        box.setElevation(dp(14));
        box.setPadding(dp(18), dp(16), dp(18), dp(16));

        LinearLayout head = new LinearLayout(this);
        head.setOrientation(LinearLayout.HORIZONTAL);
        head.setGravity(Gravity.CENTER_VERTICAL);
        TextView panelTitle = label("Agent · 点击进入完整会话", 14, palette.text, true);
        panelTitle.setOnClickListener(v -> openFullApp());
        head.addView(panelTitle, weight(1));
        TextView close = iconButton("✕");
        close.setOnClickListener(v -> hidePanel());
        head.addView(close);
        box.addView(head);

        messageScroll = new ScrollView(this);
        messageList = new LinearLayout(this);
        messageList.setOrientation(LinearLayout.VERTICAL);
        messageList.setPadding(dp(2), dp(2), dp(2), dp(2));
        messageScroll.addView(messageList);
        LinearLayout.LayoutParams messageParams =
                new LinearLayout.LayoutParams(
                        ViewGroup.LayoutParams.MATCH_PARENT, 0, 1f);
        messageParams.topMargin = dp(6);
        box.addView(messageScroll, messageParams);
        messageScroll.setOnScrollChangeListener(
                (view, scrollX, scrollY, oldX, oldY) -> {
                    View child = messageScroll.getChildAt(0);
                    boolean atBottom =
                            child != null
                                    && child.getBottom() - (scrollY + messageScroll.getHeight())
                                            <= dp(24);
                    chatStickToBottom = atBottom;
                    if (atBottom && chatHasNew) {
                        chatHasNew = false;
                        updateNewMessageChip();
                    }
                });
        newMessageChip = label("有新消息 ↓", 10, palette.accent, true);
        newMessageChip.setGravity(Gravity.CENTER);
        newMessageChip.setPadding(dp(8), dp(4), dp(8), dp(4));
        newMessageChip.setVisibility(View.GONE);
        newMessageChip.setOnClickListener(
                view -> {
                    chatHasNew = false;
                    chatStickToBottom = true;
                    updateNewMessageChip();
                    if (messageScroll != null) {
                        messageScroll.fullScroll(View.FOCUS_DOWN);
                    }
                });
        box.addView(newMessageChip);
        chatStickToBottom = true;
        chatHasNew = false;
        chatSignature = "";
        renderOverlayChat();

        snapshotRow = new LinearLayout(this);
        snapshotRow.setOrientation(LinearLayout.HORIZONTAL);
        snapshotRow.setGravity(Gravity.CENTER_VERTICAL);
        snapshotRow.setVisibility(View.GONE);
        snapshotThumb = new ImageView(this);
        snapshotThumb.setScaleType(ImageView.ScaleType.CENTER_CROP);
        snapshotThumb.setOnClickListener(v -> showSnapshotPreview());
        LinearLayout.LayoutParams snapThumbParams =
                new LinearLayout.LayoutParams(dp(34), dp(34));
        snapshotRow.addView(snapshotThumb, snapThumbParams);
        TextView snapLabel = label("系统快照", 10, palette.dim, false);
        snapLabel.setVisibility(View.GONE);
        LinearLayout.LayoutParams snapLabelParams =
                new LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f);
        snapLabelParams.leftMargin = dp(10);
        snapshotRow.addView(snapLabel, snapLabelParams);
        TextView snapDelete = iconButton("×");
        snapDelete.setOnClickListener(v -> clearSnapshot());
        snapshotRow.addView(snapDelete, new LinearLayout.LayoutParams(dp(18), dp(18)));
        renderSnapshot();

        LinearLayout inputRow = new LinearLayout(this);
        inputRow.setOrientation(LinearLayout.HORIZONTAL);
        inputRow.setGravity(Gravity.CENTER_VERTICAL);
        LinearLayout.LayoutParams inputRowParams =
                new LinearLayout.LayoutParams(
                        ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT);
        inputRowParams.topMargin = dp(6);
        box.addView(inputRow, inputRowParams);
        LinearLayout.LayoutParams snapInline =
                new LinearLayout.LayoutParams(
                        ViewGroup.LayoutParams.WRAP_CONTENT, ViewGroup.LayoutParams.WRAP_CONTENT);
        snapInline.rightMargin = dp(4);
        inputRow.addView(snapshotRow, snapInline);

        TextView add = iconButton("+");
        add.setTextSize(18);
        add.setBackground(
                round(palette.light ? 0xFFEDF2FB : 0xFF1F2A3B, 12, palette.light ? 0xFFDCE3EE : 0xFF33415A));
        LinearLayout.LayoutParams addParams = new LinearLayout.LayoutParams(dp(32), dp(32));
        addParams.rightMargin = dp(8);
        add.setOnClickListener(v -> launchPicker());
        inputRow.addView(add, addParams);

        input = new EditText(this);
        input.setHint("说点什么…");
        input.setHintTextColor(palette.dim);
        input.setTextColor(palette.text);
        input.setTextSize(13);
        input.setBackground(
                round(
                        palette.light ? 0xFFF5F7FC : 0xFF0F141B,
                        14,
                        palette.light ? 0xFFE2E8F2 : 0xFF33415A));
        input.setPadding(dp(8), dp(5), dp(8), dp(5));
        input.setMinHeight(dp(36));
        input.setSingleLine(true);
        input.setMaxLines(1);
        input.setImeOptions(EditorInfo.IME_ACTION_SEND);
        input.setOnEditorActionListener(
                (view, actionId, event) -> {
                    send(input.getText().toString());
                    return true;
                });
        inputRow.addView(input, weight(1));

        attachmentRow = new LinearLayout(this);
        attachmentRow.setOrientation(LinearLayout.HORIZONTAL);
        attachmentRow.setGravity(Gravity.CENTER_VERTICAL);
        attachmentRow.setVisibility(View.GONE);
        LinearLayout.LayoutParams attachParams =
                new LinearLayout.LayoutParams(
                        ViewGroup.LayoutParams.WRAP_CONTENT, ViewGroup.LayoutParams.WRAP_CONTENT);
        attachParams.rightMargin = dp(4);
        inputRow.addView(attachmentRow, attachParams);
        attachmentThumb = new ImageView(this);
        attachmentThumb.setScaleType(ImageView.ScaleType.CENTER_CROP);
        TextView attachLabel = label("图片", 10, palette.dim, false);
        attachLabel.setVisibility(View.GONE);
        LinearLayout.LayoutParams attachLabelParams =
                new LinearLayout.LayoutParams(
                        ViewGroup.LayoutParams.WRAP_CONTENT, ViewGroup.LayoutParams.WRAP_CONTENT);
        attachLabelParams.rightMargin = dp(10);
        attachmentRow.addView(attachLabel, attachLabelParams);
        LinearLayout.LayoutParams thumbParams = new LinearLayout.LayoutParams(dp(32), dp(32));
        attachmentRow.addView(attachmentThumb, thumbParams);
        TextView remove = iconButton("×");
        remove.setOnClickListener(v -> clearAttachment(true));
        attachmentRow.addView(remove, new LinearLayout.LayoutParams(dp(24), dp(24)));
        renderAttachment();

        micButton = new ImageView(this);
        micButton.setScaleType(ImageView.ScaleType.CENTER_INSIDE);
        micButton.setPadding(dp(8), dp(8), dp(8), dp(8));
        micButton.setClickable(true);
        micButton.setFocusable(true);
        micButton.setOnClickListener(v -> toggleRecording());
        LinearLayout.LayoutParams micParams = new LinearLayout.LayoutParams(dp(38), dp(38));
        micParams.leftMargin = dp(8);
        inputRow.addView(micButton, micParams);
        updateMicButton();

        statusRow = new LinearLayout(this);
        statusRow.setOrientation(LinearLayout.HORIZONTAL);
        statusRow.setGravity(Gravity.CENTER_VERTICAL);
        LinearLayout.LayoutParams statusParams =
                new LinearLayout.LayoutParams(
                        ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT);
        statusParams.topMargin = dp(8);
        statusRow.setVisibility(View.GONE);
        box.addView(statusRow, statusParams);
        voiceDot = new View(this);
        setVoiceDot(palette.accent);
        LinearLayout.LayoutParams dotParams = new LinearLayout.LayoutParams(dp(8), dp(8));
        dotParams.rightMargin = dp(8);
        statusRow.addView(voiceDot, dotParams);
        voiceStatus = label("正在听…", 12, palette.dim, false);
        voiceStatus.setMaxLines(2);
        voiceStatus.setEllipsize(TextUtils.TruncateAt.END);
        statusRow.addView(voiceStatus);

        TextView sendButton = label("发送", 12, 0xFFFFFFFF, true);
        sendButton.setGravity(Gravity.CENTER);
        sendButton.setBackground(round(palette.accent, 12, palette.accent));
        LinearLayout.LayoutParams sendParams = new LinearLayout.LayoutParams(dp(44), dp(34));
        sendParams.leftMargin = dp(5);
        sendButton.setOnClickListener(v -> send(input.getText().toString()));
        inputRow.addView(sendButton, sendParams);

        box.setOnTouchListener(
                (view, event) -> {
                    if (event.getActionMasked() == MotionEvent.ACTION_OUTSIDE) {
                        hidePanel();
                    }
                    return false;
                });

        int width = Math.min(screenWidth() - dp(32), dp(300));
        int panelHeight = (int) (screenHeight() * 0.46);
        panelHeight = Math.min(panelHeight, screenHeight() - dp(80));
        panelHeight = Math.max(panelHeight, dp(240));
        panelParams =
                new WindowManager.LayoutParams(
                        width,
                        panelHeight,
                        WindowManager.LayoutParams.TYPE_APPLICATION_OVERLAY,
                        WindowManager.LayoutParams.FLAG_NOT_TOUCH_MODAL
                                | WindowManager.LayoutParams.FLAG_WATCH_OUTSIDE_TOUCH,
                        PixelFormat.TRANSLUCENT);
        panelParams.gravity = Gravity.TOP | Gravity.START;
        panelParams.x =
                clamp(bubbleParams.x + dp(BUBBLE_DP) - width, dp(8), screenWidth() - width - dp(8));
        int top;
        if (bubbleParams.y > screenHeight() / 2) {
            top = bubbleParams.y - panelHeight - dp(12);
        } else {
            top = bubbleParams.y + dp(BUBBLE_DP + 10);
        }
        panelParams.y =
                clamp(top, dp(24), Math.max(dp(24), screenHeight() - panelHeight - dp(24)));
        panelParams.softInputMode = WindowManager.LayoutParams.SOFT_INPUT_ADJUST_RESIZE;

        try {
            windowManager.addView(box, panelParams);
        } catch (Exception error) {
            Log.w(TAG, "cannot add panel", error);
            return;
        }
        panel = box;
        input.requestFocus();
        showIme();
    }

    private void hidePanel() {
        DashScopeAsr.abort();
        recording = false;
        if (panel == null) {
            return;
        }
        clearAttachment(true);
        try {
            InputMethodManager imm = (InputMethodManager) getSystemService(INPUT_METHOD_SERVICE);
            if (imm != null) {
                imm.hideSoftInputFromWindow(panel.getWindowToken(), 0);
            }
        } catch (Exception ignored) {
            // No window token yet.
        }
        try {
            windowManager.removeView(panel);
        } catch (Exception ignored) {
            // Already detached.
        }
        panel = null;
        input = null;
        micButton = null;
        statusRow = null;
        voiceStatus = null;
        voiceDot = null;
        attachmentRow = null;
        attachmentThumb = null;
        snapshotRow = null;
        snapshotThumb = null;
        removeSnapshotPreview();
        voiceBuffer.setLength(0);
    }

    private void launchPicker() {
        try {
            startActivity(
                    new Intent(this, OverlayPickActivity.class)
                            .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK));
        } catch (Exception error) {
            toast("无法打开图片选择器");
        }
    }

    private void setAttachment(String path) {
        if (path == null || path.isEmpty()) {
            clearAttachment(true);
            return;
        }
        if (!attachmentPath.isEmpty() && !attachmentPath.equals(path)) {
            clearAttachment(true);
        }
        attachmentPath = path;
        renderAttachment();
        if (panel == null) {
            showPanel();
        }
    }

    private void renderAttachment() {
        if (attachmentRow == null || attachmentThumb == null) {
            return;
        }
        if (attachmentPath.isEmpty()) {
            attachmentRow.setVisibility(View.GONE);
            attachmentThumb.setImageDrawable(null);
            return;
        }
        java.io.File file = new java.io.File(getFilesDir(), attachmentPath);
        android.graphics.Bitmap bitmap =
                BitmapFactory.decodeFile(file.getAbsolutePath());
        if (bitmap == null) {
            clearAttachment(true);
            return;
        }
        attachmentThumb.setImageBitmap(bitmap);
        attachmentRow.setVisibility(View.VISIBLE);
    }

    private void clearAttachment(boolean delete) {
        if (delete
                && attachmentPath.startsWith("attachments/")
                && !attachmentPath.contains("..")) {
            //noinspection ResultOfMethodCallIgnored
            new java.io.File(getFilesDir(), attachmentPath).delete();
        }
        attachmentPath = "";
        if (attachmentRow != null) {
            attachmentRow.setVisibility(View.GONE);
        }
        if (attachmentThumb != null) {
            attachmentThumb.setImageDrawable(null);
        }
    }

    // ---- voice ------------------------------------------------------------

    private void toggleRecording() {
        if (recording) {
            updateVoiceStatus("识别中…", palette.dim);
            DashScopeAsr.stop();
            return;
        }
        startRecording();
    }

    private void startRecording() {
        voiceBuffer.setLength(0);
        recording = true;
        updateMicButton();
        if (statusRow != null) {
            statusRow.setVisibility(View.VISIBLE);
        }
        updateVoiceStatus("正在听…（说完停顿后自动停）", palette.accent);
        DashScopeAsr.startWithVad(
                this,
                new DashScopeAsr.Listener() {
                    @Override
                    public void onStarted() {
                        updateVoiceStatus("正在听…", palette.accent);
                    }

                    @Override
                    public void onPartial(String text) {
                        updateVoiceStatus(text, palette.text);
                    }

                    @Override
                    public void onFinal(String text) {
                        if (text == null || text.trim().isEmpty()) {
                            return;
                        }
                        if (voiceBuffer.length() > 0) {
                            voiceBuffer.append(' ');
                        }
                        voiceBuffer.append(text.trim());
                        updateVoiceStatus(voiceBuffer.toString(), palette.text);
                    }

                    @Override
                    public void onServerEndpoint() {
                        updateVoiceStatus("识别完成，正在收尾…", palette.dim);
                    }

                    @Override
                    public void onDone() {
                        String text = voiceBuffer.toString().trim();
                        recording = false;
                        updateMicButton();
                        hideVoiceStatus();
                        if (text.isEmpty()) {
                            toast("没听清");
                            return;
                        }
                        if (input != null) {
                            String existing = input.getText().toString().trim();
                            String merged = existing.isEmpty() ? text : existing + " " + text;
                            input.setText(merged);
                            input.setSelection(merged.length());
                            input.requestFocus();
                            showIme();
                        }
                    }

                    @Override
                    public void onError(String message) {
                        recording = false;
                        updateMicButton();
                        hideVoiceStatus();
                        toast(message);
                    }
                });
    }

    private void renderSnapshot() {
        if (snapshotRow == null || snapshotThumb == null) {
            return;
        }
        if (snapshotPath.isEmpty() || !new File(snapshotPath).isFile()) {
            snapshotRow.setVisibility(View.GONE);
            snapshotThumb.setImageDrawable(null);
            return;
        }
        android.graphics.Bitmap bitmap = BitmapFactory.decodeFile(snapshotPath);
        if (bitmap == null) {
            clearSnapshot();
            return;
        }
        snapshotThumb.setImageBitmap(bitmap);
        snapshotRow.setVisibility(View.VISIBLE);
    }

    private String persistSnapshot() {
        if (snapshotPath.isEmpty()) {
            return "";
        }
        File source = new File(snapshotPath);
        if (!source.isFile()) {
            snapshotPath = "";
            return "";
        }
        File dir = new File(getFilesDir(), "attachments");
        if (!dir.isDirectory() && !dir.mkdirs()) {
            return "";
        }
        String name = "snapshot-" + System.currentTimeMillis() + ".png";
        File target = new File(dir, name);
        try {
            java.nio.file.Files.copy(
                    source.toPath(),
                    target.toPath(),
                    java.nio.file.StandardCopyOption.REPLACE_EXISTING);
        } catch (Exception error) {
            Log.w(TAG, "cannot persist snapshot", error);
            return "";
        }
        //noinspection ResultOfMethodCallIgnored
        source.delete();
        snapshotPath = "";
        if (snapshotRow != null) {
            snapshotRow.setVisibility(View.GONE);
        }
        return "attachments/" + name;
    }

    private void clearSnapshot() {
        if (!snapshotPath.isEmpty() && !snapshotPath.contains("..")) {
            //noinspection ResultOfMethodCallIgnored
            new File(snapshotPath).delete();
        }
        snapshotPath = "";
        if (snapshotRow != null) {
            snapshotRow.setVisibility(View.GONE);
        }
        if (snapshotThumb != null) {
            snapshotThumb.setImageDrawable(null);
        }
    }

    private void showSnapshotPreview() {
        if (snapshotPath.isEmpty() || snapshotPreview != null) {
            return;
        }
        android.graphics.Bitmap bitmap = BitmapFactory.decodeFile(snapshotPath);
        if (bitmap == null) {
            return;
        }
        FrameLayout frame = new FrameLayout(this);
        frame.setBackgroundColor(0xE6000000);
        ImageView image = new ImageView(this);
        image.setScaleType(ImageView.ScaleType.FIT_CENTER);
        image.setPadding(dp(16), dp(48), dp(16), dp(48));
        image.setImageBitmap(bitmap);
        frame.addView(
                image,
                new FrameLayout.LayoutParams(
                        ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.MATCH_PARENT));
        frame.setOnClickListener(v -> removeSnapshotPreview());
        WindowManager.LayoutParams params =
                new WindowManager.LayoutParams(
                        WindowManager.LayoutParams.MATCH_PARENT,
                        WindowManager.LayoutParams.MATCH_PARENT,
                        WindowManager.LayoutParams.TYPE_APPLICATION_OVERLAY,
                        WindowManager.LayoutParams.FLAG_NOT_FOCUSABLE
                                | WindowManager.LayoutParams.FLAG_LAYOUT_IN_SCREEN,
                        PixelFormat.TRANSLUCENT);
        try {
            windowManager.addView(frame, params);
            snapshotPreview = frame;
        } catch (Exception error) {
            Log.w(TAG, "cannot show snapshot preview", error);
        }
    }

    private void removeSnapshotPreview() {
        if (snapshotPreview == null) {
            return;
        }
        try {
            windowManager.removeView(snapshotPreview);
        } catch (Exception ignored) {
            // Already detached.
        }
        snapshotPreview = null;
    }

    private void updateMicButton() {
        if (micButton == null) {
            return;
        }
        int background =
                recording
                        ? palette.accent
                        : (palette.light ? 0xFFEDF2FB : 0xFF1F2A3B);
        GradientDrawable shape = new GradientDrawable();
        shape.setShape(GradientDrawable.OVAL);
        shape.setColor(background);
        shape.setStroke(
                dp(1), recording ? 0 : (palette.light ? 0xFFDCE3EE : 0xFF33415A));
        micButton.setBackground(shape);
        micButton.setImageResource(
                recording ? R.drawable.ic_overlay_stop : R.drawable.ic_overlay_mic);
        micButton.setColorFilter(
                recording
                        ? (palette.light ? Color.WHITE : 0xFF0B1020)
                        : palette.accent);
    }

    private void updateVoiceStatus(String text, int color) {
        main.post(
                () -> {
                    if (voiceStatus == null) {
                        return;
                    }
                    voiceStatus.setText(text);
                    voiceStatus.setTextColor(color);
                    setVoiceDot(color);
                });
    }

    private void setVoiceDot(int color) {
        if (voiceDot == null) {
            return;
        }
        GradientDrawable dot = new GradientDrawable();
        dot.setShape(GradientDrawable.OVAL);
        dot.setColor(color);
        voiceDot.setBackground(dot);
    }

    private void hideVoiceStatus() {
        main.post(
                () -> {
                    if (statusRow != null) {
                        statusRow.setVisibility(View.GONE);
                    }
                });
    }

    // ---- progress ---------------------------------------------------------

    private void startProgress(String sessionId) {
        if (sessionId == null || sessionId.isEmpty()) {
            return;
        }
        progressSessionId = sessionId;
        progressSeq = 0;
        progressLatest = "";
        progressState = "running";
        progressExpanded = false;
        progressRunning = true;
        progressMessages.clear();
        createProgressCard();
        pollProgress();
    }

    private void createProgressCard() {
        if (progressCard != null || windowManager == null) {
            return;
        }
        palette = ThemeManager.palette(this);
        progressCard = new LinearLayout(this);
        progressCard.setOrientation(LinearLayout.VERTICAL);
        progressCard.setBackground(
                round(palette.panel, 18, palette.light ? 0xFFDCE3EE : 0xFF2C3A52));
        progressCard.setElevation(dp(10));
        progressCard.setPadding(dp(12), dp(10), dp(12), dp(10));

        LinearLayout head = new LinearLayout(this);
        head.setOrientation(LinearLayout.HORIZONTAL);
        head.setGravity(Gravity.CENTER_VERTICAL);
        progressDot = new View(this);
        setProgressDot(palette.accent);
        LinearLayout.LayoutParams dotParams = new LinearLayout.LayoutParams(dp(8), dp(8));
        dotParams.rightMargin = dp(8);
        head.addView(progressDot, dotParams);
        progressStatus = label("正在处理", 11, palette.text, true);
        head.addView(progressStatus, weight(1));
        head.addView(label("⌄", 14, palette.dim, false));
        progressCard.addView(head);

        progressBody = label("正在思考…", 12, palette.text, false);
        progressBody.setMaxLines(3);
        progressBody.setEllipsize(TextUtils.TruncateAt.END);
        progressBody.setLineSpacing(dp(2), 1f);
        LinearLayout.LayoutParams bodyParams =
                new LinearLayout.LayoutParams(
                        ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT);
        bodyParams.topMargin = dp(6);
        progressCard.addView(progressBody, bodyParams);

        progressCard.setOnClickListener(v -> toggleProgress());

        int width = Math.min(screenWidth() - dp(24), dp(250));
        WindowManager.LayoutParams params =
                new WindowManager.LayoutParams(
                        width,
                        ViewGroup.LayoutParams.WRAP_CONTENT,
                        WindowManager.LayoutParams.TYPE_APPLICATION_OVERLAY,
                        WindowManager.LayoutParams.FLAG_NOT_FOCUSABLE
                                | WindowManager.LayoutParams.FLAG_NOT_TOUCH_MODAL,
                        PixelFormat.TRANSLUCENT);
        params.gravity = Gravity.TOP | Gravity.START;
        params.x =
                clamp(bubbleParams.x + dp(BUBBLE_DP) - width, dp(8), screenWidth() - width - dp(8));
        int top =
                bubbleParams.y > screenHeight() / 2
                        ? bubbleParams.y - dp(120)
                        : bubbleParams.y + dp(BUBBLE_DP + 10);
        params.y = clamp(top, dp(32), screenHeight() - dp(160));
        try {
            windowManager.addView(progressCard, params);
        } catch (Exception error) {
            Log.w(TAG, "cannot add progress card", error);
            progressCard = null;
            return;
        }
    }

    private void pollProgress() {
        if (!progressRunning || progressSessionId.isEmpty()) {
            return;
        }
        new Thread(
                        () -> {
                            try {
                                JSONObject state = HostApi.state(this, progressSessionId);
                                boolean running = state.optBoolean("running", false);
                                JSONObject page =
                                        HostApi.events(this, progressSessionId, 200);
                                JSONArray records = page.optJSONArray("records");
                                boolean turnEnded = false;
                                boolean failed = false;
                                if (records != null) {
                                    for (int index = 0; index < records.length(); index++) {
                                        JSONObject record = records.optJSONObject(index);
                                        if (record == null) {
                                            continue;
                                        }
                                        JSONObject event = record.optJSONObject("event");
                                        if (event == null) {
                                            continue;
                                        }
                                        long seq = event.optLong("seq", 0);
                                        if (seq <= progressSeq) {
                                            continue;
                                        }
                                        progressSeq = Math.max(progressSeq, seq);
                                        String type = event.optString("type", "");
                                        JSONObject data = event.optJSONObject("data");
                                        if (data == null) {
                                            continue;
                                        }
                                        if ("assistant/chunk".equals(type)) {
                                            JSONObject delta = data.optJSONObject("delta");
                                            if (delta != null) {
                                                progressLatest += delta.optString("text", "");
                                            }
                                        } else if ("assistant/message".equals(type)) {
                                            JSONObject message = data.optJSONObject("message");
                                            String text = message == null
                                                    ? ""
                                                    : contentText(message.optJSONArray("content"));
                                            if (!text.isEmpty()) {
                                                progressLatest = text;
                                                progressMessages.add(text);
                                            }
                                        } else if ("turn/end".equals(type)) {
                                            turnEnded = true;
                                            JSONObject reason = data.optJSONObject("reason");
                                            if (reason != null
                                                    && "error".equals(reason.optString("kind"))) {
                                                failed = true;
                                            }
                                        }
                                    }
                                }
                                final String status = running
                                        ? "running"
                                        : (failed ? "failed" : "done");
                                main.post(() -> renderProgress(status));
                            } catch (Exception error) {
                                main.post(() -> renderProgress("failed"));
                            }
                        },
                        "overlay-progress")
                .start();
    }

    /** Joins text blocks (image/tool blocks are ignored for the compact card). */
    private static String contentText(JSONArray blocks) {
        if (blocks == null) {
            return "";
        }
        StringBuilder text = new StringBuilder();
        for (int index = 0; index < blocks.length(); index++) {
            JSONObject block = blocks.optJSONObject(index);
            if (block == null || !"text".equals(block.optString("type", ""))) {
                continue;
            }
            String piece = block.optString("text", "");
            if (piece.isEmpty()) {
                continue;
            }
            if (text.length() > 0) {
                text.append('\n');
            }
            text.append(piece);
        }
        return text.toString();
    }

    private void renderProgress(String status) {
        if (progressCard == null) {
            return;
        }
        progressState = status;
        progressRunning = "running".equals(status) || "pending".equals(status);
        int color;
        String label;
        switch (status) {
            case "done":
                color = 0xFF3ECF8E;
                label = "完成";
                break;
            case "failed":
                color = 0xFFFF7070;
                label = "失败";
                break;
            case "cancelled":
                color = palette.dim;
                label = "已取消";
                break;
            default:
                color = palette.accent;
                label = "正在处理";
                break;
        }
        setProgressDot(color);
        progressStatus.setText(label);
        progressStatus.setTextColor(color);
        String body;
        if (progressExpanded) {
            int from = Math.max(0, progressMessages.size() - 5);
            body =
                    progressMessages.isEmpty()
                            ? progressLatest
                            : TextUtils.join(
                                    "\n\n", progressMessages.subList(from, progressMessages.size()));
        } else {
            body = progressLatest;
        }
        if (body == null || body.trim().isEmpty()) {
            body = progressRunning ? "正在思考…" : "没有输出";
        }
        progressBody.setText(body.trim());
        progressBody.setMaxLines(progressExpanded ? 12 : 3);
        if (!progressRunning) {
            if (!progressExpanded) {
                main.postDelayed(this::hideProgress, 6000);
            }
        } else {
            main.postDelayed(this::pollProgress, 2500);
        }
    }

    private void toggleProgress() {
        progressExpanded = !progressExpanded;
        renderProgress(progressState);
        if (!progressExpanded && !progressRunning) {
            main.postDelayed(this::hideProgress, 4000);
        }
    }

    private void setProgressDot(int color) {
        if (progressDot == null) {
            return;
        }
        GradientDrawable dot = new GradientDrawable();
        dot.setShape(GradientDrawable.OVAL);
        dot.setColor(color);
        progressDot.setBackground(dot);
    }

    private void hideProgress() {
        if (progressCard == null) {
            return;
        }
        try {
            windowManager.removeView(progressCard);
        } catch (Exception ignored) {
            // Already detached.
        }
        progressCard = null;
        progressStatus = null;
        progressBody = null;
        progressDot = null;
        progressRunning = false;
        progressSessionId = "";
        progressSeq = 0;
        progressLatest = "";
        progressMessages.clear();
    }

    // ---- dispatch ---------------------------------------------------------

    private void send(String text) {
        final String imagePath = attachmentPath;
        final String snapshotAttachment = persistSnapshot();
        attachmentPath = "";
        String goal = text == null ? "" : text.trim();
        boolean hasImage = !imagePath.isEmpty() || !snapshotAttachment.isEmpty();
        if (goal.isEmpty() && !hasImage) {
            toast("先说点什么，或加一张图");
            return;
        }
        if (goal.isEmpty()) {
            goal = "看看这张图，告诉我里面的内容";
        }
        hidePanel();
        toast("已交给 Host：" + (goal.length() > 16 ? goal.substring(0, 16) + "…" : goal));
        final String promptText = goal;
        new Thread(
                        () -> {
                            List<HostApi.Image> images = new ArrayList<>();
                            List<File> sentFiles = new ArrayList<>();
                            try {
                                if (!imagePath.isEmpty()) {
                                    File file = new File(getFilesDir(), imagePath);
                                    images.add(encodeImage(file));
                                    sentFiles.add(file);
                                }
                                if (!snapshotAttachment.isEmpty()) {
                                    File file = new File(getFilesDir(), snapshotAttachment);
                                    images.add(encodeImage(file));
                                    sentFiles.add(file);
                                }
                                String sessionId =
                                        HostApi.promptActive(this, promptText, images);
                                // The Host now holds the base64 copy; the draft
                                // files are no longer needed.
                                for (File file : sentFiles) {
                                    //noinspection ResultOfMethodCallIgnored
                                    file.delete();
                                }
                                main.post(
                                        () -> {
                                            toast("Host 开始处理");
                                            startProgress(sessionId);
                                        });
                            } catch (Exception error) {
                                // Keep the draft so the user can retry instead of
                                // silently losing a screenshot.
                                final String retryPath = !snapshotAttachment.isEmpty()
                                        ? snapshotAttachment : imagePath;
                                final String message = String.valueOf(error.getMessage());
                                main.post(
                                        () -> {
                                            toast("发送失败：" + message + "，可重试");
                                            if (!retryPath.isEmpty()) {
                                                setAttachment(retryPath);
                                            }
                                        });
                            }
                        },
                        "overlay-prompt")
                .start();
    }

    /** Downscale + JPEG-compress one draft image, then base64 it for the Host. */
    private HostApi.Image encodeImage(File file) throws Exception {
        BitmapFactory.Options bounds = new BitmapFactory.Options();
        bounds.inJustDecodeBounds = true;
        BitmapFactory.decodeFile(file.getAbsolutePath(), bounds);
        if (bounds.outWidth <= 0 || bounds.outHeight <= 0) {
            throw new IllegalStateException("无法读取图片 " + file.getName());
        }
        int sample = 1;
        while (bounds.outWidth / sample > 1600 || bounds.outHeight / sample > 1600) {
            sample *= 2;
        }
        BitmapFactory.Options options = new BitmapFactory.Options();
        options.inSampleSize = sample;
        Bitmap bitmap = BitmapFactory.decodeFile(file.getAbsolutePath(), options);
        if (bitmap == null) {
            throw new IllegalStateException("图片解码失败 " + file.getName());
        }
        try {
            ByteArrayOutputStream out = new ByteArrayOutputStream();
            if (!bitmap.compress(Bitmap.CompressFormat.JPEG, 82, out)) {
                throw new IllegalStateException("图片编码失败 " + file.getName());
            }
            return new HostApi.Image(
                    "image/jpeg", Base64.encodeToString(out.toByteArray(), Base64.NO_WRAP));
        } finally {
            bitmap.recycle();
        }
    }

    // ---- notification -----------------------------------------------------

    private Notification notification() {
        NotificationManager manager = (NotificationManager) getSystemService(NOTIFICATION_SERVICE);
        if (manager != null && manager.getNotificationChannel(CHANNEL) == null) {
            NotificationChannel channel =
                    new NotificationChannel(CHANNEL, "悬浮球", NotificationManager.IMPORTANCE_MIN);
            channel.setDescription("在其他应用上显示 Agent 悬浮球");
            manager.createNotificationChannel(channel);
        }
        PendingIntent open =
                PendingIntent.getActivity(
                        this,
                        0,
                        new Intent(this, MainActivity.class)
                                .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK),
                        PendingIntent.FLAG_IMMUTABLE | PendingIntent.FLAG_UPDATE_CURRENT);
        PendingIntent stop =
                PendingIntent.getService(
                        this,
                        1,
                        new Intent(this, OverlayBubbleService.class).setAction(ACTION_STOP),
                        PendingIntent.FLAG_IMMUTABLE | PendingIntent.FLAG_UPDATE_CURRENT);
        return new Notification.Builder(this, CHANNEL)
                .setSmallIcon(R.drawable.ic_stat_agent)
                .setContentTitle("悬浮球已开启")
                .setContentText("点小球随时交给 Agent")
                .setContentIntent(open)
                .addAction(new Notification.Action.Builder(null, "关闭", stop).build())
                .setOngoing(true)
                .build();
    }

    // ---- helpers ----------------------------------------------------------

    private TextView label(String text, float size, int color, boolean bold) {
        TextView view = new TextView(this);
        view.setText(text);
        view.setTextSize(size);
        view.setTextColor(color);
        if (bold) {
            view.setTypeface(null, Typeface.BOLD);
        }
        return view;
    }

    private TextView iconButton(String text) {
        TextView view = new TextView(this);
        view.setText(text);
        view.setTextSize(16);
        view.setTextColor(palette.dim);
        view.setGravity(Gravity.CENTER);
        view.setMinWidth(dp(44));
        view.setMinHeight(dp(44));
        view.setClickable(true);
        view.setFocusable(true);
        view.setPadding(dp(8), 0, dp(8), 0);
        return view;
    }

    private TextView primaryButton(String text) {
        TextView view = new TextView(this);
        view.setText(text);
        view.setTextSize(14);
        view.setTypeface(null, Typeface.BOLD);
        view.setGravity(Gravity.CENTER);
        view.setTextColor(palette.light ? Color.WHITE : 0xFF0B1020);
        view.setBackground(round(palette.accent, 14, 0));
        view.setClickable(true);
        view.setFocusable(true);
        view.setMinHeight(dp(46));
        return view;
    }

    private GradientDrawable round(int color, int radiusDp, int strokeColor) {
        GradientDrawable shape = new GradientDrawable();
        shape.setColor(color);
        shape.setCornerRadius(dp(radiusDp));
        if (strokeColor != 0) {
            shape.setStroke(dp(1), strokeColor);
        }
        return shape;
    }

    private LinearLayout.LayoutParams weight(float value) {
        return new LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, value);
    }

    private void showIme() {
        main.postDelayed(
                () -> {
                    if (input == null) {
                        return;
                    }
                    InputMethodManager imm =
                            (InputMethodManager) getSystemService(INPUT_METHOD_SERVICE);
                    if (imm != null) {
                        imm.showSoftInput(input, InputMethodManager.SHOW_IMPLICIT);
                    }
                },
                120);
    }

    private void toast(String text) {
        try {
            Toast.makeText(this, text, Toast.LENGTH_SHORT).show();
        } catch (Exception ignored) {
            // Toast can fail when the service is torn down.
        }
    }

    private SharedPreferences prefs() {
        return prefs(this);
    }

    private static SharedPreferences prefs(Context context) {
        return context.getSharedPreferences(PREFS, Context.MODE_PRIVATE);
    }

    private int dp(int value) {
        return Math.round(value * getResources().getDisplayMetrics().density);
    }

    @Override
    public void onConfigurationChanged(Configuration newConfig) {
        super.onConfigurationChanged(newConfig);
        if (bubble != null) {
            if (panel != null) {
                hidePanel();
            }
            snapToEdge(true);
        }
    }

    /** Keep the bubble on a side edge; centerY snaps it to the vertical midline. */
    private void snapToEdge(boolean centerY) {
        if (bubbleParams == null) {
            return;
        }
        int size = dp(BUBBLE_DP);
        int margin = dp(8);
        int width = screenWidth();
        int height = screenHeight();
        int side = centerY
                ? prefs().getInt(KEY_SIDE, 1)
                : (bubbleParams.x + size / 2 < width / 2 ? 0 : 1);
        bubbleParams.x = side == 0
                ? margin
                : Math.max(margin, width - size - margin);
        int minY = margin;
        int maxY = Math.max(minY, height - size - margin);
        if (centerY) {
            bubbleParams.y = Math.max(minY, (height - size) / 2);
        } else {
            bubbleParams.y = clamp(bubbleParams.y, minY, maxY);
            int centerYValue = (height - size) / 2;
            if (Math.abs(bubbleParams.y - centerYValue) <= dp(24)) {
                bubbleParams.y = centerYValue;
            }
        }
        if (bubble != null && bubble.getWindowToken() != null) {
            try {
                windowManager.updateViewLayout(bubble, bubbleParams);
            } catch (Exception ignored) {
                // View detached mid-update.
            }
        }
        prefs().edit()
                .putInt(KEY_X, bubbleParams.x)
                .putInt(KEY_Y, bubbleParams.y)
                .putBoolean(KEY_LANDSCAPE, width > height)
                .putInt(KEY_SIDE, side)
                .apply();
    }
    private void refreshOverlayChat() {
        if (chatLoading) return;
        chatLoading = true;
        new Thread(() -> {
            try {
                String sessionId = HostApi.newestSession(this);
                if (sessionId.isEmpty()) return;
                JSONObject state = HostApi.state(this, sessionId);
                boolean running = state.optBoolean("running", false);
                JSONObject page = HostApi.events(this, sessionId, 200);
                JSONArray records = page.optJSONArray("records");
                List<ChatLine> lines = new ArrayList<>();
                long latest = 0;
                if (records != null) {
                    for (int i = 0; i < records.length(); i++) {
                        JSONObject record = records.optJSONObject(i);
                        if (record == null) continue;
                        JSONObject event = record.optJSONObject("event");
                        if (event == null) continue;
                        String type = event.optString("type", "");
                        JSONObject data = event.optJSONObject("data");
                        long seq = event.optLong("seq", 0);
                        if (data == null) continue;
                        if ("user/message".equals(type)) {
                            String text = contentText(data.optJSONArray("content"));
                            if (!text.isEmpty()) lines.add(new ChatLine("你", text));
                        } else if ("assistant/message".equals(type)) {
                            JSONObject message = data.optJSONObject("message");
                            String text = message == null
                                    ? ""
                                    : contentText(message.optJSONArray("content"));
                            if (!text.isEmpty()) {
                                lines.add(new ChatLine("Agent", text));
                                latest = Math.max(latest, seq);
                            }
                        }
                    }
                }
                if (lines.size() > 24) {
                    lines = new ArrayList<>(lines.subList(lines.size() - 24, lines.size()));
                }
                final String sid = sessionId;
                final List<ChatLine> finalLines = lines;
                final long finalLatest = latest;
                final boolean finalRunning = running;
                main.post(() -> applyOverlayChat(sid, finalLines, finalLatest, finalRunning));
            } catch (Exception error) {
                Log.w(TAG, "overlay chat refresh failed", error);
            } finally {
                chatLoading = false;
            }
        }, "overlay-chat").start();
    }

    private void applyOverlayChat(String sessionId, List<ChatLine> lines, long latestSeq, boolean running) {
        chatSessionId = sessionId;
        chatLatestSeq = latestSeq;
        chatLines.clear();
        chatLines.addAll(lines);
        chatRunning = running;
        if (!chatInitialized) {
            chatInitialized = true;
            chatSeenSeq = latestSeq;
        } else if (latestSeq > chatSeenSeq) {
            if (panel != null) {
                chatSeenSeq = latestSeq;
                if (!chatStickToBottom) chatHasNew = true;
            } else {
                chatUnread = true;
            }
        }
        if (panel != null) renderOverlayChat();
        updateNewMessageChip();
        updateBubbleState();

    }
    private void renderOverlayChat() {
        if (messageList == null) return;
        StringBuilder signature = new StringBuilder();
        for (ChatLine line : chatLines) {
            signature.append(line.role).append(':').append(line.text).append('\n');
        }
        if (signature.toString().equals(chatSignature) && messageList.getChildCount() > 0) {
            updateNewMessageChip();
            return;
        }
        chatSignature = signature.toString();
        int keepScroll = messageScroll == null ? 0 : messageScroll.getScrollY();
        boolean followBottom = chatStickToBottom;
        messageList.removeAllViews();
        if (chatLines.isEmpty()) {
            TextView empty = label("还没有消息，直接发一句试试", 10, palette.dim, false);
            empty.setPadding(dp(4), dp(8), dp(4), dp(8));
            messageList.addView(empty);
            updateNewMessageChip();
            return;
        }
        for (ChatLine line : chatLines) {
            TextView row = label(line.role + "：" + line.text, 10, palette.text, false);
            row.setMaxLines(1);
            row.setEllipsize(TextUtils.TruncateAt.END);
            row.setPadding(dp(6), dp(3), dp(6), dp(3));
            row.setBackground(round("你".equals(line.role)
                    ? (palette.light ? 0xFFE8F0FF : 0xFF1B2740)
                    : (palette.light ? 0xFFF5F7FC : 0xFF141B25), 8,
                    palette.light ? 0xFFDCE3EE : 0xFF2C3A52));
            LinearLayout.LayoutParams params = new LinearLayout.LayoutParams(
                    ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT);
            params.bottomMargin = dp(2);
            messageList.addView(row, params);
        }
        if (messageScroll != null) {
            messageScroll.post(
                    () -> {
                        if (followBottom) {
                            messageScroll.fullScroll(View.FOCUS_DOWN);
                        } else {
                            messageScroll.scrollTo(0, keepScroll);
                        }
                    });
        }
        updateNewMessageChip();
    }

    private void updateNewMessageChip() {
        if (newMessageChip == null) return;
        newMessageChip.setVisibility(chatHasNew ? View.VISIBLE : View.GONE);
    }
    private void updateBubbleState() {
        if (bubble == null) return;
        boolean minimal = style(this) == 1;
        if (chatUnread) bubble.setText("!");
        else if (chatRunning) bubble.setText("…");
        else bubble.setText(minimal ? "●" : "N");
    }

    private void openFullApp() {
        Intent intent = new Intent(this, MainActivity.class);
        intent.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK | Intent.FLAG_ACTIVITY_CLEAR_TOP);
        startActivity(intent);
    }

    @SuppressWarnings("deprecation")
    private int screenWidth() {
        DisplayMetrics metrics = new DisplayMetrics();
        windowManager.getDefaultDisplay().getRealMetrics(metrics);
        return metrics.widthPixels;
    }

    @SuppressWarnings("deprecation")
    private int screenHeight() {
        DisplayMetrics metrics = new DisplayMetrics();
        windowManager.getDefaultDisplay().getRealMetrics(metrics);
        return metrics.heightPixels;
    }

    private static int clamp(int value, int low, int high) {
        return Math.max(low, Math.min(Math.max(low, high), value));
    }
}


