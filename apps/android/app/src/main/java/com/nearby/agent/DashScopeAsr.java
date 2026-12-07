package com.nearby.agent;

import android.content.Context;
import android.media.AudioFormat;
import android.media.AudioRecord;
import android.media.MediaRecorder;
import android.os.Handler;
import android.os.Looper;
import android.util.Log;

import org.json.JSONObject;

import java.util.ArrayDeque;
import java.util.ArrayList;
import java.util.List;
import java.util.UUID;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicBoolean;

import okhttp3.OkHttpClient;
import okhttp3.Request;
import okhttp3.Response;
import okhttp3.WebSocket;
import okhttp3.WebSocketListener;
import okio.ByteString;

/**
 * Live dictation through DashScope's realtime ASR
 * (`qwen-audio-3.1-asr-flash-streaming`): run-task -> PCM16 16k frames ->
 * finish-task. Mirrors the desktop voice-stream bridge.
 */
public final class DashScopeAsr {
    public interface Listener {
        void onStarted();

        void onPartial(String text);

        /** One finalized sentence; the UI appends it to the input. */
        void onFinal(String text);

        /** Recording ended; no more callbacks will follow. */
        void onDone();

        void onError(String message);

        /** Server-side endpointing fired (sentence_end / speech_stopped). */
        default void onServerEndpoint() {}
    }

    private static final String TAG = "DashScopeAsr";
    private static final String URL = "wss://dashscope.aliyuncs.com/api-ws/v1/inference";
    private static final int SAMPLE_RATE = 16000;
    private static final long MAX_MS = 60_000;
    private static final long ENDPOINT_GRACE_MS = 1800;
    private static final long WATCHDOG_MS = 20_000;
    private static volatile DashScopeAsr active;

    private final Listener listener;
    private final Handler main = new Handler(Looper.getMainLooper());
    private final AtomicBoolean running = new AtomicBoolean(false);
    private final List<String> committed = new ArrayList<>();
    private final ArrayDeque<byte[]> pending = new ArrayDeque<>();

    private OkHttpClient client;
    private WebSocket socket;
    private AudioRecord recorder;
    private Thread capture;
    private String taskId;
    private volatile boolean started;
    private volatile boolean finishing;
    private volatile String partial = "";
    private boolean vad;
    private boolean sco;
    private volatile long lastServerEventAt;
    private volatile boolean endpointScheduled;

    private DashScopeAsr(Listener listener) {
        this.listener = listener;
    }

    public static void start(Context context, Listener listener) {
        begin(context, listener, false, false);
    }

    /** Use the server's endpointing (sentence_end / speech_stopped) to finish automatically. */
    public static void startWithVad(Context context, Listener listener) {
        begin(context, listener, true, false);
    }

    /**
     * Earphone wake path: capture from the active Bluetooth SCO headset mic instead of the
     * phone microphone. The caller is responsible for bringing SCO up first.
     */
    public static void startWithVadSco(Context context, Listener listener) {
        begin(context, listener, true, true);
    }

    private static void begin(Context context, Listener listener, boolean vad, boolean sco) {
        stop();
        DashScopeAsr session = new DashScopeAsr(listener);
        session.vad = vad;
        session.sco = sco;
        active = session;
        JSONObject settings = SettingsStore.load(context);
        String apiKey = settings.optString("asrApiKey", "").trim();
        String model = settings.optString("asrModel", "").trim();
        if (model.isEmpty()) {
            model = "qwen-audio-3.1-asr-flash-streaming";
        }
        if (apiKey.isEmpty()) {
            session.fail("还没有配置语音识别 Key（设置里的 asrApiKey）");
            return;
        }
        session.open(apiKey, model);
    }

    public static void stop() {
        DashScopeAsr session = active;
        if (session != null) {
            session.finishTask();
        }
    }

    public static void abort() {
        DashScopeAsr session = active;
        active = null;
        if (session != null) {
            session.close(false);
        }
    }

