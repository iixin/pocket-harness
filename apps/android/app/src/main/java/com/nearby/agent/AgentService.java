package com.nearby.agent;

import android.app.Notification;
import android.app.NotificationChannel;
import android.app.NotificationManager;
import android.app.PendingIntent;
import android.app.Service;
import android.content.Context;
import android.content.Intent;
import android.os.Build;
import android.os.Handler;
import android.os.IBinder;
import android.os.Looper;
import android.os.PowerManager;
import android.os.Process;
import android.util.Base64;
import android.util.Log;

import com.nearby.agent.core.AgentNative;
import com.nearby.agent.rhost.HostCallbacks;
import com.nearby.agent.rhost.RustHostManager;

import org.json.JSONObject;

import java.io.ByteArrayOutputStream;
import java.io.File;
import java.io.FileOutputStream;
import java.io.InputStream;
import java.io.OutputStream;
import java.net.HttpURLConnection;
import java.net.URL;
import java.nio.charset.StandardCharsets;
import java.security.SecureRandom;

/**
 * Long lived {@code :agent} process.
 *
 * <p>It owns two runtimes and keeps them alive when the UI is swiped away:
 *
 * <ul>
 *   <li>the Rust Host ({@code libdsh_host_android.so}) — the official UI, the
 *       DSH session API, voice-stream, device and SSH tools;
 *   <li>the legacy {@code agentd} runtime — <strong>mesh only</strong>: it still
 *       answers {@code GET /api/device}, {@code POST /api/pair/claim} and the
 *       {@code /api/mesh.*} / {@code /api/pair.*} control calls that the desktop
 *       {@code devices} plugin needs. Everything else in agentd is retired.
 * </ul>
 *
 * <p>The UI process never talks to agentd directly. Mesh control is requested
 * with {@link #ACTION_MESH_SET} / {@link #ACTION_MESH_RESET}; the resulting
 * pairing code and status are mirrored into {@code files/mesh-status.json} so
 * the settings page can render them without holding agentd's loopback token.
 */
public class AgentService extends Service implements HostCallbacks.Listener {
    private static final String TAG = "AgentService";

    public static final String ACTION_START = "com.nearby.agent.action.START";
    public static final String ACTION_RESTART = "com.nearby.agent.action.RESTART";
    /** Re-read {@code sshMachines} from the encrypted settings and reload the Rust Host. */
    public static final String ACTION_RELOAD_SSH = "com.nearby.agent.action.RELOAD_SSH";
    /** Machine list handed over with {@link #ACTION_RELOAD_SSH} (avoids a stale prefs cache). */
    public static final String EXTRA_SSH_MACHINES = "sshMachines";
    /** Enable/disable the agentd mesh listener (EasyTier transport). */
    public static final String ACTION_MESH_SET = "com.nearby.agent.action.MESH_SET";
    public static final String EXTRA_MESH_ENABLED = "meshEnabled";
    public static final String EXTRA_MESH_BIND = "meshBind";
    public static final String EXTRA_MESH_PORT = "meshPort";
    /** Clear paired records and rotate the Host's shared 6-digit code. */
    public static final String ACTION_MESH_RESET = "com.nearby.agent.action.MESH_RESET";

    private static final String CHANNEL_ID = "agent-runtime";
    private static final String MESH_STATUS_FILE = "mesh-status.json";
    private static final int NOTIFICATION_ID = 0x4E41;
    private static final long MESH_TICK_MS = 3000;
    /**
     * Cap on the turn wake lock. It is the crash fallback: while a turn is
     * running the lock is renewed every {@link #TURN_WAKE_LOCK_RENEW_MS}, and
     * the normal release is the kernel's {@code turn/end} edge (or service
     * destroy). A longer turn therefore keeps its lock; a Host that dies without
     * sending {@code turn/end} can never pin the CPU longer than this cap.
     */
    private static final long TURN_WAKE_LOCK_MS = 30 * 60 * 1000L;

    private static final long TURN_WAKE_LOCK_RENEW_MS = 10 * 60 * 1000L;
    private static final String TURN_WAKE_LOCK_NAME = "nearby-agent:turn";

