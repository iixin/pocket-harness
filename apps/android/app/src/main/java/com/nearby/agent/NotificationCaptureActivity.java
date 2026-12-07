package com.nearby.agent;

import android.app.Activity;
import android.content.Intent;
import android.graphics.drawable.ColorDrawable;
import android.graphics.drawable.GradientDrawable;
import android.os.Bundle;
import android.provider.Settings;
import android.text.TextUtils;
import android.util.TypedValue;
import android.view.Gravity;
import android.view.ViewGroup;
import android.widget.LinearLayout;
import android.widget.ScrollView;
import android.widget.TextView;
import android.widget.Toast;

import org.json.JSONObject;

import java.util.List;

/** Lists recent user-app notifications and lets the user hand one to the agent. */
public class NotificationCaptureActivity extends Activity {
    private int BG;
    private int PANEL;
    private int TEXT;
    private int TEXT_DIM;
    private int ACCENT;
    private LinearLayout list;

    @Override
    protected void onCreate(Bundle state) {
        super.onCreate(state);
        ThemeManager.apply(this);
        ThemeManager.Palette palette = ThemeManager.palette(this);
        BG = palette.bg;
        PANEL = palette.panel;
        TEXT = palette.text;
        TEXT_DIM = palette.dim;
        ACCENT = palette.accent;

        LinearLayout root = new LinearLayout(this);
        root.setOrientation(LinearLayout.VERTICAL);
        root.setBackgroundColor(BG);
        int pad = dp(20);
        root.setPadding(pad, dp(56), pad, pad);

        TextView title = new TextView(this);
        title.setText("最近通知");
        title.setTextSize(20);
        title.setTextColor(TEXT);
        title.setTypeface(title.getTypeface(), android.graphics.Typeface.BOLD);
        root.addView(title);

        TextView hint = new TextView(this);
        hint.setText("只保留用户 App 的通知最近 20 条；系统提示、常驻通知和本应用通知会被过滤。");
        hint.setTextSize(12);
        hint.setTextColor(TEXT_DIM);
        hint.setPadding(0, dp(6), 0, dp(10));
        root.addView(hint);

        TextView access = new TextView(this);
        access.setText("通知访问设置 ›");
        access.setTextSize(13);
        access.setTextColor(ACCENT);
        access.setMinHeight(dp(44));
        access.setOnClickListener(v -> openListenerSettings());
        root.addView(access);

        ScrollView scroll = new ScrollView(this);
        list = new LinearLayout(this);
        list.setOrientation(LinearLayout.VERTICAL);
        scroll.addView(list);
        root.addView(scroll, new LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT, 0, 1f));

