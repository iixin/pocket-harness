package com.nearby.agent;

import android.app.Application;

import com.nearby.agent.core.DeviceBridge;
import com.nearby.agent.core.DeviceHost;

/** Gives the Rust-side device and pairing bridges a context in every process. */
public class NearbyApp extends Application {
    @Override
    public void onCreate() {
        super.onCreate();
        DeviceBridge.setContext(this);
        PairingBridge.setContext(this);
        // The capability bridge runs in the main process (Shizuku + the
        // accessibility service live there); the :agent process only forwards.
        DeviceHost.setContext(this);
    }
}
