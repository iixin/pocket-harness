package com.nearby.agent;

import android.app.Notification;
import android.app.NotificationChannel;
import android.app.NotificationManager;
import android.app.Service;
import android.content.Intent;
import android.media.AudioDeviceInfo;
import android.media.AudioManager;
import android.media.ToneGenerator;
import android.os.Handler;
import android.os.IBinder;
import android.os.Looper;
import android.util.Log;

/**
 * Runs the earphone voice-command session with no window at all: holds a microphone foreground
 * service, brings up Bluetooth SCO, streams the earbuds' microphone into DashScope ASR, then
 * hands the sentence to the Rust Host as a prompt (the official shell shows the result).
 */
public class VoiceCommandService extends Service {
    static final String ACTION_START = "com.nearby.agent.action.VOICE_COMMAND_START";
    private static final String TAG = "VoiceCommand";
    private static final String CHANNEL_ID = "voice-command";
    private static final int NOTIFICATION_ID = 21001;
    private static final long SCO_WAIT_MS = 4000;
    private static final long LISTEN_CAP_MS = 20000;

    private final Handler main = new Handler(Looper.getMainLooper());
    private final StringBuilder buffer = new StringBuilder();
    private AudioManager audioManager;
    private ToneGenerator tone;
    private boolean listening;
    private boolean finished;

    @Override
    public void onCreate() {
        super.onCreate();
        audioManager = (AudioManager) getSystemService(AUDIO_SERVICE);
        startForeground(NOTIFICATION_ID, notification("正在连接耳机麦克风…"));
    }

    @Override
    public int onStartCommand(Intent intent, int flags, int startId) {
        if (finished || listening) {
            return START_NOT_STICKY;
        }
        try {
            AgentService.start(this);
        } catch (Throwable ignored) {
        }
        String injected = intent == null ? null : intent.getStringExtra("text");
        if (BuildConfig.DEBUG && injected != null && !injected.trim().isEmpty()) {
            submit(injected.trim());
            return START_NOT_STICKY;
        }
        startScoThenListen();
        return START_NOT_STICKY;
    }

    @Override
    public IBinder onBind(Intent intent) {
        return null;
    }

    private Notification notification(String text) {
        NotificationManager manager = getSystemService(NotificationManager.class);
        NotificationChannel channel =
                new NotificationChannel(
                        CHANNEL_ID, "语音指令", NotificationManager.IMPORTANCE_LOW);
        channel.setShowBadge(false);
        channel.setSound(null, null);
        channel.setVibrationPattern(null);
        manager.createNotificationChannel(channel);
        return new Notification.Builder(this, CHANNEL_ID)
                .setSmallIcon(android.R.drawable.ic_btn_speak_now)
                .setContentTitle("Nearby Agent")
                .setContentText(text)
                .setOngoing(true)
                .setOnlyAlertOnce(true)
                .build();
    }

    private void updateNotification(String text) {
        try {
            getSystemService(NotificationManager.class).notify(NOTIFICATION_ID, notification(text));
        } catch (Throwable ignored) {
        }
    }

    /** This ROM drops most app logs from logcat, so keep a debug ledger on disk. */
    private void debug(String message) {
        if (!BuildConfig.DEBUG) {
            return;
        }
        try (java.io.FileWriter writer =
                new java.io.FileWriter(new java.io.File(getFilesDir(), "vc-debug.log"), true)) {
            writer.write(System.currentTimeMillis() + " " + message + "\n");
        } catch (Throwable ignored) {
        }
    }

    private void startScoThenListen() {
        try {
            audioManager.setMode(AudioManager.MODE_IN_COMMUNICATION);
        } catch (Throwable error) {
            Log.w(TAG, "setMode failed", error);
        }
        try {
            audioManager.startBluetoothSco();
            audioManager.setBluetoothScoOn(true);
        } catch (Throwable error) {
            Log.w(TAG, "startBluetoothSco failed", error);
        }
        try {
            for (AudioDeviceInfo device : audioManager.getAvailableCommunicationDevices()) {
                if (device.getType() == AudioDeviceInfo.TYPE_BLUETOOTH_SCO) {
                    audioManager.setCommunicationDevice(device);
                    break;
                }
            }
        } catch (Throwable error) {
            Log.w(TAG, "setCommunicationDevice failed", error);
        }
        new Thread(
                        () -> {
                            long deadline = System.currentTimeMillis() + SCO_WAIT_MS;
                            while (System.currentTimeMillis() < deadline) {
                                if (audioManager.isBluetoothScoOn()) {
                                    break;
                                }
                                try {
                                    Thread.sleep(100);
                                } catch (InterruptedException ignored) {
                                }
                            }
                            debug("scoOn=" + audioManager.isBluetoothScoOn());
                            main.post(this::startListening);
                        },
                        "sco-setup")
                .start();
    }

