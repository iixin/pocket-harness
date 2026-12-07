package com.nearby.agent;

import android.app.Notification;
import android.app.NotificationChannel;
import android.app.NotificationManager;
import android.app.Service;
import android.content.Context;
import android.content.Intent;
import android.content.pm.ServiceInfo;
import android.graphics.Bitmap;
import android.graphics.PixelFormat;
import android.hardware.display.DisplayManager;
import android.hardware.display.VirtualDisplay;
import android.media.Image;
import android.media.ImageReader;
import android.media.projection.MediaProjection;
import android.media.projection.MediaProjectionManager;
import android.os.Build;
import android.os.Handler;
import android.os.HandlerThread;
import android.os.IBinder;
import android.util.DisplayMetrics;
import android.util.Log;
import android.view.WindowManager;

import java.io.File;
import java.io.FileOutputStream;
import java.nio.ByteBuffer;

/**
 * Device-tool screen capture. Must run as a mediaProjection foreground service
 * on Android 14+, so the projection is created here rather than in the activity;
 * {@code DeviceHost.screenshotProjection} grabs frames on demand.
 */
public class ScreenCaptureService extends Service {
    private static final String TAG = "ScreenCapture";
    public static final String ACTION_ARM_TOOL = "com.nearby.agent.action.ARM_TOOL_CAPTURE";
    public static final String EXTRA_RESULT_CODE = "resultCode";
    public static final String EXTRA_RESULT_DATA = "resultData";
    public static final String EXTRA_NAME = "name";
    private static final int NOTIFICATION_ID = 0x5302;
    private static final String CHANNEL_ID = "agent-screen";
    private static final long TOOL_TTL_MS = 5 * 60 * 1000L;

    private MediaProjection projection;
    private VirtualDisplay display;
    private ImageReader reader;
    private HandlerThread thread;

    /** Armed tool-mode instance (main process only). */
    private static volatile ScreenCaptureService toolInstance;

    private final Object frameLock = new Object();
    private Bitmap latestFrame;
    private int frameWidth;
    private int frameHeight;

    /**
     * Grab the newest frame the armed projection has produced and save it as a
     * PNG in the app's external files dir. Throws when no tool-mode projection is
     * armed or no frame arrived in time.
     */
    public static File captureToolFrame(String name) throws Exception {
        ScreenCaptureService service = toolInstance;
        if (service == null) {
            throw new IllegalStateException(
                    "MediaProjection 前台服务未就绪：请在「设置 → 设备操控 → 截图权限」重新授权");
        }
        return service.grabFrame(name);
    }

    public static boolean isToolArmed() {
        return toolInstance != null;
    }

    @Override
    public void onCreate() {
        super.onCreate();
        NotificationChannel channel = new NotificationChannel(
                CHANNEL_ID, "屏幕捕获", NotificationManager.IMPORTANCE_LOW);
        channel.setShowBadge(false);
        getSystemService(NotificationManager.class).createNotificationChannel(channel);
    }

    @Override
    public int onStartCommand(Intent intent, int flags, int startId) {
        Notification notification = new Notification.Builder(this, CHANNEL_ID)
                .setSmallIcon(R.drawable.ic_stat_agent)
                .setContentTitle("Nearby Agent")
                .setContentText("正在截取屏幕…")
                .setOngoing(true)
                .build();
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
            startForeground(
                    NOTIFICATION_ID,
                    notification,
                    ServiceInfo.FOREGROUND_SERVICE_TYPE_MEDIA_PROJECTION);
        } else {
            startForeground(NOTIFICATION_ID, notification);
        }