        setContentView(root);
        getWindow().setBackgroundDrawable(new ColorDrawable(BG));
        ThemeManager.applyBars(this, palette);
    }

    @Override
    protected void onResume() {
        super.onResume();
        refresh();
    }

    private void refresh() {
        list.removeAllViews();
        if (!AgentNotificationListener.isEnabled(this)) {
            list.addView(empty("尚未开启通知访问。授权后最近通知会出现在这里。"));
            return;
        }
        List<JSONObject> items = AgentNotificationListener.recent(this);
        if (items.isEmpty()) {
            list.addView(empty("暂无可用的通知"));
            return;
        }
        for (JSONObject item : items) {
            list.addView(row(item));
        }
    }

    private TextView empty(String text) {
        TextView note = new TextView(this);
        note.setText(text);
        note.setTextSize(13);
        note.setTextColor(TEXT_DIM);
        note.setPadding(dp(4), dp(16), dp(4), 0);
        return note;
    }

    private LinearLayout row(JSONObject item) {
        LinearLayout card = new LinearLayout(this);
        card.setOrientation(LinearLayout.HORIZONTAL);
        card.setGravity(Gravity.TOP);
        card.setPadding(dp(14), dp(12), dp(8), dp(12));
        GradientDrawable background = new GradientDrawable();
        background.setColor(PANEL);
        background.setCornerRadius(dp(14));
        background.setStroke(dp(1), paletteLine());
        card.setBackground(background);

        LinearLayout content = new LinearLayout(this);
        content.setOrientation(LinearLayout.VERTICAL);

        TextView meta = new TextView(this);
        meta.setText(item.optString("package"));
        meta.setTextSize(11);
        meta.setTextColor(TEXT_DIM);
        content.addView(meta);

        TextView heading = new TextView(this);
        heading.setText(item.optString("title"));
        heading.setTextSize(14);
        heading.setTextColor(TEXT);
        content.addView(heading);

        TextView body = new TextView(this);
        body.setText(item.optString("text"));
        body.setTextSize(13);
        body.setTextColor(TEXT_DIM);
        body.setMaxLines(5);
        body.setEllipsize(TextUtils.TruncateAt.END);
        content.addView(body);

        if (item.optBoolean("actionable", false)) {
            LinearLayout actions = new LinearLayout(this);
            actions.setOrientation(LinearLayout.HORIZONTAL);
            actions.setPadding(0, dp(8), 0, 0);
            TextView send = action("交给 Host");
            send.setOnClickListener(v -> capture(item));
            actions.addView(send);
            content.addView(actions);
        } else {
            TextView info = new TextView(this);
            info.setText("信息通知 · 无可用操作");
            info.setTextSize(11);
            info.setTextColor(TEXT_DIM);
            info.setPadding(0, dp(8), 0, 0);
            content.addView(info);
        }

        card.addView(content, new LinearLayout.LayoutParams(
                0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f));

        TextView dismiss = new TextView(this);
        dismiss.setText("×");
        dismiss.setTextSize(22);
        dismiss.setTextColor(TEXT_DIM);
        dismiss.setGravity(Gravity.CENTER);
        dismiss.setMinWidth(dp(40));
        dismiss.setMinHeight(dp(40));
        dismiss.setOnClickListener(v -> {
            AgentNotificationListener.dismiss(this, item);
            refresh();
        });
        card.addView(dismiss, new LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.WRAP_CONTENT, ViewGroup.LayoutParams.WRAP_CONTENT));

        LinearLayout wrapper = new LinearLayout(this);
        wrapper.setOrientation(LinearLayout.VERTICAL);
        wrapper.setPadding(0, 0, 0, dp(10));
        wrapper.addView(card, new LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT));
        return wrapper;
    }

    private TextView action(String label) {
        TextView view = new TextView(this);
        view.setText(label);
        view.setTextSize(13);
        view.setTextColor(ACCENT);
        view.setPadding(0, dp(6), dp(18), dp(6));
        return view;
    }

    private int paletteLine() {
        return ThemeManager.palette(this).line;
    }

    private void capture(JSONObject item) {
        String title = item.optString("title");
        String body = item.optString("text");
        String text = (title.isEmpty() ? body : title + "\n" + body).trim();
        if (text.isEmpty()) {
            return;
        }
        Toast.makeText(this, "正在交给 Host…", Toast.LENGTH_SHORT).show();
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
                                        () ->
                                                Toast.makeText(
                                                                this,
                                                                "失败：" + error.getMessage(),
                                                                Toast.LENGTH_LONG)
                                                        .show());
                            }
                        },
                        "notification-capture")
                .start();
    }

    private void openListenerSettings() {
        try {
            startActivity(new Intent(Settings.ACTION_NOTIFICATION_LISTENER_SETTINGS));
        } catch (Exception error) {
            Toast.makeText(this, "无法打开通知访问设置", Toast.LENGTH_SHORT).show();
        }
    }

    private int dp(int value) {
        return Math.round(
                TypedValue.applyDimension(
                        TypedValue.COMPLEX_UNIT_DIP, value, getResources().getDisplayMetrics()));
    }
}
