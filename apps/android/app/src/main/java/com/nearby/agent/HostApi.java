package com.nearby.agent;

import android.content.Context;
import android.net.Uri;
import android.util.Log;

import com.nearby.agent.rhost.RustHostManager;

import org.json.JSONArray;
import org.json.JSONObject;

import java.io.ByteArrayOutputStream;
import java.io.InputStream;
import java.io.OutputStream;
import java.net.HttpURLConnection;
import java.net.URL;
import java.nio.charset.StandardCharsets;
import java.util.Collections;
import java.util.List;
import java.util.concurrent.atomic.AtomicLong;

/**
 * Tiny authenticated client for the in-process Rust Host.
 *
 * <p>This replaces the retired agentd {@code LocalApi}: the Host listens on
 * loopback, authenticates browser-style with a cookie obtained by exchanging
 * the 6-digit pairing code at {@code GET /?token=}, and serves the DSH unary
 * envelope at {@code POST /api/<ns>/<method>}.
 *
 * <p>Only the calls the native screens need are wrapped here. The Host runs in
 * the {@code :agent} process, so every call is plain HTTP from this process.
 */
final class HostApi {
    private static final String TAG = "HostApi";
    private static final AtomicLong RPC = new AtomicLong();

    private static String cookieKey = "";
    private static String cookieValue = "";

    private HostApi() {}

    /** One base64 image block carried by a prompt. */
    static final class Image {
        final String mediaType;
        final String data;

        Image(String mediaType, String data) {
            this.mediaType = mediaType;
            this.data = data;
        }
    }

    /** One unary call; {@code request} is the method's {@code request} object. */
    static JSONObject call(Context context, String method, JSONObject request) throws Exception {
        JSONObject args = new JSONObject();
        args.put("request", request == null ? new JSONObject() : request);
        return post(context, method, args, true);
    }

    // ---- convenience used by the native screens ---------------------------

    /** {@code session/list} items, newest last (Host order is unsorted). */
    static JSONArray sessions(Context context) throws Exception {
        JSONObject value = call(context, "session/list", new JSONObject());
        JSONArray items = value == null ? null : value.optJSONArray("items");
        return items == null ? new JSONArray() : items;
    }

    /** The most recently updated session id, or "" when the Host has none. */
    static String newestSession(Context context) throws Exception {
        JSONArray items = sessions(context);
        String best = "";
        long bestAt = Long.MIN_VALUE;
        for (int index = 0; index < items.length(); index++) {
            JSONObject item = items.optJSONObject(index);
            if (item == null) {
                continue;
            }
            String id = item.optString("sessionId", "");
            if (id.isEmpty()) {
                continue;
            }
            long updated = item.optLong("updatedAt", 0);
            if (id.length() > 0 && (best.isEmpty() || updated > bestAt)) {
                best = id;
                bestAt = updated;
            }
        }
        return best;
    }

    /** The newest session, creating one when the Host is still empty. */
    static String ensureSession(Context context) throws Exception {
        String id = newestSession(context);
        if (!id.isEmpty()) {
            return id;
        }
        JSONObject created = call(context, "session/create", new JSONObject());
        String createdId = created == null ? "" : created.optString("sessionId", "");
        if (createdId.isEmpty()) {
            throw new IllegalStateException("本机 Host 无法创建会话");
        }
        return createdId;
    }

    /**
     * Sends one text prompt to {@code sessionId}.
     */
    static void prompt(Context context, String sessionId, String text) throws Exception {
        prompt(context, sessionId, text, Collections.emptyList());
    }

    /**
     * Sends text plus Anthropic-style base64 image blocks to {@code sessionId}.
     * Each image becomes {@code {type:"image", source:{type:"base64", …}}}.
     */
    static void prompt(
            Context context, String sessionId, String text, List<Image> images)
            throws Exception {
        if (sessionId == null || sessionId.isEmpty()) {
            throw new IllegalArgumentException("没有活动会话");
        }
        JSONObject request = new JSONObject();
        request.put("sessionId", sessionId);
        request.put("requestId", "java-" + RPC.incrementAndGet());
        JSONArray content = new JSONArray();
        JSONObject part = new JSONObject();
        part.put("type", "text");
        part.put("text", text == null ? "" : text);
        content.put(part);
        if (images != null) {
            for (Image image : images) {
                if (image == null || image.data == null || image.data.isEmpty()) {
                    continue;
                }
                JSONObject block = new JSONObject();
                block.put("type", "image");
                JSONObject source = new JSONObject();
                source.put("type", "base64");
                source.put("media_type", image.mediaType);
                source.put("data", image.data);
                block.put("source", source);
                content.put(block);
            }
        }
        request.put("content", content);
        call(context, "session/prompt", request);
    }

    /** Prompts the newest session (creating one when needed); returns its id. */
    static String promptActive(Context context, String text) throws Exception {
        return promptActive(context, text, Collections.emptyList());
    }

