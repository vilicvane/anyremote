package dev.anyremote.research.remote;

import android.content.Context;
import android.os.Handler;
import android.os.Looper;
import android.os.Process;
import android.os.SystemClock;
import android.util.Log;
import org.json.JSONObject;
import java.io.BufferedReader;
import java.io.BufferedWriter;
import java.io.File;
import java.io.FileOutputStream;
import java.io.InputStreamReader;
import java.io.OutputStreamWriter;
import java.net.InetSocketAddress;
import java.net.Socket;
import java.net.SocketTimeoutException;
import java.nio.charset.StandardCharsets;
import java.util.concurrent.atomic.AtomicInteger;
import java.util.function.Consumer;

/** Plain TCP, restricted to this emulator research environment; no production authentication. */
public final class LabConnection {
    private static LabConnection instance;
    private final Context context;
    private final Handler main = new Handler(Looper.getMainLooper());
    private final AtomicInteger generation = new AtomicInteger();
    private final Object sessionLock = new Object();
    private final Object logLock = new Object();
    private volatile ConnectionOutput currentOutput;
    private volatile Thread connector;
    private volatile String host = "10.0.2.2";
    private volatile int port = 28200;
    private volatile String lastEvent = "Not connected";
    private Consumer<String> observer;

    private LabConnection(Context context) {
        this.context = context.getApplicationContext();
        LabAccessibilityService.eventSink = payload -> serviceEvent(payload);
        LabInputMethodService.eventSink = payload -> serviceEvent(payload);
    }

    public static synchronized LabConnection get(Context context) {
        if (instance == null) instance = new LabConnection(context);
        return instance;
    }

    public static JSONObject object(Object... pairs) {
        JSONObject value = new JSONObject();
        try {
            for (int i = 0; i < pairs.length; i += 2) value.put((String) pairs[i], pairs[i + 1]);
        } catch (Exception error) { throw new IllegalArgumentException(error); }
        return value;
    }

    /** Immutable reply destination captured when a command is read, never on completion. */
    public final class Request {
        final JSONObject command;
        private final ConnectionOutput origin;

        private Request(JSONObject command, ConnectionOutput origin) {
            this.command = command;
            this.origin = origin;
        }

        String connectionId() { return origin == null ? null : origin.id; }
        boolean belongsTo(ConnectionOutput output) { return origin == output; }

        boolean send(JSONObject message) {
            try { message.put("connectionId", connectionId() == null ? JSONObject.NULL : connectionId()); }
            catch (Exception error) { throw new IllegalArgumentException(error); }
            return origin != null && origin.send(message.toString());
        }

        void reply(JSONObject result) {
            boolean ok = result.optBoolean("ok", true);
            JSONObject response = object("type", "response", "id", command.opt("id"), "ok", ok, "result", result);
            if (!ok) try { response.put("error", result.optString("error", "Command failed")); } catch (Exception ignored) { }
            if (!send(response)) event("requestResponseUndelivered", "ok", ok);
        }

        void fail(Throwable error) {
            reply(object("ok", false, "error", error.toString(), "errorClass", error.getClass().getName()));
        }

        void event(String name, Object... pairs) {
            JSONObject payload = object(pairs);
            try { payload.put("event", name); } catch (Exception ignored) { }
            eventObject(payload);
        }

        void eventObject(JSONObject payload) {
            try { payload.put("requestId", command.opt("id")); } catch (Exception ignored) { }
            logEvent(payload, origin, "request");
        }
    }

    Request localRequest(JSONObject command) { return new Request(command, null); }

    public void observe(Consumer<String> observer) {
        this.observer = observer;
        if (observer != null) observer.accept(lastEvent);
    }

    public JSONObject status() {
        ConnectionOutput output = currentOutput;
        return object("connected", output != null && output.isActive(), "host", host, "port", port,
                "connectionId", output == null ? JSONObject.NULL : output.id,
                "uid", Process.myUid(), "pid", Process.myPid());
    }

    public void connect(String targetHost, int targetPort) {
        disconnect();
        host = targetHost;
        port = targetPort;
        final int ticket = generation.incrementAndGet();
        connector = new Thread(() -> connectLoop(ticket, targetHost, targetPort), "lab-connect");
        connector.start();
    }

    public void disconnect() {
        ConnectionOutput previous;
        synchronized (sessionLock) {
            generation.incrementAndGet();
            previous = currentOutput;
            currentOutput = null;
        }
        if (previous != null) retire(previous);
        Thread previousThread = connector;
        connector = null;
        if (previousThread != null) previousThread.interrupt();
        event("networkDisconnected", "reason", "explicit_disconnect");
    }

