package com.nearby.agent;

import android.content.Context;
import android.util.Log;

import org.json.JSONArray;
import org.json.JSONObject;

import java.io.File;
import java.io.FileOutputStream;
import java.nio.charset.StandardCharsets;

/**
 * One-time copy of the legacy Keystore pairing blob into the Rust Host's
 * authoritative {@code files/rhost/pairing.json}.
 *
 * <p>Why: the pairing record used to live only in the Keystore-encrypted
 * {@code agent-pairing} prefs, which made the settings page's "已配对 N 台"
 * depend on a process-local copy and a transient mirror. The Rust Host now owns
 * {@code rhost/pairing.json} (single writer, atomic replacement), so a Host or
 * app restart reloads the same record. This class bridges the old install: it
 * copies the existing token/devices once, before the Host starts, so the
 * desktop token already in use keeps working.
 *
 * <p>After migration the Host is the only writer. The prefs are left untouched
 * (downgrade compatibility) but are never read again by the pairing path.
 */
final class PairingMigration {
    private static final String TAG = "PairingMigration";
    private static final String DIR = "rhost";
    private static final String FILE = "pairing.json";
    private static final String TEMP = "pairing.json.tmp";

    private PairingMigration() {}

    /**
     * True only for a readable Host document with a non-empty token. A corrupt
     * or empty file is treated as absent so the legacy blob can repair it
     * instead of the Host silently minting a token that invalidates desktops.
     */
    private static boolean hasUsableDocument(File file) {
        if (!file.isFile()) {
            return false;
        }
        try (java.io.FileInputStream in = new java.io.FileInputStream(file)) {
            byte[] bytes = new byte[(int) Math.min(file.length(), 64 * 1024)];
            int read = 0;
            while (read < bytes.length) {
                int count = in.read(bytes, read, bytes.length - read);
                if (count <= 0) {
                    break;
                }
                read += count;
            }
            JSONObject document =
                    new JSONObject(new String(bytes, 0, read, StandardCharsets.UTF_8));
            return !document.optString("pairToken", "").trim().isEmpty();
        } catch (Exception error) {
            Log.w(TAG, "[pair] existing pairing.json is unusable; re-migrating", error);
            return false;
        }
    }

    /** Idempotent: does nothing once the Host document exists. */
    static void ensure(Context context) {
        File dir = new File(context.getFilesDir(), DIR);
        File target = new File(dir, FILE);
        if (hasUsableDocument(target)) {
            return;
        }
        JSONObject pairing = SettingsStore.pairingSnapshot(context);
        String token = pairing.optString("pairToken", "").trim();
        JSONArray devices = pairing.optJSONArray("pairedDevices");
        int count = devices == null ? 0 : devices.length();
        if (token.isEmpty() && count == 0) {
            // Fresh install: the Host will generate its own token on first start.
            return;
        }
        try {
            JSONObject document = new JSONObject();
            document.put("version", 1);
            document.put("pairToken", token);
            JSONObject rows = new JSONObject();
            for (int index = 0; index < count; index++) {
                JSONObject row = devices.optJSONObject(index);
                if (row == null) {
                    continue;
                }
                String addr = row.optString("addr", "").trim();
                if (addr.isEmpty()) {
                    continue;
                }
                JSONObject value = new JSONObject();
                value.put("addr", addr);
                value.put("pairedAt", row.optLong("pairedAt", 0));
                rows.put(addr, value);
            }
            document.put("devices", rows);
            if (!dir.isDirectory() && !dir.mkdirs()) {
                throw new IllegalStateException("cannot create " + dir);
            }
            // Same atomic replacement as the Rust Host: sibling temp + rename,
            // so the Host never reads a half-written document.
            File temp = new File(dir, TEMP);
            try (FileOutputStream out = new FileOutputStream(temp, false)) {
                out.write(document.toString().getBytes(StandardCharsets.UTF_8));
                out.getFD().sync();
            }
            if (!temp.renameTo(target)) {
                throw new IllegalStateException("cannot rename " + temp);
            }
            Log.i(TAG, "[pair] migrated " + rows.length()
                    + " paired record(s) to rhost/pairing.json");
        } catch (Exception error) {
            Log.w(TAG, "[pair] pairing migration failed", error);
            // Never leave a temp file the Host could mistake for a document.
            //noinspection ResultOfMethodCallIgnored
            new File(dir, TEMP).delete();
        }
    }
}