    private final Handler main = new Handler(Looper.getMainLooper());
    private final Object bootLock = new Object();
    private volatile boolean booting;
    private volatile int port;
    private volatile String token = "";
    private volatile String statusText = "正在启动…";
    private volatile String lastStatusText = "";
    private volatile boolean meshTickerRunning;
    /**
     * {@code PARTIAL_WAKE_LOCK} held while the Rust Host has at least one
     * running turn (a {@code turn/start} without its {@code turn/end}). Without
     * it the CPU suspends on screen-off and a long tool step (shell, SSH) is
     * frozen until the next wakeup, which made long turns stall.
     */
    private PowerManager.WakeLock turnLock;

    private volatile boolean turnActive;

    private final Runnable renewTurnLock = this::acquireTurnLock;

    private final Runnable meshTicker =
            new Runnable() {
                @Override
                public void run() {
                    new Thread(AgentService.this::refreshMeshStatus, "mesh-status").start();
                    if (meshTickerRunning) {
                        main.postDelayed(this, MESH_TICK_MS);
                    }
                }
            };

    @Override
    public void onCreate() {
        super.onCreate();
        createChannels();
        // The Rust Host calls back here on the kernel's turn/start / turn/end
        // edges; this process owns the wake lock so a screen-off turn keeps the
        // CPU awake until the last running turn ends.
        HostCallbacks.setListener(this);
    }

    @Override
    public int onStartCommand(Intent intent, int flags, int startId) {
        String action = intent == null ? ACTION_START : intent.getAction();
        startForeground(NOTIFICATION_ID, notification(statusText, false));

        if (ACTION_RESTART.equals(action)) {
            Log.i(TAG, "restart requested, terminating :agent process");
            synchronized (bootLock) {
                booting = false;
            }
            // Return before dying so the system records START_NOT_STICKY and
            // does not redeliver this intent (which used to loop).
            new Handler(Looper.getMainLooper())
                    .postDelayed(
                            () -> {
                                stopForeground(true);
                                Process.killProcess(Process.myPid());
                            },
                            250);
            return START_NOT_STICKY;
        }

        if (ACTION_RELOAD_SSH.equals(action)) {
            // The settings page lives in the main process; this process owns the
            // Rust Host. The machine JSON travels in the Intent because this
            // process caches its own SharedPreferences.
            final String machines =
                    intent == null ? null : intent.getStringExtra(EXTRA_SSH_MACHINES);
            new Thread(() -> RustHostManager.reloadSshMachines(this, machines), "ssh-reload")
                    .start();
            return START_STICKY;
        }

        if (ACTION_MESH_SET.equals(action)) {
            final boolean enabled = intent != null
                    && intent.getBooleanExtra(EXTRA_MESH_ENABLED, false);
            final String bind = intent == null
                    ? "" : intent.getStringExtra(EXTRA_MESH_BIND);
            final int meshPort = intent == null
                    ? MeshAddress.PORT : intent.getIntExtra(EXTRA_MESH_PORT, MeshAddress.PORT);
            ensureBoot();
            new Thread(() -> applyMeshSetting(enabled, bind, meshPort), "mesh-set").start();
            return START_STICKY;
        }

        if (ACTION_MESH_RESET.equals(action)) {
            ensureBoot();
            new Thread(this::resetMeshPairing, "mesh-reset").start();
            return START_STICKY;
        }

        ensureBoot();
        return START_STICKY;
    }

    private void ensureBoot() {
        synchronized (bootLock) {
            if (!booting && port <= 0) {
                booting = true;
                new Thread(this::boot, "agent-boot").start();
            }
        }
    }

    @Override
    public IBinder onBind(Intent intent) {
        return null;
    }

    @Override
    public void onDestroy() {
        meshTickerRunning = false;
        main.removeCallbacks(meshTicker);
        HostCallbacks.setListener(null);
        turnActive = false;
        releaseTurnLock();
        RustHostManager.stop(this);
        super.onDestroy();
    }

    // ---- HostCallbacks.Listener (called from Rust Host threads) ------------