    private void open(String apiKey, String model) {
        taskId = UUID.randomUUID().toString();
        client = new OkHttpClient.Builder()
                .pingInterval(20, TimeUnit.SECONDS)
                .build();
        Request request = new Request.Builder()
                .url(URL)
                .header("Authorization", "Bearer " + apiKey)
                .build();
        socket = client.newWebSocket(request, new SocketListener(model));
        lastServerEventAt = System.currentTimeMillis();
        main.postDelayed(watchdog, 1000);
    }

    /** Safety net only: finish when the server has sent nothing for 20s. */
    private final Runnable watchdog =
            new Runnable() {
                @Override
                public void run() {
                    if (active != DashScopeAsr.this) {
                        return;
                    }
                    if (!finishing && endpointScheduled) {
                        main.postDelayed(this, 1000);
                        return;
                    }
                    if (!finishing
                            && System.currentTimeMillis() - lastServerEventAt > WATCHDOG_MS) {
                        Log.w(TAG, "server watchdog: no event for 20s");
                        finishTask();
                        return;
                    }
                    main.postDelayed(this, 1000);
                }
            };

    private final Runnable endpointFinish =
            new Runnable() {
                @Override
                public void run() {
                    if (active != DashScopeAsr.this) {
                        return;
                    }
                    if (finishing) {
                        return;
                    }
                    endpointScheduled = false;
                    Log.i(TAG, "endpoint grace elapsed -> finish");
                    finishTask();
                }
            };

    private void scheduleEndpointFinish() {
        if (finishing) {
            return;
        }
        endpointScheduled = true;
        main.removeCallbacks(endpointFinish);
        main.postDelayed(endpointFinish, ENDPOINT_GRACE_MS);
    }

    private void cancelEndpointGrace() {
        if (!endpointScheduled) {
            return;
        }
        endpointScheduled = false;
        main.removeCallbacks(endpointFinish);
    }

    private final class SocketListener extends WebSocketListener {
        private final String model;

        SocketListener(String model) {
            this.model = model;
        }

        @Override
        public void onOpen(WebSocket webSocket, Response response) {
            try {
                JSONObject header = new JSONObject()
                        .put("action", "run-task")
                        .put("task_id", taskId)
                        .put("streaming", "duplex");
                JSONObject parameters = new JSONObject()
                        .put("format", "pcm")
                        .put("sample_rate", SAMPLE_RATE)
                        .put("intermediate_result_enabled", true)
                        .put("disfluency_removal_enabled", true)
                        .put("enable_vad", true)
                        .put("max_sentence_silence", 1800)
                        .put("language_hints", new org.json.JSONArray().put("zh"));
                JSONObject payload = new JSONObject()
                        .put("task_group", "audio")
                        .put("task", "asr")
                        .put("function", "recognition")
                        .put("model", model)
                        .put("parameters", parameters)
                        .put("input", new JSONObject());
                JSONObject body = new JSONObject().put("header", header).put("payload", payload);
                webSocket.send(body.toString());
            } catch (Throwable error) {
                fail(String.valueOf(error.getMessage()));
            }
        }