    private void startListening() {
        if (finished || listening) {
            return;
        }
        listening = true;
        main.postDelayed(() -> DashScopeAsr.stop(), LISTEN_CAP_MS);
        DashScopeAsr.startWithVadSco(
                this,
                new DashScopeAsr.Listener() {
                    @Override
                    public void onStarted() {
                        beep();
                        debug("asr started");
                        updateNotification("正在听…");
                    }

                    @Override
                    public void onPartial(String text) {
                        if (text != null && !text.isEmpty()) {
                            updateNotification("正在听：" + text);
                        }
                    }

                    @Override
                    public void onFinal(String text) {
                        debug("final: " + text);
                        if (text == null || text.trim().isEmpty()) {
                            return;
                        }
                        if (buffer.length() > 0) {
                            buffer.append(' ');
                        }
                        buffer.append(text.trim());
                    }

                    @Override
                    public void onServerEndpoint() {
                        updateNotification("识别完成，正在提交…");
                    }

                    @Override
                    public void onDone() {
                        debug("done buffer=" + buffer);
                        submit(buffer.toString().trim());
                    }

                    @Override
                    public void onError(String message) {
                        debug("asr error: " + message);
                        updateNotification("语音识别失败：" + message);
                        main.postDelayed(VoiceCommandService.this::stopNow, 2500);
                    }
                });
    }

    private void beep() {
        try {
            if (tone == null) {
                tone = new ToneGenerator(AudioManager.STREAM_MUSIC, 80);
            }
            tone.startTone(ToneGenerator.TONE_PROP_ACK, 150);
        } catch (Throwable ignored) {
        }
    }

    private void submit(String text) {
        if (finished) {
            return;
        }
        finished = true;
        if (text == null || text.trim().isEmpty()) {
            stopNow();
            return;
        }
        final String value = text.trim();
        updateNotification("正在交给 Agent…");
        new Thread(
                        () -> {
                            try {
                                String sessionId;
                                try {
                                    sessionId = trigger(value);
                                } catch (Exception first) {
                                    debug("host down, restarting and retrying");
                                    try {
                                        AgentService.start(this);
                                    } catch (Throwable ignored) {
                                    }
                                    Thread.sleep(1500);
                                    sessionId = trigger(value);
                                }
                                debug("trigger ok session=" + sessionId);
                                updateNotification("已交给 Agent");
                                main.postDelayed(this::stopNow, 1200);
                            } catch (Exception error) {
                                debug("trigger error: " + error);
                                updateNotification("提交失败：" + error.getMessage());
                                main.postDelayed(this::stopNow, 3000);
                            }
                        },
                        "voice-command-submit")
                .start();
    }

    private String trigger(String value) throws Exception {
        return HostApi.promptActive(this, value);
    }

    private void stopNow() {
        cleanupAudio();
        stopForeground(STOP_FOREGROUND_REMOVE);
        stopSelf();
    }

    private void cleanupAudio() {
        try {
            DashScopeAsr.abort();
        } catch (Throwable ignored) {
        }
        try {
            audioManager.stopBluetoothSco();
            audioManager.setBluetoothScoOn(false);
            audioManager.clearCommunicationDevice();
            audioManager.setMode(AudioManager.MODE_NORMAL);
        } catch (Throwable ignored) {
        }
        if (tone != null) {
            try {
                tone.release();
            } catch (Throwable ignored) {
            }
            tone = null;
        }
    }

    @Override
    public void onDestroy() {
        cleanupAudio();
        super.onDestroy();
    }
}
