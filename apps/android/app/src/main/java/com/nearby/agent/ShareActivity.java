package com.nearby.agent;

import android.app.Activity;
import android.content.Intent;
import android.graphics.drawable.ColorDrawable;
import android.net.Uri;
import android.os.Bundle;
import android.util.TypedValue;
import android.view.Gravity;
import android.view.ViewGroup;
import android.view.WindowManager;
import android.widget.Button;
import android.widget.LinearLayout;
import android.widget.ScrollView;
import android.widget.TextView;
import android.widget.Toast;

/**
 * Share target for plain text. The retired agentd capture store is gone; the
 * text is handed straight to the Rust Host as a prompt (the official shell then
 * shows the conversation).
 */
public class ShareActivity extends Activity {
    private static final int BG = 0xFF14171C;
    private static final int TEXT = 0xFFE8ECF4;
    private static final int TEXT_DIM = 0xFF8B93A3;

    private String capturedText = "";
    private String source = "分享";
    private TextView status;

    @Override
    protected void onCreate(Bundle state) {
        super.onCreate(state);
        capturedText = readText(getIntent());
        source = readSource(getIntent());

        LinearLayout box = new LinearLayout(this);
        box.setOrientation(LinearLayout.VERTICAL);
        box.setBackgroundColor(BG);
        int pad = dp(22);
        box.setPadding(pad, pad, pad, pad);

        TextView title = new TextView(this);
        title.setText("交给 Nearby Agent");
        title.setTextSize(20);
        title.setTextColor(TEXT);
        title.setTypeface(title.getTypeface(), android.graphics.Typeface.BOLD);
        box.addView(title);

        TextView meta = new TextView(this);
        meta.setText("来源：" + source + " · 文本");
        meta.setTextSize(12);
        meta.setTextColor(TEXT_DIM);
        meta.setPadding(0, dp(6), 0, dp(10));
        box.addView(meta);

        ScrollView previewScroll = new ScrollView(this);
        TextView preview = new TextView(this);
        preview.setText(capturedText.isEmpty() ? "没有拿到可分享的文本。" : capturedText);
        preview.setTextSize(14);
        preview.setTextColor(TEXT);
        preview.setPadding(dp(12), dp(12), dp(12), dp(12));
        preview.setBackgroundColor(0xFF0B0D10);
        previewScroll.addView(preview);
        LinearLayout.LayoutParams previewParams =
                new LinearLayout.LayoutParams(
                        ViewGroup.LayoutParams.MATCH_PARENT, dp(240));
        box.addView(previewScroll, previewParams);

        status = new TextView(this);
        status.setTextSize(12);
        status.setTextColor(TEXT_DIM);
        status.setPadding(0, dp(10), 0, 0);
        box.addView(status);

        Button send = new Button(this);
        send.setText("交给 Host");
        send.setEnabled(!capturedText.isEmpty());
        send.setOnClickListener(v -> submit());
        box.addView(send);

        Button cancel = new Button(this);
        cancel.setText("取消");
        cancel.setOnClickListener(v -> finish());
        box.addView(cancel);

        setContentView(box);

        WindowManager.LayoutParams params = getWindow().getAttributes();
        params.width = WindowManager.LayoutParams.MATCH_PARENT;
        params.height = WindowManager.LayoutParams.WRAP_CONTENT;
        params.gravity = Gravity.CENTER;
        getWindow().setAttributes(params);
        getWindow().setBackgroundDrawable(new ColorDrawable(BG));
    }

    private String readText(Intent intent) {
        if (intent == null) {
            return "";
        }
        CharSequence text = intent.getCharSequenceExtra(Intent.EXTRA_TEXT);
        if (text == null) {
            text = intent.getStringExtra(Intent.EXTRA_TEXT);
        }
        if (text == null) {
            text = intent.getStringExtra(Intent.EXTRA_SUBJECT);
        }
        return text == null ? "" : text.toString().trim();
    }

    private String readSource(Intent intent) {
        Uri referrer = getReferrer();
        if (referrer != null) {
            String host = referrer.getHost();
            if (host != null && !host.isEmpty()) {
                return host;
            }
        }
        return source;
    }

    private void submit() {
        final String text = capturedText.trim();
        if (text.isEmpty()) {
            Toast.makeText(this, "没有可分享的文本", Toast.LENGTH_SHORT).show();
            return;
        }
        status.setText("正在交给 Host…");
        new Thread(
                        () -> {
                            try {
                                String sessionId = HostApi.promptActive(this, text);
                                runOnUiThread(
                                        () -> {
                                            startActivity(
                                                    new Intent(this, MainActivity.class)
                                                            .putExtra("sessionId", sessionId)
                                                            .addFlags(
                                                                    Intent.FLAG_ACTIVITY_NEW_TASK
                                                                            | Intent
                                                                                    .FLAG_ACTIVITY_CLEAR_TOP
                                                                            | Intent
                                                                                    .FLAG_ACTIVITY_SINGLE_TOP));
                                            finish();
                                        });
                            } catch (Exception error) {
                                runOnUiThread(
                                        () -> status.setText("失败：" + error.getMessage()));
                            }
                        },
                        "share-prompt")
                .start();
    }

    private int dp(int value) {
        return Math.round(
                TypedValue.applyDimension(
                        TypedValue.COMPLEX_UNIT_DIP,
                        value,
                        getResources().getDisplayMetrics()));
    }
}
