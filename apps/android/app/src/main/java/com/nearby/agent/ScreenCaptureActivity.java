package com.nearby.agent;

import android.app.Activity;
import android.content.Intent;
import android.media.projection.MediaProjectionManager;
import android.os.Bundle;
import android.widget.Toast;

/**
 * Requests the one-shot MediaProjection consent used by the device tools.
 *
 * <p>The projection itself is created inside {@link ScreenCaptureService} (a
 * foreground service of type {@code mediaProjection}); the consent token is also
 * kept in {@link #pendingGrant} so {@code DeviceHost.screenshotProjection} can
 * fall back when Shizuku is unavailable. Android grants a token per capture
 * session, so it is single use: {@link #takeGrant()} clears it.
 */
public class ScreenCaptureActivity extends Activity {
    private static final int REQUEST_CAPTURE = 0x5301;
    /** Extra kept for old call sites; the only remaining consumer is the device tool. */
    public static final String EXTRA_FOR_DEVICE_TOOL = "for_device_tool";

    /** One MediaProjection consent token (main process only, consumed once). */
    public static final class PendingProjection {
        public final int resultCode;
        public final Intent data;

        PendingProjection(int resultCode, Intent data) {
            this.resultCode = resultCode;
            this.data = data;
        }
    }

    private static volatile PendingProjection pendingGrant;

    public static boolean hasGrant() {
        return pendingGrant != null;
    }

    /** Consume the consent token; {@code null} when none is waiting. */
    public static PendingProjection takeGrant() {
        PendingProjection grant = pendingGrant;
        pendingGrant = null;
        return grant;
    }

    @Override
    protected void onCreate(Bundle state) {
        super.onCreate(state);
        MediaProjectionManager manager =
                (MediaProjectionManager) getSystemService(MEDIA_PROJECTION_SERVICE);
        if (manager == null) {
            Toast.makeText(this, "此设备不支持屏幕捕获", Toast.LENGTH_SHORT).show();
            finish();
            return;
        }
        try {
            startActivityForResult(manager.createScreenCaptureIntent(), REQUEST_CAPTURE);
        } catch (Exception error) {
            Toast.makeText(this, "无法请求屏幕捕获：" + error.getMessage(), Toast.LENGTH_LONG)
                    .show();
            finish();
        }
    }

    @Override
    protected void onActivityResult(int requestCode, int resultCode, Intent data) {
        super.onActivityResult(requestCode, resultCode, data);
        if (requestCode != REQUEST_CAPTURE || resultCode != RESULT_OK || data == null) {
            finish();
            return;
        }
        getSharedPreferences("settings", MODE_PRIVATE)
                .edit()
                .putBoolean("screen_granted", true)
                .apply();
        pendingGrant = new PendingProjection(resultCode, data);
        // Android 14+ only allows a projection created inside a foreground
        // service of type mediaProjection, so arm the service right here
        // (this activity is in the foreground, so the start is allowed).
        try {
            Intent service = new Intent(this, ScreenCaptureService.class)
                    .setAction(ScreenCaptureService.ACTION_ARM_TOOL)
                    .putExtra(ScreenCaptureService.EXTRA_RESULT_CODE, resultCode)
                    .putExtra(ScreenCaptureService.EXTRA_RESULT_DATA, data)
                    .putExtra(ScreenCaptureService.EXTRA_NAME, "tool");
            startForegroundService(service);
            Toast.makeText(this, "截屏授权已交给设备工具（5 分钟内可多次截图）", Toast.LENGTH_SHORT)
                    .show();
        } catch (Throwable error) {
            Toast.makeText(this, "无法启动截屏前台服务：" + error.getMessage(),
                    Toast.LENGTH_LONG).show();
        }
        finish();
    }
}