        @Override
        public void onMessage(WebSocket webSocket, String text) {
            try {
                lastServerEventAt = System.currentTimeMillis();
                JSONObject event = new JSONObject(text);
                String name = event.optJSONObject("header") == null
                        ? ""
                        : event.optJSONObject("header").optString("event", "");
                if (name.contains("speech_started") || name.contains("speech-started")) {
                    cancelEndpointGrace();
                    return;
                }
                if (name.contains("speech_stopped") || name.contains("speech-stopped")) {
                    if (vad) {
                        Log.i(TAG, "server speech_stopped -> grace");
                        if (!finishing) {
                            main.post(listener::onServerEndpoint);
                        }
                        scheduleEndpointFinish();
                    }
                    return;
                }
                if ("task-started".equals(name)) {
                    started = true;
                    flushPending(webSocket);
                    startCapture(webSocket);
                    main.post(listener::onStarted);
                } else if ("result-generated".equals(name)) {
                    JSONObject sentence = event.optJSONObject("payload") == null
                            ? null
                            : event.optJSONObject("payload").optJSONObject("output") == null
                                    ? null
                                    : event.optJSONObject("payload")
                                            .optJSONObject("output")
                                            .optJSONObject("sentence");
                    if (sentence == null || sentence.optBoolean("heartbeat", false)) {
                        return;
                    }
                    String value = sentence.optString("text", "").trim();
                    if (value.isEmpty()) {
                        return;
                    }
                    if (!sentence.optBoolean("sentence_end", false)) {
                        cancelEndpointGrace();
                    }
                    if (sentence.optBoolean("sentence_end", false)) {
                        committed.add(value);
                        partial = "";
                        Log.i(TAG, "sentence end: " + value);
                        main.post(() -> listener.onFinal(value));
                        if (vad) {
                            Log.i(TAG, "server sentence_end -> grace");
                            if (!finishing) {
                                main.post(listener::onServerEndpoint);
                            }
                            scheduleEndpointFinish();
                        }
                    } else {
                        partial = value;
                        Log.i(TAG, "partial: " + value);
                        main.post(() -> listener.onPartial(value));
                    }
                } else if ("task-finished".equals(name)) {
                    complete();
                } else if ("task-failed".equals(name)) {
                    String message = event.optJSONObject("payload") == null
                            ? "语音识别失败"
                            : event.optJSONObject("payload").optString("message", "语音识别失败");
                    fail(message);
                }
            } catch (Throwable error) {
                Log.w(TAG, "bad event", error);
            }
        }

        @Override
        public void onFailure(WebSocket webSocket, Throwable error, Response response) {
            Log.w(
                    TAG,
                    "socket failure: "
                            + (error == null ? "null" : error.getClass().getSimpleName() + ": " + error.getMessage()));
            String pending = partial;
            if (!pending.isEmpty()) {
                partial = "";
                committed.add(pending);
                main.post(() -> listener.onFinal(pending));
            }
            if (!committed.isEmpty()) {
                active = null;
                close(false);
                main.post(listener::onDone);
                return;
            }
            fail(error == null ? "语音连接失败" : error.getMessage());
        }

        @Override
        public void onClosing(WebSocket webSocket, int code, String reason) {
            Log.i(TAG, "socket closing code=" + code + " reason=" + reason);
        }

        @Override
        public void onClosed(WebSocket webSocket, int code, String reason) {
            Log.i(TAG, "socket closed code=" + code + " reason=" + reason);
            String pending = partial;
            if (!pending.isEmpty()) {
                partial = "";
                committed.add(pending);
                main.post(() -> listener.onFinal(pending));
            }
            complete();
        }
    }

    private void startCapture(WebSocket webSocket) {
        try {
            int min = AudioRecord.getMinBufferSize(
                    SAMPLE_RATE,
                    AudioFormat.CHANNEL_IN_MONO,
                    AudioFormat.ENCODING_PCM_16BIT);
            recorder = new AudioRecord(
                    sco
                            ? MediaRecorder.AudioSource.VOICE_COMMUNICATION
                            : MediaRecorder.AudioSource.MIC,
                    SAMPLE_RATE,
                    AudioFormat.CHANNEL_IN_MONO,
                    AudioFormat.ENCODING_PCM_16BIT,
                    Math.max(min, 8192));
            recorder.startRecording();
            running.set(true);
            capture = new Thread(() -> {
                byte[] buffer = new byte[3200];
                long deadline = System.currentTimeMillis() + MAX_MS;
                while (running.get() && System.currentTimeMillis() < deadline) {
                    int read = recorder.read(buffer, 0, buffer.length);
                    if (read <= 0) {
                        continue;
                    }
                    if (!running.get()) {
                        break;
                    }
                    if (started) {
                        webSocket.send(ByteString.of(buffer, 0, read));
                    } else if (pending.size() < 50) {
                        byte[] copy = new byte[read];
                        System.arraycopy(buffer, 0, copy, 0, read);
                        pending.add(copy);
                    }
                }
                finishTask();
            }, "asr-capture");
            capture.start();
        } catch (Throwable error) {
            fail("麦克风启动失败：" + error.getMessage());
        }
    }

