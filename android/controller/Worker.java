package dev.savid.androidcollector;

import android.content.Context;
import java.io.*;
import java.nio.charset.StandardCharsets;
import java.util.concurrent.ExecutionException;
import java.util.concurrent.FutureTask;
import java.util.concurrent.TimeUnit;
import org.json.JSONObject;

final class Worker {
    static final String DIRECTORY = "/data/adb/android-collector";
    private final Context context;

    Worker(Context context) {
        this.context = context.getApplicationContext();
    }

    private byte[] asset(String name) throws IOException {
        try (InputStream in = context.getAssets().open(name)) {
            return bytes(in);
        }
    }

    private static byte[] bytes(InputStream in) throws IOException {
        ByteArrayOutputStream out = new ByteArrayOutputStream();
        byte[] buf = new byte[4096];
        int n;
        while ((n = in.read(buf)) != -1) {
            if (out.size() + n > 65536)
                throw new IOException("Response too large");
            out.write(buf, 0, n);
        }
        return out.toByteArray();
    }

    private static String quote(String s) {
        return "'" + s.replace("'", "'\\''") + "'";
    }

    String run(String action, JSONObject form) throws IOException, InterruptedException {
        String path = context.getApplicationInfo().nativeLibraryDir + "/libcollector.so";
        String script = "directory=" + quote(DIRECTORY) + "\nbinary=" + quote(path) + "\naction="
                + quote(action) + "\n" + new String(asset("control.sh"), StandardCharsets.UTF_8);
        byte[] data = action.equals("setup")
                ? asset("collector.toml")
                : (form == null ? new byte[0]
                                : (action.equals("start") ? form.optString("revision") : form.toString())
                                          .getBytes(StandardCharsets.UTF_8));
        if (data.length > 65536)
            throw new IOException("Settings too large. Edit collector.toml directly.");
        Process p;
        try {
            p = new ProcessBuilder("su", "-c", script).redirectErrorStream(true).start();
        } catch (IOException e) {
            throw new IOException("Root is unavailable. Allow Collector in your root manager.");
        }
        // A valid settings response can be larger than Android's pipe buffer.
        FutureTask<byte[]> reader = new FutureTask<>(() -> {
            try (InputStream input = p.getInputStream()) {
                return bytes(input);
            }
        });
        // Root approval may still be pending. A full stdin pipe must not
        // prevent the caller from reaching the process timeout.
        FutureTask<Void> writer = new FutureTask<>(() -> {
            try (OutputStream out = p.getOutputStream()) {
                out.write(data);
            }
            return null;
        });
        try {
            new Thread(reader, "collector-response").start();
            new Thread(writer, "collector-request").start();
            if (!p.waitFor(45, TimeUnit.SECONDS))
                throw new IOException("Timed out. Check root access and the receiver.");
            String message;
            try {
                message = new String(reader.get(2, TimeUnit.SECONDS), StandardCharsets.UTF_8).trim();
            } catch (ExecutionException | java.util.concurrent.TimeoutException e) {
                throw new IOException("Could not read the worker response.", e);
            }
            if (p.exitValue() != 0) {
                if (message.isEmpty() || message.length() > 240 || message.contains("Permission denied"))
                    throw new IOException("Check root access and the settings file.");
                throw new IOException(message);
            }
            try {
                writer.get(2, TimeUnit.SECONDS);
            } catch (ExecutionException | java.util.concurrent.TimeoutException e) {
                throw new IOException("Could not send the settings request.", e);
            }
            return message;
        } finally {
            p.destroy();
        }
    }
}