    /**
     * A turn became active ({@code true}) or the last running turn ended
     * ({@code false}). The Rust side only calls the edges, so back-to-back
     * turns of one session do not thrash the lock unless the kernel's queue
     * really is empty.
     */
    @Override
    public void onTurnActive(boolean active) {
        main.post(
                () -> {
                    turnActive = active;
                    if (active) {
                        acquireTurnLock();
                        notifyStatus("Agent 正在执行任务…");
                    } else {
                        releaseTurnLock();
                        notifyStatus(statusText);
                    }
                });
    }

    private void acquireTurnLock() {
        if (!turnActive) {
            return;
        }
        if (turnLock == null) {
            PowerManager power = getSystemService(PowerManager.class);
            if (power == null) {
                Log.w(TAG, "wake lock unavailable: no PowerManager");
                return;
            }
            turnLock = power.newWakeLock(PowerManager.PARTIAL_WAKE_LOCK, TURN_WAKE_LOCK_NAME);
            turnLock.setReferenceCounted(false);
        }
        try {
            // Renewal keeps a genuinely long turn alive; the per-acquire timeout
            // is the crash fallback if `turn/end` never arrives.
            turnLock.acquire(TURN_WAKE_LOCK_MS);
            Log.i(TAG, "turn wake lock acquired (" + TURN_WAKE_LOCK_MS / 60000 + "min cap)");
        } catch (RuntimeException error) {
            Log.w(TAG, "wake lock acquire failed", error);
            return;
        }
        main.removeCallbacks(renewTurnLock);
        main.postDelayed(renewTurnLock, TURN_WAKE_LOCK_RENEW_MS);
    }

    private void releaseTurnLock() {
        main.removeCallbacks(renewTurnLock);
        PowerManager.WakeLock lock = turnLock;
        if (lock == null) {
            return;
        }
        try {
            if (lock.isHeld()) {
                lock.release();
                Log.i(TAG, "turn wake lock released");
            }
        } catch (RuntimeException error) {
            Log.w(TAG, "wake lock release failed", error);
        }
    }

    private void boot() {
        importExternalConfig();
        // The Rust Host owns the inbound pairing record. Copy the legacy
        // Keystore blob in once, before the Host starts, so the token the paired
        // desktop already holds keeps working after this upgrade.
        PairingMigration.ensure(this);
        try {
            RustHostManager.startIfEnabled(this);
        } catch (Throwable error) {
            Log.e(TAG, "rhost boot failed", error);
        }

        try {
            String loopbackToken = newToken();
            File webDir = new File(getFilesDir(), "web");
            if (!webDir.isDirectory()) {
                //noinspection ResultOfMethodCallIgnored
                webDir.mkdirs();
            }
            JSONObject config = meshConfig();
            int bound = AgentNative.start(
                    webDir.getAbsolutePath(),
                    getFilesDir().getAbsolutePath(),
                    loopbackToken,
                    config.toString());
            if (bound <= 0) {
                throw new IllegalStateException(
                        "agentd 启动失败 (" + bound + "): " + AgentNative.lastError());
            }
            port = bound;
            token = loopbackToken;
            Log.i(TAG, "agentd mesh runtime on 127.0.0.1:" + bound);
            meshTickerRunning = true;
            main.removeCallbacks(meshTicker);
            main.post(meshTicker);
        } catch (Throwable error) {
            Log.e(TAG, "agentd mesh runtime failed", error);
            writeMeshStatusError(String.valueOf(error.getMessage()));
            synchronized (bootLock) {
                booting = false;
            }
        }

        statusText = statusSummary();
        notifyStatus(statusText);
        Log.i(TAG, "status: " + statusText);
    }

