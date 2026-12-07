package com.nearby.agent;

import android.app.Activity;
import android.content.Intent;
import android.os.Bundle;

/**
 * Transparent entry point for {@code android.intent.action.VOICE_COMMAND}: hands the work to
 * {@link VoiceCommandService} and finishes immediately, so nothing is drawn on screen.
 */
public class VoiceCommandActivity extends Activity {
    @Override
    protected void onCreate(Bundle state) {
        super.onCreate(state);
        Intent service =
                new Intent(this, VoiceCommandService.class)
                        .setAction(VoiceCommandService.ACTION_START);
        if (getIntent() != null && getIntent().hasExtra("text")) {
            service.putExtra("text", getIntent().getStringExtra("text"));
        }
        startForegroundService(service);
        finish();
    }
}