        if (intent == null) {
            stopSelf();
            return START_NOT_STICKY;
        }
        String action = intent.getAction();
        if (!ACTION_ARM_TOOL.equals(action)) {
            stopSelf();
            return START_NOT_STICKY;
        }
        int resultCode = intent.getIntExtra(EXTRA_RESULT_CODE, 0);
        Intent data = intent.getParcelableExtra(EXTRA_RESULT_DATA);
        try {
            armTool(resultCode, data);
        } catch (Exception error) {
            Log.w(TAG, "cannot arm tool capture", error);
            stopSelf();
        }
        return START_NOT_STICKY;
    }

    /**
     * Tool mode: create the projection inside this foreground service and keep
     * the latest frame in memory for on-demand captures (5 minute TTL).
     */
    private void armTool(int resultCode, Intent data) throws Exception {
        MediaProjectionManager manager =
                (MediaProjectionManager) getSystemService(MEDIA_PROJECTION_SERVICE);
        if (manager == null || data == null) {
            throw new IllegalStateException("MediaProjection 授权数据缺失");
        }
        projection = manager.getMediaProjection(resultCode, data);
        if (projection == null) {
            throw new IllegalStateException("MediaProjection 为空");
        }
        thread = new HandlerThread("screen-tool");
        thread.start();
        Handler handler = new Handler(thread.getLooper());
        projection.registerCallback(
                new MediaProjection.Callback() {
                    @Override
                    public void onStop() {
                        stopSelf();
                    }
                },
                handler);

        DisplayMetrics metrics = new DisplayMetrics();
        WindowManager windowManager = (WindowManager) getSystemService(WINDOW_SERVICE);
        windowManager.getDefaultDisplay().getRealMetrics(metrics);
        frameWidth = metrics.widthPixels;
        frameHeight = metrics.heightPixels;
        int density = metrics.densityDpi;

        reader = ImageReader.newInstance(frameWidth, frameHeight, PixelFormat.RGBA_8888, 2);
        reader.setOnImageAvailableListener(
                source -> {
                    Image image = null;
                    try {
                        image = source.acquireLatestImage();
                        if (image == null) {
                            return;
                        }
                        Bitmap bitmap = bitmapOf(image, frameWidth, frameHeight);
                        synchronized (frameLock) {
                            if (latestFrame != null) {
                                latestFrame.recycle();
                            }
                            latestFrame = bitmap;
                            frameLock.notifyAll();
                        }
                    } catch (Exception error) {
                        Log.w(TAG, "cannot decode tool frame", error);
                    } finally {
                        if (image != null) {
                            image.close();
                        }
                    }
                },
                handler);

        display = projection.createVirtualDisplay(
                "nearby-agent-tool",
                frameWidth,
                frameHeight,
                density,
                DisplayManager.VIRTUAL_DISPLAY_FLAG_AUTO_MIRROR,
                reader.getSurface(),
                null,
                handler);
        toolInstance = this;
        handler.postDelayed(this::stopSelf, TOOL_TTL_MS);
        Log.i(TAG, "tool capture armed " + frameWidth + "x" + frameHeight);
    }

    private File grabFrame(String name) throws Exception {
        Bitmap frame;
        synchronized (frameLock) {
            long deadline = System.currentTimeMillis() + 3000;
            while (latestFrame == null) {
                long remaining = deadline - System.currentTimeMillis();
                if (remaining <= 0) {
                    break;
                }
                frameLock.wait(remaining);
            }
            if (latestFrame == null) {
                throw new IllegalStateException("等待屏幕帧超时（3s）");
            }
            frame = latestFrame.copy(Bitmap.Config.ARGB_8888, false);
        }
        File dir = new File(getExternalFilesDir(null) == null
                ? getFilesDir() : getExternalFilesDir(null), "device-shots");
        if (!dir.isDirectory() && !dir.mkdirs()) {
            frame.recycle();
            throw new IllegalStateException("无法创建截图目录 " + dir);
        }
        File target = new File(dir, "shot-" + System.currentTimeMillis()
                + "-" + sanitize(name) + "-projection.png");
        try (FileOutputStream out = new FileOutputStream(target)) {
            frame.compress(Bitmap.CompressFormat.PNG, 100, out);
        } finally {
            frame.recycle();
        }
        return target;
    }

    private static Bitmap bitmapOf(Image image, int width, int height) {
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

    private static String sanitize(String value) {
        StringBuilder out = new StringBuilder();
        String text = value == null ? "" : value;
        for (int index = 0; index < text.length() && out.length() < 40; index++) {
            char ch = text.charAt(index);
            if ((ch >= 'a' && ch <= 'z') || (ch >= 'A' && ch <= 'Z')
                    || (ch >= '0' && ch <= '9') || ch == '_' || ch == '-') {
                out.append(ch);
            }
        }
        return out.length() == 0 ? "shot" : out.toString();
    }


    private void cleanup() {
        try {
            if (toolInstance == this) {
                toolInstance = null;
            }
            synchronized (frameLock) {
                if (latestFrame != null) {
                    latestFrame.recycle();
                    latestFrame = null;
                }
                frameLock.notifyAll();
            }
            if (display != null) {
                display.release();
                display = null;
            }
            if (reader != null) {
                reader.close();
                reader = null;
            }
            if (projection != null) {
                projection.stop();
                projection = null;
            }
            if (thread != null) {
                thread.quitSafely();
                thread = null;
            }
        } catch (Exception error) {
            Log.w(TAG, "cleanup failed", error);
        }
    }

    @Override
    public void onDestroy() {
        cleanup();
        super.onDestroy();
    }

    @Override
    public IBinder onBind(Intent intent) {
        return null;
    }
}