    /**
     * The only settings agentd still needs: its mesh identity and the EasyTier
     * bind address. The pairing token/list are passed only as the legacy
     * migration fallback; the Rust Host (`files/rhost/pairing.json`) is the
     * source agentd loads at boot.
     */
    private JSONObject meshConfig() throws Exception {
        JSONObject settings = SettingsStore.load(this);
        JSONObject config = new JSONObject();
        boolean meshEnabled = settings.optBoolean("meshEnabled", false);
        config.put("meshEnabled", meshEnabled);
        config.put("meshPort", MeshAddress.PORT);
        config.put("meshBind", meshEnabled ? MeshAddress.detectBind() : "");
        config.put("deviceId", SettingsStore.ensureDeviceId(this));
        String deviceName = android.os.Build.MODEL;
        config.put("deviceName", deviceName == null ? "Android" : deviceName);
        config.put("pairToken", SettingsStore.ensurePairToken(this));
        config.put("pairedDevices", SettingsStore.pairedDevices(this));
        // The single pairing code belongs to the Rust Host. agentd only needs to
        // know whether it is enabled and where to reach its loopback control
        // route (used to rotate the code on "解除配对所有设备").
        config.put("rhostEnabled", settings.optBoolean("rhostEnabled", false));
        config.put("rhostPort", RustHostManager.port(this));
        // Kept so agentd's config parser keeps its historical defaults; nothing
        // in the app uses its task/LLM/SSH surfaces anymore.
        config.put("workspace", new File(getFilesDir(), "workspace").getAbsolutePath());
        config.put("remoteWorkspace", "");
        config.put("remoteCommand", "");
        config.put("remoteTimeoutSecs", 3600);
        config.put("apiKey", "");
        config.put("baseUrl", SettingsStore.FIXED_BASE_URL);
        config.put("model", SettingsStore.FIXED_MODEL);
        config.put("protocol", SettingsStore.FIXED_PROTOCOL);
        return config;
    }

    private String statusSummary() {
        String host;
        if (!RustHostManager.enabled(this)) {
            host = "Host 未启用";
        } else {
            host = RustHostManager.healthy(RustHostManager.port(this), 400)
                    ? "Host 运行中" : "Host 未就绪";
        }
        JSONObject mesh = readMeshStatus(this);
        String meshText;
        if (!mesh.optBoolean("ok", false)) {
            meshText = "电脑连接状态不可用";
        } else if (mesh.optBoolean("enabled", false)) {
            meshText = "电脑连接 " + mesh.optString("addr", "");
        } else {
            meshText = "电脑连接已关";
        }
        return host + " · " + meshText;
    }

    // ---- mesh control (the retired agentd's only remaining job) -----------

    private void applyMeshSetting(boolean enabled, String bind, int meshPort) {
        try {
            if (!waitForAgentd(15000)) {
                throw new IllegalStateException("agentd 未就绪，稍后重试");
            }
            JSONObject body = new JSONObject();
            body.put("enabled", enabled);
            body.put("port", meshPort);
            if (bind != null && !bind.trim().isEmpty()) {
                body.put("bind", bind.trim());
            }
            JSONObject result = agentdPost("/api/mesh.set", body);
            refreshMeshStatus();
            statusText = statusSummary();
            notifyStatus(statusText);
            Log.i(TAG, "mesh.set enabled=" + enabled + " result=" + result);
        } catch (Throwable error) {
            Log.w(TAG, "mesh.set failed", error);
            writeMeshStatusError(String.valueOf(error.getMessage()));
        }
    }

    private void resetMeshPairing() {
        try {
            if (!waitForAgentd(15000)) {
                throw new IllegalStateException("agentd 未就绪，稍后重试");
            }
            agentdPost("/api/pair.reset", new JSONObject());
            refreshMeshStatus();
            Log.i(TAG, "pairing reset");
        } catch (Throwable error) {
            Log.w(TAG, "pair.reset failed", error);
            writeMeshStatusError(String.valueOf(error.getMessage()));
        }
    }

    /** Mirrors agentd's pair code / paired count / mesh address for the settings page. */
    private void refreshMeshStatus() {
        if (port <= 0) {
            writeMeshStatusError("agentd 未运行");
            return;
        }
        try {
            JSONObject pair = agentdPost("/api/pair.code", new JSONObject());
            JSONObject mesh = agentdPost("/api/mesh.status", new JSONObject());
            JSONObject status = new JSONObject();
            status.put("ok", true);
            status.put("code", pair.optString("code", ""));
            status.put("expiresIn", pair.optLong("expiresIn", 0));
            status.put("paired", pair.optInt("paired", 0));
            status.put("enabled", mesh.optBoolean("enabled", false));
            status.put("addr", mesh.optString("addr", ""));
            status.put("port", mesh.optInt("port", MeshAddress.PORT));
            status.put("ts", System.currentTimeMillis());
            writeMeshStatus(status);
            String summary = statusSummary();
            if (!summary.equals(lastStatusText)) {
                lastStatusText = summary;
                statusText = summary;
                notifyStatus(summary);
            }
        } catch (Throwable error) {
            Log.w(TAG, "mesh status refresh failed", error);
            writeMeshStatusError(String.valueOf(error.getMessage()));
        }
    }

