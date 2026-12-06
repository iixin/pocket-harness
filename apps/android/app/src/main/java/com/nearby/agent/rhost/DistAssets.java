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
import java.security.MessageDigest;

/**
 * Copies the phone's distribution payload out of the APK into app-private
 * storage.
 *
 * <p>{@code scripts/build-dist.ps1} writes these files before Gradle packs the
 * APK:
 *
 * <pre>
 * assets/dist/BUILD.json     bundle sha256 + build record
 * assets/dist/manifest.json  name/version/sha256/size/DSH range/pairing
 * assets/dist/bundle.tgz     dsh-mobile-bridge package (npm pack layout)
 * assets/dist/install.md     install guide, {{BASE_URL}} filled per request
 * </pre>
 *
 * <p>They are copied to {@code filesDir/rhost/dist}, where the Rust Host's
 * {@code DistServer} serves them. Whether the copy is needed is decided by the
 * <em>bundle sha256</em>, never by a build rev alone: the extracted
 * {@code bundle.tgz} is re-hashed and compared with the sha256 baked into the
 * APK's {@code BUILD.json}. A stale extraction therefore cannot survive an app
 * update even if the stamp file is missing, unreadable, or was written by an
 * older app version, and a phone that already holds the identical bundle pays
 * nothing on ordinary restarts.
 */
public final class DistAssets {
    private static final String TAG = "rhost";
    /** Asset directory inside the APK. */
    public static final String ASSET_DIR = "dist";
    /** Stamp written next to the extracted payload (holds the bundle sha256). */
    private static final String STAMP = "dist.stamp";
    /** Directory the Rust Host reads (`stateDir/dist`). */
    public static final String TARGET_DIR = "rhost/dist";

    private DistAssets() {}

    /**
     * Ensures the extracted distribution payload exists and matches the APK.
     *
     * @return the directory, or {@code null} when the APK predates the payload
     *     (the Host then simply has no `/dist` listener)
     */
    public static synchronized File ensure(Context context) {
        File files = context.getFilesDir();
        File target = new File(files, TARGET_DIR);
        byte[] buildBytes = readAsset(context.getAssets(), ASSET_DIR + "/BUILD.json");
        if (buildBytes == null) {
            Log.w(TAG, "[rhost] assets/" + ASSET_DIR + "/BUILD.json missing; "
                    + "APK was built without the mobile-bridge distribution payload");
            return null;
        }
        String build = new String(buildBytes, StandardCharsets.UTF_8);
        byte[] manifestBytes = readAsset(context.getAssets(), ASSET_DIR + "/manifest.json");
        String expected = bundleShaOf(build, manifestBytes == null
                ? "" : new String(manifestBytes, StandardCharsets.UTF_8));
        if (expected == null) {
            Log.w(TAG, "[rhost] BUILD.json/manifest.json carry no bundle sha256; "
                    + "re-extracting every launch");
        }
        File stampFile = new File(files, "rhost/" + STAMP);
        File extracted = new File(target, "bundle.tgz");
        if (target.isDirectory()
                && new File(target, "manifest.json").isFile()
                && new File(target, "install.md").isFile()
                && extracted.isFile()
                && expected != null
                && expected.equals(sha256Of(extracted))
                && expected.equals(readFileText(stampFile))) {
            Log.i(TAG, "[rhost] dist assets up to date sha256=" + shortSha(expected)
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
            File fresh = new File(target, "bundle.tgz");
            if (!new File(target, "manifest.json").isFile()
                    || !new File(target, "install.md").isFile()
                    || !fresh.isFile()) {
                throw new IOException("extracted payload is incomplete");
            }
            String actual = sha256Of(fresh);
            if (expected != null && !expected.equals(actual)) {
                throw new IOException("extracted bundle.tgz sha256 mismatch: expected "
                        + expected + " got " + actual);
            }
            writeFile(stampFile, expected != null ? expected : actual);
            Log.i(TAG, "[rhost] dist assets extracted sha256=" + shortSha(expected != null ? expected : actual)
                    + " files=" + copied + " elapsedMs=" + elapsed + " dir=" + target);
            return target;
        } catch (Throwable error) {
            Log.e(TAG, "[rhost] dist asset extraction failed from assets/" + ASSET_DIR
                    + " to " + target, error);
            return null;
        }
    }

    /** The bundle sha256 from BUILD.json (preferred) or manifest.json, or null. */
    private static String bundleShaOf(String buildJson, String manifestJson) {
        String sha = jsonString(buildJson, "sha256");
        if (isSha256(sha)) return sha;
        String fromManifest = jsonString(manifestJson, "sha256");
        if (isSha256(fromManifest)) return fromManifest;
        // Older APKs only stamped the rev (which was a sha256 prefix): the stamp
        // cannot prove content equality, so treat it as unknown and re-extract.
        return null;
    }

    private static boolean isSha256(String value) {
        if (value == null || value.length() != 64) return false;
        for (int i = 0; i < value.length(); i++) {
            char c = value.charAt(i);
            boolean hex = (c >= '0' && c <= '9') || (c >= 'a' && c <= 'f') || (c >= 'A' && c <= 'F');
            if (!hex) return false;
        }
        return true;
    }

    private static String shortSha(String sha) {
        return sha == null ? "?" : sha.substring(0, Math.min(12, sha.length()));
    }

    /** SHA-256 of a file as lowercase hex, or "" when unreadable. */
    private static String sha256Of(File file) {
        if (file == null || !file.isFile()) return "";
        try (InputStream in = new FileInputStream(file)) {
            MessageDigest digest = MessageDigest.getInstance("SHA-256");
            byte[] buffer = new byte[64 * 1024];
            int read;
            while ((read = in.read(buffer)) > 0) {
                digest.update(buffer, 0, read);
            }
            StringBuilder hex = new StringBuilder(64);
            for (byte b : digest.digest()) {
                hex.append(Character.forDigit((b >> 4) & 0xf, 16));
                hex.append(Character.forDigit(b & 0xf, 16));
            }
            return hex.toString();
        } catch (Throwable error) {
            return "";
        }
    }

    /** The first string value of {@code key} in a small, flat-ish JSON document. */
    private static String jsonString(String json, String key) {
        if (json == null) return null;
        int at = json.indexOf("\"" + key + "\"");
        if (at < 0) return null;
        int colon = json.indexOf(':', at);
        if (colon < 0) return null;
        int start = json.indexOf('"', colon);
        int end = start < 0 ? -1 : json.indexOf('"', start + 1);
        if (start < 0 || end < 0) return null;
        return json.substring(start + 1, end).trim();
    }

    private static int copyDir(AssetManager assets, String path, File dir) throws IOException {
        String[] children = assets.list(path);
        if (children == null) return 0;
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

    /** Raw bytes of an APK asset, or null when the asset is absent. */
    private static byte[] readAsset(AssetManager assets, String path) {
        try (InputStream in = assets.open(path)) {
            ByteArrayOutputStream out = new ByteArrayOutputStream();
            byte[] buffer = new byte[8192];
            int read;
            while ((read = in.read(buffer)) > 0) {
                out.write(buffer, 0, read);
            }
            return out.toByteArray();
        } catch (Throwable error) {
            return null;
        }
    }

    private static String readFileText(File file) {
        if (file == null || !file.isFile()) return "";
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
        if (file == null || !file.exists()) return;
        File[] children = file.listFiles();
        if (children != null) {
            for (File child : children) deleteRecursively(child);
        }
        //noinspection ResultOfMethodCallIgnored
        file.delete();
    }
}
