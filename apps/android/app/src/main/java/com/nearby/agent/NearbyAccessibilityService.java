package com.nearby.agent;

import android.accessibilityservice.AccessibilityService;
import android.util.Log;
import android.view.accessibility.AccessibilityEvent;

/**
 * Semantic UI control for the agent: dump the active window, click by text or
 * view id, type into the focused field, and trigger global navigation.
 */
public class NearbyAccessibilityService extends AccessibilityService {
    private static final String TAG = "NearbyA11y";
    private static volatile NearbyAccessibilityService instance;
    private static volatile String currentPackage = "";

    public static NearbyAccessibilityService get() {
        return instance;
    }

    /** Foreground package tracked from window-state events (empty when unknown). */
    public static String currentPackage() {
        return currentPackage;
    }

    @Override
    public void onServiceConnected() {
        super.onServiceConnected();
        instance = this;
        Log.i(TAG, "accessibility service connected");
    }

    @Override
    public void onAccessibilityEvent(AccessibilityEvent event) {
        if (event != null
                && event.getEventType() == AccessibilityEvent.TYPE_WINDOW_STATE_CHANGED
                && event.getPackageName() != null) {
            currentPackage = event.getPackageName().toString();
        }
    }

    @Override
    public void onInterrupt() {}

    @Override
    public void onDestroy() {
        if (instance == this) {
            instance = null;
            currentPackage = "";
        }
        super.onDestroy();
    }
}