    /** Prompts the newest session with text + images; returns its id. */
    static String promptActive(Context context, String text, List<Image> images)
            throws Exception {
        String sessionId = ensureSession(context);
        prompt(context, sessionId, text, images);
        return sessionId;
    }

    /** {@code session/state} value ({@code running}, {@code cursor}, …). */
    static JSONObject state(Context context, String sessionId) throws Exception {
        JSONObject request = new JSONObject();
        request.put("sessionId", sessionId);
        JSONObject value = call(context, "session/state", request);
        return value == null ? new JSONObject() : value;
    }

    /** {@code session/events} page ({@code records}, {@code cursor}, …). */
    static JSONObject events(Context context, String sessionId, int maxMessages) throws Exception {
        JSONObject request = new JSONObject();
        request.put("sessionId", sessionId);
        if (maxMessages > 0) {
            request.put("maxMessages", maxMessages);
        }
        JSONObject value = call(context, "session/events", request);
        return value == null ? new JSONObject() : value;
    }

    // ---- transport --------------------------------------------------------

    private static synchronized String ensureCookie(Context context) throws Exception {
        int port = RustHostManager.port(context);
        String code = RustHostManager.readPairCode(context);
        if (code.isEmpty()) {
            throw new IllegalStateException("本机 Host 未启用或没有配对码");
        }
        String key = port + ":" + code;
        if (key.equals(cookieKey) && !cookieValue.isEmpty()) {
            return cookieValue;
        }
        HttpURLConnection connection = null;
        try {
            URL url = new URL("http://127.0.0.1:" + port + "/?token=" + Uri.encode(code));
            connection = (HttpURLConnection) url.openConnection();
            connection.setInstanceFollowRedirects(false);
            connection.setConnectTimeout(3000);
            connection.setReadTimeout(6000);
            connection.setRequestMethod("GET");
            int status = connection.getResponseCode();
            String setCookie = connection.getHeaderField("Set-Cookie");
            if (status != 303 || setCookie == null || setCookie.isEmpty()) {
                throw new IllegalStateException(
                        "本机 Host 未运行（配对码交换 HTTP " + status + "）");
            }
            cookieValue = setCookie.split(";", 2)[0].trim();
            cookieKey = key;
            Log.i(TAG, "host cookie acquired on 127.0.0.1:" + port);
            return cookieValue;
        } finally {
            if (connection != null) {
                connection.disconnect();
            }
        }
    }

    private static JSONObject post(
            Context context, String method, JSONObject args, boolean retry) throws Exception {
        String cookie = ensureCookie(context);
        int port = RustHostManager.port(context);
        JSONObject envelope = new JSONObject();
        envelope.put("type", "client-request");
        envelope.put("rpcId", "java-" + RPC.incrementAndGet());
        envelope.put("method", method);
        JSONObject payload = new JSONObject();
        payload.put("args", args);
        envelope.put("payload", payload);

        HttpURLConnection connection = null;
        try {
            URL url = new URL("http://127.0.0.1:" + port + "/api/" + method);
            connection = (HttpURLConnection) url.openConnection();
            connection.setRequestMethod("POST");
            connection.setConnectTimeout(3000);
            connection.setReadTimeout(30000);
            connection.setDoOutput(true);
            connection.setRequestProperty("Content-Type", "application/json");
            connection.setRequestProperty("Cookie", cookie);
            try (OutputStream out = connection.getOutputStream()) {
                out.write(envelope.toString().getBytes(StandardCharsets.UTF_8));
            }
            int status = connection.getResponseCode();
            if (status == 401 && retry) {
                // The Host restarted and its per-process cookie secret rotated.
                synchronized (HostApi.class) {
                    cookieValue = "";
                    cookieKey = "";
                }
                return post(context, method, args, false);
            }
            InputStream stream =
                    status >= 400 ? connection.getErrorStream() : connection.getInputStream();
            String text = readAll(stream);
            if (text.isEmpty()) {
                throw new IllegalStateException("本机 Host 返回空响应（HTTP " + status + "）");
            }
            JSONObject body = new JSONObject(text);
            JSONObject result = body.optJSONObject("result");
            if (result == null) {
                throw new IllegalStateException("本机 Host 响应缺少 result（HTTP " + status + "）");
            }
            if (result.optBoolean("ok", false)) {
                return result.optJSONObject("value");
            }
            JSONObject error = result.optJSONObject("error");
            String message = error == null
                    ? "本机 Host 调用失败（HTTP " + status + "）"
                    : error.optString("message", "本机 Host 调用失败");
            throw new IllegalStateException(message);
        } finally {
            if (connection != null) {
                connection.disconnect();
            }
        }
    }

    private static String readAll(InputStream stream) {
        if (stream == null) {
            return "";
        }
        try (InputStream in = stream; ByteArrayOutputStream out = new ByteArrayOutputStream()) {
            byte[] buffer = new byte[4096];
            int read;
            while ((read = in.read(buffer)) > 0) {
                out.write(buffer, 0, read);
            }
            return out.toString("UTF-8");
        } catch (Exception error) {
            return "";
        }
    }
}