    private void flushPending(WebSocket webSocket) {
        while (!pending.isEmpty()) {
            try {
                webSocket.send(ByteString.of(pending.poll()));
            } catch (Throwable ignored) {
                return;
            }
        }
    }

    private synchronized void finishTask() {
        if (finishing || socket == null) {
            return;
        }
        finishing = true;
        endpointScheduled = false;
        main.removeCallbacks(endpointFinish);
        running.set(false);
        try {
            JSONObject header = new JSONObject()
                    .put("action", "finish-task")
                    .put("task_id", taskId)
                    .put("streaming", "duplex");
            socket.send(
                    new JSONObject()
                            .put("header", header)
                            .put("payload", new JSONObject().put("input", new JSONObject()))
                            .toString());
        } catch (Throwable error) {
            complete();
            return;
        }
        main.postDelayed(this::complete, 6000);
    }

    private String joined() {
        StringBuilder builder = new StringBuilder();
        for (String item : committed) {
            if (builder.length() > 0) {
                builder.append(' ');
            }
            builder.append(item);
        }
        if (!partial.isEmpty()) {
            if (builder.length() > 0) {
                builder.append(' ');
            }
            builder.append(partial);
        }
        return builder.toString();
    }

    private synchronized void complete() {
        if (active != this) {
            return;
        }
        String pending = partial;
        partial = "";
        Log.i(TAG, "complete pending=[" + pending + "] sentences=" + committed.size());
        active = null;
        close(true);
        if (!pending.isEmpty()) {
            main.post(() -> listener.onFinal(pending));
        }
        if (committed.isEmpty() && pending.isEmpty()) {
            main.post(() -> listener.onError("没听清，再说一次？"));
        } else {
            main.post(listener::onDone);
        }
    }

    private synchronized void fail(String message) {
        if (active != this) {
            return;
        }
        String pending = partial;
        partial = "";
        if (!pending.isEmpty()) {
            committed.add(pending);
        }
        boolean hadText = !committed.isEmpty();
        active = null;
        close(false);
        String detail = message == null || message.isEmpty() ? "语音识别失败" : message;
        Log.w(TAG, "fail: " + detail + " hadText=" + hadText);
        if (!pending.isEmpty()) {
            main.post(() -> listener.onFinal(pending));
        }
        if (hadText) {
            main.post(listener::onDone);
        } else {
            main.post(() -> listener.onError(detail));
        }
    }

    private void close(boolean graceful) {
        endpointScheduled = false;
        main.removeCallbacks(endpointFinish);
        running.set(false);
        try {
            if (recorder != null) {
                recorder.stop();
                recorder.release();
            }
        } catch (Throwable ignored) {
            // already stopped
        }
        recorder = null;
        try {
            if (socket != null) {
                if (graceful) {
                    socket.close(1000, "done");
                } else {
                    socket.cancel();
                }
            }
        } catch (Throwable ignored) {
            // already closed
        }
        socket = null;
        try {
            if (client != null) {
                client.dispatcher().executorService().shutdown();
            }
        } catch (Throwable ignored) {
            // best effort
        }
        client = null;
        if (capture != null && capture != Thread.currentThread()) {
            try {
                capture.join(500);
            } catch (InterruptedException ignored) {
                Thread.currentThread().interrupt();
            }
        }
        capture = null;
    }
}
