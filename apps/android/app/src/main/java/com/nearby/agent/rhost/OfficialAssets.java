package com.nearby.agent.rhost;

import android.content.Context;
import android.content.res.AssetManager;
import android.util.Log;

import java.io.ByteArrayOutputStream;
import java.io.File;
import java.io.FileInputStream;
import java.io.FileNotFoundException;
import java.io.FileOutputStream;
import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStream;
import java.nio.charset.StandardCharsets;

/**
 * Copies the official DSH Web shell out of the APK into app-private storage.
 *
 * <p>The APK ships the desktop install's {@code dist/} plus the client-module
 * bundles under {@code assets/official} (see {@code scripts/extract-official-dist.ps1}):
 *
 * <pre>
 * assets/official/BUILD.json                    rev stamp + counts
 * assets/official/dist/**                       @deepseek-ai/dsh-web-frontend/dist
 * assets/official/modules/dsh/node_modules/**   per client module: lib/client.js + assets
 * </pre>
 *
 * <p>On the first boot after an install/update they are copied to
 * {@code filesDir/rhost/official}, and that directory is handed to the Rust Host
 * through JNI. The Rust side then uses the existing directory-backed install
 * source: no {@code AAssetManager} plumbing, no 200 MB asar on the device, and a
 * plain path in logcat when something is missing.
 *
 * <p>The copy is skipped when the stamp matches, so ordinary restarts pay
 * nothing; an app update (new BUILD.json rev) re-extracts.
 */
public final class OfficialAssets {
    private static final String TAG = "rhost";
    /** Asset directory inside the APK. */
    public static final String ASSET_DIR = "official";
    /** Stamp written next to the extracted tree. */
    private static final String STAMP = "official.stamp";

    private OfficialAssets() {}

    /**
     * Ensures the extracted official tree exists and returns its root.
     *
     * @return the directory, or {@code null} when the APK has no official assets
     *     or the copy failed (logged with the exact path)
     */
    public static synchronized File ensure(Context context) {
        File files = context.getFilesDir();
        File target = new File(files, "rhost/official");
        String stamp = readAssetText(context.getAssets(), ASSET_DIR + "/BUILD.json");
        if (stamp == null) {
            Log.w(TAG, "[rhost] assets/" + ASSET_DIR + "/BUILD.json missing; "
                    + "APK was built without the official shell");
            return null;
        }
        String rev = revOf(stamp);
        File stampFile = new File(files, "rhost/" + STAMP);
        if (target.isDirectory()
                && new File(target, "dist/index.html").isFile()
                && rev.equals(readFileText(stampFile))) {
            Log.i(TAG, "[rhost] official assets already extracted rev=" + rev
                    + " dir=" + target);
            return target;
        }
        try {
            deleteRecursively(target);
            if (!target.mkdirs() && !target.isDirectory()) {
                throw new IOException("cannot create " + target);
            }
            long startedAt = System.currentTimeMillis();
            int copied = copyDir(context.getAssets(), ASSET_DIR, target);
            long elapsed = System.currentTimeMillis() - startedAt;
            if (!new File(target, "dist/index.html").isFile()) {
                throw new IOException("extracted tree has no dist/index.html");
            }
            writeFile(stampFile, rev);
            Log.i(TAG, "[rhost] official assets extracted rev=" + rev
                    + " files=" + copied + " elapsedMs=" + elapsed
                    + " dir=" + target);
            return target;
        } catch (Throwable error) {
            Log.e(TAG, "[rhost] official asset extraction failed from assets/"
                    + ASSET_DIR + " to " + target, error);
            return null;
        }
    }

    /** The {@code rev} field of BUILD.json, or the whole text when it is absent. */
    private static String revOf(String buildJson) {
        int at = buildJson.indexOf("\"rev\"");
        if (at < 0) {
            return trim(buildJson);
        }
        int colon = buildJson.indexOf(':', at);
        if (colon < 0) {
            return trim(buildJson);
        }
        int start = buildJson.indexOf('"', colon);
        int end = start < 0 ? -1 : buildJson.indexOf('"', start + 1);
        if (start < 0 || end < 0) {
            return trim(buildJson);
        }
        return buildJson.substring(start + 1, end);
    }

    private static String trim(String text) {
        String value = text == null ? "" : text.trim();
        return value.length() > 256 ? value.substring(0, 256) : value;
    }

    private static int copyDir(AssetManager assets, String path, File dir) throws IOException {
        String[] children = assets.list(path);
        if (children == null) {
            return 0;
        }
        int copied = 0;
        for (String child : children) {
            String childPath = path + "/" + child;
            File out = new File(dir, child);
            try (InputStream in = assets.open(childPath)) {
                try (OutputStream stream = new FileOutputStream(out)) {
                    byte[] buffer = new byte[64 * 1024];
                    int read;
                    while ((read = in.read(buffer)) > 0) {
                        stream.write(buffer, 0, read);
                    }
                }
                copied += 1;
            } catch (FileNotFoundException directory) {
                if (!out.mkdirs() && !out.isDirectory()) {
                    throw new IOException("cannot create " + out);
                }
                copied += copyDir(assets, childPath, out);
            }
        }
        return copied;
    }

    private static String readAssetText(AssetManager assets, String path) {
        try (InputStream in = assets.open(path)) {
            ByteArrayOutputStream out = new ByteArrayOutputStream();
            byte[] buffer = new byte[8192];
            int read;
            while ((read = in.read(buffer)) > 0) {
                out.write(buffer, 0, read);
            }
            return new String(out.toByteArray(), StandardCharsets.UTF_8);
        } catch (Throwable error) {
            return null;
        }
    }

    private static String readFileText(File file) {
        if (file == null || !file.isFile()) {
            return "";
        }
        try (InputStream in = new FileInputStream(file)) {
            ByteArrayOutputStream out = new ByteArrayOutputStream();
            byte[] buffer = new byte[4096];
            int read;
            while ((read = in.read(buffer)) > 0) {
                out.write(buffer, 0, read);
            }
            return new String(out.toByteArray(), StandardCharsets.UTF_8).trim();
        } catch (Throwable error) {
            return "";
        }
    }

    private static void writeFile(File file, String text) throws IOException {
        File parent = file.getParentFile();
        if (parent != null && !parent.isDirectory() && !parent.mkdirs()) {
            throw new IOException("cannot create " + parent);
        }
        try (OutputStream out = new FileOutputStream(file, false)) {
            out.write(text.getBytes(StandardCharsets.UTF_8));
        }
    }

    private static void deleteRecursively(File file) {
        if (file == null || !file.exists()) {
            return;
        }
        File[] children = file.listFiles();
        if (children != null) {
            for (File child : children) {
                deleteRecursively(child);
            }
        }
        //noinspection ResultOfMethodCallIgnored
        file.delete();
    }
}
