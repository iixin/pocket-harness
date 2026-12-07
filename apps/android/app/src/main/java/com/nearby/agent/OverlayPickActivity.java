package com.nearby.agent;

import android.app.Activity;
import android.content.Intent;
import android.graphics.Bitmap;
import android.graphics.BitmapFactory;
import android.net.Uri;
import android.os.Bundle;
import android.widget.Toast;

import java.io.File;
import java.io.FileOutputStream;
import java.io.InputStream;
import java.util.UUID;

/** Transparent helper that picks one image for the floating overlay panel. */
public class OverlayPickActivity extends Activity {
    private static final int REQUEST_PICK = 0x4F01;

    @Override
    protected void onCreate(Bundle state) {
        super.onCreate(state);
        if (state != null) {
            finish();
            return;
        }
        Intent intent = new Intent(Intent.ACTION_GET_CONTENT);
        intent.setType("image/*");
        intent.addCategory(Intent.CATEGORY_OPENABLE);
        try {
            startActivityForResult(Intent.createChooser(intent, "选择图片"), REQUEST_PICK);
        } catch (Exception error) {
            Toast.makeText(this, "无法打开图片选择器", Toast.LENGTH_SHORT).show();
            finish();
        }
    }

    @Override
    protected void onActivityResult(int requestCode, int resultCode, Intent data) {
        super.onActivityResult(requestCode, resultCode, data);
        if (requestCode != REQUEST_PICK || resultCode != RESULT_OK || data == null) {
            finish();
            return;
        }
        Uri uri = data.getData();
        if (uri == null) {
            finish();
            return;
        }
        new Thread(
                        () -> {
                            try {
                                String path = save(uri);
                                startService(
                                        new Intent(this, OverlayBubbleService.class)
                                                .setAction(OverlayBubbleService.ACTION_ATTACH)
                                                .putExtra("path", path));
                            } catch (Exception error) {
                                runOnUiThread(
                                        () ->
                                                Toast.makeText(
                                                                this,
                                                                "图片处理失败："
                                                                        + error.getMessage(),
                                                                Toast.LENGTH_LONG)
                                                        .show());
                            } finally {
                                runOnUiThread(this::finish);
                            }
                        },
                        "overlay-pick")
                .start();
    }

    private String save(Uri uri) throws Exception {
        BitmapFactory.Options bounds = new BitmapFactory.Options();
        bounds.inJustDecodeBounds = true;
        try (InputStream in = getContentResolver().openInputStream(uri)) {
            BitmapFactory.decodeStream(in, null, bounds);
        }
        if (bounds.outWidth <= 0 || bounds.outHeight <= 0) {
            throw new IllegalStateException("无法读取图片尺寸");
        }
        int sample = 1;
        while (bounds.outWidth / sample > 2048 || bounds.outHeight / sample > 2048) {
            sample *= 2;
        }
        BitmapFactory.Options options = new BitmapFactory.Options();
        options.inSampleSize = sample;
        Bitmap bitmap;
        try (InputStream in = getContentResolver().openInputStream(uri)) {
            bitmap = BitmapFactory.decodeStream(in, null, options);
        }
        if (bitmap == null) {
            throw new IllegalStateException("无法读取图片");
        }
        File dir = new File(getFilesDir(), "attachments");
        if (!dir.isDirectory() && !dir.mkdirs()) {
            bitmap.recycle();
            throw new IllegalStateException("无法创建附件目录");
        }
        String name = UUID.randomUUID().toString().replace("-", "") + ".jpg";
        File target = new File(dir, name);
        boolean written;
        try (FileOutputStream out = new FileOutputStream(target)) {
            written = bitmap.compress(Bitmap.CompressFormat.JPEG, 85, out);
        } finally {
            bitmap.recycle();
        }
        if (!written || !target.isFile() || target.length() <= 0) {
            //noinspection ResultOfMethodCallIgnored
            target.delete();
            throw new IllegalStateException("图片保存失败");
        }
        return "attachments/" + name;
    }
}