    private boolean waitForAgentd(long timeoutMs) {
        long deadline = System.currentTimeMillis() + timeoutMs;
        while (System.currentTimeMillis() < deadline) {
            if (port > 0) {
                return true;
            }
            try {
                Thread.sleep(100);
            } catch (InterruptedException ignored) {
                return false;
            }
        }
        return false;
    }

    /** Narrow loopback client: only the mesh/pair control calls the app still uses. */
    private JSONObject agentdPost(String path, JSONObject body) throws Exception {
        return agentdRequest("POST", path, body == null ? new JSONObject() : body);
    }

    private JSONObject agentdRequest(String method, String path, JSONObject body)
            throws Exception {
        int currentPort = port;
        String currentToken = token;
        if (currentPort <= 0 || currentToken.isEmpty()) {
            throw new IllegalStateException("agentd 未运行");
        }
        HttpURLConnection connection = null;
        try {
            URL url = new URL("http://127.0.0.1:" + currentPort + path);
            connection = (HttpURLConnection) url.openConnection();
            connection.setRequestMethod(method);
            connection.setConnectTimeout(3000);
            connection.setReadTimeout(8000);
            connection.setRequestProperty("Authorization", "Bearer " + currentToken);
            if (body != null) {
                connection.setDoOutput(true);
                connection.setRequestProperty("Content-Type", "application/json");
                try (OutputStream out = connection.getOutputStream()) {
                    out.write(body.toString().getBytes(StandardCharsets.UTF_8));
                }
            }
            int code = connection.getResponseCode();
            InputStream stream = code >= 400
                    ? connection.getErrorStream() : connection.getInputStream();
            String text = readAll(stream);
            if (text.isEmpty()) {
                throw new IllegalStateException("agentd 返回空响应（HTTP " + code + "）");
            }
            JSONObject value = new JSONObject(text);
            if (code >= 400 || !value.optBoolean("ok", false)) {
                JSONObject error = value.optJSONObject("error");
                String message = error == null
                        ? "agentd HTTP " + code
                        : error.optString("message", "agentd HTTP " + code);
                throw new IllegalStateException(message);
            }
            return value.optJSONObject("value");
        } finally {
            if (connection != null) {
                connection.disconnect();
            }
        }
    }

    private static String readAll(InputStream stream) {
        if (stream == null) {
            return "";
        }
        try (InputStream in = stream; ByteArrayOutputStream out = new ByteArrayOutputStream()) {
            byte[] buffer = new byte[4096];
            int read;
            while ((read = in.read(buffer)) > 0) {
                out.write(buffer, 0, read);
            }
            return out.toString("UTF-8");
        } catch (Exception error) {
            return "";
        }
    }

    private void writeMeshStatus(JSONObject status) {
        File target = new File(getFilesDir(), MESH_STATUS_FILE);
        File temp = new File(getFilesDir(), MESH_STATUS_FILE + ".tmp");
        try (FileOutputStream out = new FileOutputStream(temp)) {
            out.write(status.toString().getBytes(StandardCharsets.UTF_8));
            out.getFD().sync();
        } catch (Throwable error) {
            Log.w(TAG, "cannot write mesh status", error);
            return;
        }
        if (!temp.renameTo(target)) {
            //noinspection ResultOfMethodCallIgnored
            target.delete();
            //noinspection ResultOfMethodCallIgnored
            temp.renameTo(target);
        }
    }

    /**
     * Writes an error mirror, but keeps the last known pairing fields. A failed
     * poll (agentd restarting, a probe timeout) must never make the settings
     * page say "未配对" for a pairing that is still on disk.
     */
    private void writeMeshStatusError(String message) {
        JSONObject status = readMeshStatus(this);
        try {
            JSONObject previous = status;
            status = new JSONObject();
            status.put("ok", false);
            status.put("error", message == null ? "unknown" : message);
            status.put("ts", System.currentTimeMillis());
            for (String key : new String[] {
                    "paired", "code", "expiresIn", "enabled", "addr", "port"
            }) {
                if (previous.has(key)) {
                    status.put(key, previous.opt(key));
                }
            }
        } catch (Exception ignored) {
            // JSONObject.put with primitives never throws.
        }
        writeMeshStatus(status);
    }

