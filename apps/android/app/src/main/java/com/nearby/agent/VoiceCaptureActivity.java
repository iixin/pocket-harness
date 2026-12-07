package com.nearby.agent;

import android.app.Activity;
import android.content.Intent;
import android.os.Bundle;
import android.speech.RecognizerIntent;
import android.speech.SpeechRecognizer;
import android.widget.Toast;

import java.util.ArrayList;

/** Turns a spoken sentence into a Rust Host prompt. */
public class VoiceCaptureActivity extends Activity {
    private static final int REQUEST_SPEECH = 0x5401;

    @Override
    protected void onCreate(Bundle state) {
        super.onCreate(state);

        // Debug-only injection so capture flow can be tested without a
        // speech service (emulators usually lack one).
        String injected = getIntent().getStringExtra("text");
        if (BuildConfig.DEBUG && injected != null && !injected.trim().isEmpty()) {
            submit(injected.trim());
            return;
        }

        if (!SpeechRecognizer.isRecognitionAvailable(this)) {
            Toast.makeText(this, "此设备没有可用的语音识别服务", Toast.LENGTH_LONG).show();
            finish();
            return;
        }

        Intent intent = new Intent(RecognizerIntent.ACTION_RECOGNIZE_SPEECH);
        intent.putExtra(
                RecognizerIntent.EXTRA_LANGUAGE_MODEL,
                RecognizerIntent.LANGUAGE_MODEL_FREE_FORM);
        intent.putExtra(RecognizerIntent.EXTRA_LANGUAGE, "zh-CN");
        intent.putExtra(RecognizerIntent.EXTRA_PROMPT, "说出要交给 Agent 的事情");
        try {
            startActivityForResult(intent, REQUEST_SPEECH);
        } catch (Exception error) {
            Toast.makeText(this, "无法启动语音识别：" + error.getMessage(), Toast.LENGTH_LONG)
                    .show();
            finish();
        }
    }

    @Override
    protected void onActivityResult(int requestCode, int resultCode, Intent data) {
        super.onActivityResult(requestCode, resultCode, data);
        if (requestCode != REQUEST_SPEECH || resultCode != RESULT_OK || data == null) {
            finish();
            return;
        }
        ArrayList<String> results =
                data.getStringArrayListExtra(RecognizerIntent.EXTRA_RESULTS);
        if (results == null || results.isEmpty() || results.get(0).trim().isEmpty()) {
            Toast.makeText(this, "没有识别到内容", Toast.LENGTH_SHORT).show();
            finish();
            return;
        }
        submit(results.get(0).trim());
    }

    private void submit(String text) {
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
                        "voice-capture")
                .start();
    }
}
