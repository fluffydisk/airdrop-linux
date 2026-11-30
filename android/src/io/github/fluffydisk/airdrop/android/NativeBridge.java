package io.github.fluffydisk.airdrop.android;

import java.nio.charset.StandardCharsets;
import org.json.JSONException;
import org.json.JSONObject;

final class NativeBridge {
    static {
        System.loadLibrary("airdrop");
    }

    private NativeBridge() {}

    private static native byte[] call(byte[] json);

    static Object run(String operation, Object... fields) throws JSONException {
        JSONObject request = new JSONObject().put("operation", operation);
        for (int i = 0; i < fields.length; i += 2) {
            request.put((String) fields[i], fields[i + 1]);
        }
        byte[] response = call(request.toString().getBytes(StandardCharsets.UTF_8));
        JSONObject reply = new JSONObject(new String(response, StandardCharsets.UTF_8));
        if (reply.has("error")) {
            throw new IllegalStateException(reply.getString("error"));
        }
        return reply.opt("result");
    }
}