    /** Read the mirror written by this process; used by the settings page. */
    public static JSONObject readMeshStatus(Context context) {
        File file = new File(context.getFilesDir(), MESH_STATUS_FILE);
        if (!file.isFile()) {
            return new JSONObject();
        }
        try (InputStream in = new java.io.FileInputStream(file)) {
            return new JSONObject(readAll(in));
        } catch (Throwable error) {
            return new JSONObject();
        }
    }

    /**
     * Dev/provisioning hook: `adb push` a JSON file to the app's external files
     * dir, then restart the service. The file is imported into Keystore-backed
     * storage and deleted immediately, so plaintext never persists.
     */
    private void importExternalConfig() {
        File dir = getExternalFilesDir(null);
        if (dir == null) {
            return;
        }
        File source = new File(dir, "agent-config.json");
        if (!source.isFile()) {
            return;
        }
        try {
            byte[] bytes = java.nio.file.Files.readAllBytes(source.toPath());
            JSONObject raw =
                    new JSONObject(new String(bytes, java.nio.charset.StandardCharsets.UTF_8));
            SettingsStore.save(this, raw);
            Log.i(TAG, "imported external agent-config.json into encrypted settings");
        } catch (Exception error) {
            Log.w(TAG, "failed to import external agent-config.json", error);
        } finally {
            //noinspection ResultOfMethodCallIgnored
            source.delete();
        }
    }

    private String newToken() {
        byte[] bytes = new byte[32];
        new SecureRandom().nextBytes(bytes);
        return Base64.encodeToString(bytes, Base64.URL_SAFE | Base64.NO_WRAP | Base64.NO_PADDING);
    }

    // ---- notifications ----------------------------------------------------

    private void createChannels() {
        NotificationManager manager = getSystemService(NotificationManager.class);
        NotificationChannel runtime = new NotificationChannel(
                CHANNEL_ID,
                getString(R.string.notification_channel),
                NotificationManager.IMPORTANCE_LOW);
        runtime.setDescription(getString(R.string.notification_channel_description));
        runtime.setShowBadge(false);
        runtime.enableVibration(false);
        runtime.setSound(null, null);
        manager.createNotificationChannel(runtime);
    }

    private void notifyStatus(String text) {
        startForeground(NOTIFICATION_ID, notification(text, true));
    }

    private Notification notification(String text, boolean ongoing) {
        Notification.Builder builder = new Notification.Builder(this, CHANNEL_ID)
                .setSmallIcon(R.drawable.ic_stat_agent)
                .setContentTitle("Nearby Agent")
                .setContentText(text)
                .setOngoing(ongoing)
                .setOnlyAlertOnce(true)
                .setContentIntent(settingsPendingIntent());

        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
            builder.setForegroundServiceBehavior(Notification.FOREGROUND_SERVICE_IMMEDIATE);
        }
        if (ongoing) {
            builder.addAction(R.drawable.ic_stat_agent, "设置", settingsPendingIntent());
        }
        return builder.build();
    }

    private PendingIntent settingsPendingIntent() {
        Intent settings = new Intent(this, SettingsActivity.class);
        return PendingIntent.getActivity(
                this,
                0,
                settings,
                PendingIntent.FLAG_UPDATE_CURRENT | PendingIntent.FLAG_IMMUTABLE);
    }

    // ---- entry points for the UI process ----------------------------------

    public static void start(Context context) {
        Intent intent = new Intent(context, AgentService.class).setAction(ACTION_START);
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
            context.startForegroundService(intent);
        } else {
            context.startService(intent);
        }
    }

    /**
     * Restarts the agent so a new config/API key takes effect. The service
     * process kills itself, then the UI process starts a fresh one.
     */
    public static void restart(Context context) {
        context.startService(new Intent(context, AgentService.class).setAction(ACTION_RESTART));
        new Handler(Looper.getMainLooper()).postDelayed(() -> start(context), 700);
    }
}