    private void retire(ConnectionOutput output) {
        output.close();
        synchronized (sessionLock) {
            if (currentOutput == output) currentOutput = null;
        }
        // A late loss notification must not stop audio started by a replacement connection.
        main.post(() -> ProjectionService.onNetworkLost(output));
    }

    private void connectLoop(int ticket, String targetHost, int targetPort) {
        int attempt = 0;
        while (generation.get() == ticket) {
            Thread writer = null;
            Socket socket = new Socket();
            ConnectionOutput output = new ConnectionOutput(() -> {
                try { socket.close(); } catch (Exception ignored) { }
            });
            try {
                event("networkConnecting", "attempt", ++attempt, "host", targetHost, "port", targetPort);
                socket.connect(new InetSocketAddress(targetHost, targetPort), 5000);
                socket.setTcpNoDelay(true);
                socket.setKeepAlive(true);
                socket.setSoTimeout(30000);
                if (generation.get() != ticket) break;
                BufferedWriter stream = new BufferedWriter(new OutputStreamWriter(socket.getOutputStream(), StandardCharsets.UTF_8));
                stream.write(object("type", "hello", "role", "remote", "uid", Process.myUid(),
                        "pid", Process.myPid(), "package", context.getPackageName(), "connectionId", output.id).toString());
                stream.newLine();
                stream.flush();
                synchronized (sessionLock) {
                    if (generation.get() != ticket) break;
                    currentOutput = output;
                }
                writer = new Thread(() -> writeLoop(output, stream), "lab-write");
                writer.start();
                event("networkConnected", "attempt", attempt, "host", targetHost, "port", targetPort);
                BufferedReader input = new BufferedReader(new InputStreamReader(socket.getInputStream(), StandardCharsets.UTF_8));
                while (generation.get() == ticket && output.isActive()) {
                    String line;
                    try { line = input.readLine(); }
                    catch (SocketTimeoutException idle) {
                        event("networkIdle", "idleTimeoutSeconds", 30);
                        continue;
                    }
                    if (line == null) throw new java.io.EOFException("Host closed connection");
                    if (line.length() > 65536) throw new java.io.IOException("Command exceeds 64 KiB");
                    JSONObject command;
                    try { command = new JSONObject(line); }
                    catch (Exception error) {
                        event("commandParseError", "error", error.toString());
                        continue;
                    }
                    Request request = new Request(command, output);
                    main.post(() -> {
                        if (generation.get() == ticket && currentOutput == output && output.isActive())
                            ProjectionService.execute(context, request);
                    });
                }
            } catch (Exception error) {
                if (generation.get() == ticket) event("networkError", "error", error.toString(), "attempt", attempt);
            } finally {
                retire(output);
                if (writer != null) writer.interrupt();
            }
            if (generation.get() != ticket) break;
            event("networkReconnecting", "delayMs", 1000);
            try { Thread.sleep(1000); } catch (InterruptedException stop) { break; }
        }
    }

    private void writeLoop(ConnectionOutput output, BufferedWriter stream) {
        try {
            while (output.isActive()) {
                String line = output.take();
                if (!output.isActive()) break;
                stream.write(line);
                stream.newLine();
                stream.flush();
            }
        } catch (Exception error) {
            output.close();
        }
    }

    public void event(String name, Object... pairs) {
        JSONObject payload = object(pairs);
        try { payload.put("event", name); } catch (Exception ignored) { }
        serviceEvent(payload);
    }

    private void serviceEvent(JSONObject payload) { logEvent(payload, currentOutput, "service"); }

    private void logEvent(JSONObject payload, ConnectionOutput destination, String scope) {
        try {
            payload.put("type", "event");
            payload.put("eventScope", scope);
            payload.put("connectionId", destination == null ? JSONObject.NULL : destination.id);
            payload.put("elapsedRealtimeMs", SystemClock.elapsedRealtime());
            payload.put("wallTimeMs", System.currentTimeMillis());
            payload.put("uid", Process.myUid());
            payload.put("pid", Process.myPid());
            // Queued is not a delivery acknowledgement. Retired request events remain local evidence.
            payload.put("transportQueued", destination != null && destination.isActive());
            boolean queued = destination != null && destination.send(payload.toString());
            payload.put("transportQueued", queued);
        } catch (Exception error) { throw new IllegalArgumentException(error); }
        String line = payload.toString();
        synchronized (logLock) {
            try (FileOutputStream file = new FileOutputStream(new File(context.getFilesDir(), "remote-events.jsonl"), true)) {
                file.write((line + "\n").getBytes(StandardCharsets.UTF_8));
            } catch (Exception error) { Log.e("AnyRemoteRemote", "Event log write failed", error); }
        }
        Log.i("AnyRemoteRemote", line);
        lastEvent = line;
        main.post(() -> { if (observer != null) observer.accept(line); });
    }
}
