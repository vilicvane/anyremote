package dev.anyremote.research.virtualdevice;

import android.app.Activity;
import android.hardware.display.VirtualDisplay;
import android.media.AudioFormat;
import android.media.AudioRecord;
import android.media.AudioTrack;
import android.os.SystemClock;
import java.io.File;
import java.io.FileOutputStream;
import java.lang.reflect.InvocationTargetException;
import java.lang.reflect.Method;
import java.lang.reflect.Proxy;
import java.util.List;
import java.util.concurrent.Executor;
import java.util.function.Consumer;
import org.json.JSONArray;
import org.json.JSONObject;

/** Privileged SystemApi experiment; reflection does not grant MODIFY_AUDIO_ROUTING. */
public final class LabAudio implements AutoCloseable {
    private static final int RATE = 48000;
    private final Activity owner;
    private final Object virtualDevice;
    private final VirtualDisplay display;
    private final Consumer<JSONObject> reporter;
    private Thread worker;
    private volatile boolean cancelled;

    private LabAudio(Activity owner, Object virtualDevice, VirtualDisplay display,
            Consumer<JSONObject> reporter) {
        this.owner = owner;
        this.virtualDevice = virtualDevice;
        this.display = display;
        this.reporter = reporter;
    }

    public static LabAudio open(Activity owner, Object virtualDevice, VirtualDisplay display,
            Consumer<JSONObject> reporter) {
        return new LabAudio(owner, virtualDevice, display, reporter);
    }

    public void startCapture(String label, int seconds) {
        start(label, seconds, 0);
    }

    public void startInjection(String label, int seconds, int frequencyHz) {
        if (frequencyHz < 100 || frequencyHz > 4000)
            throw new IllegalArgumentException("frequencyHz must be 100..4000");
        start(label, seconds, frequencyHz);
    }

    private synchronized void start(String label, int seconds, int frequency) {
        if (worker != null) throw new IllegalStateException("Audio job still active");
        if (label == null || !label.matches("[A-Za-z0-9_-]{1,64}"))
            throw new IllegalArgumentException("Invalid audio label");
        if (seconds < 1 || seconds > 20) throw new IllegalArgumentException("seconds must be 1..20");
        String direction = frequency == 0 ? "capture" : "inject";
        File file = new File(owner.getFilesDir(), "virtual-audio-" + direction + "-" + label + ".pcm");
        if (file.exists()) throw new IllegalArgumentException("Evidence label already exists");
        cancelled = false;
        worker = new Thread(() -> run(file, label, seconds, frequency), "virtual-audio-" + direction);
        worker.start();
    }

    private Object createAudioDevice() throws Exception {
        Class<?> callbackClass = Class.forName(
                "android.companion.virtual.audio.VirtualAudioDevice$AudioConfigurationChangeCallback");
        Object callback = Proxy.newProxyInstance(callbackClass.getClassLoader(),
                new Class<?>[] { callbackClass }, (proxy, method, args) -> {
                    if (method.getDeclaringClass() == Object.class) {
                        if (method.getName().equals("hashCode")) return System.identityHashCode(proxy);
                        if (method.getName().equals("equals")) return proxy == args[0];
                        return "AnyRemoteAudioCallback";
                    }
                    JSONArray configs = new JSONArray();
                    if (args != null && args.length > 0 && args[0] instanceof List) {
                        for (Object config : (List<?>) args[0]) {
                            JSONObject detail = object("description", config.toString());
                            try { detail.put("uid", invoke(config, "getClientUid", new Class<?>[0])); }
                            catch (Exception ignored) { detail.put("uidUnavailable", true); }
                            configs.put(detail);
                        }
                    }
                    event("virtualAudioConfiguration", "callback", method.getName(), "configs", configs);
                    return null;
                });
        return invoke(virtualDevice, "createVirtualAudioDevice",
                new Class<?>[] { VirtualDisplay.class, Executor.class, callbackClass },
                display, owner.getMainExecutor(), callback);
    }

    private void run(File file, String label, int seconds, int frequency) {
        boolean capture = frequency == 0;
        String direction = capture ? "capture" : "inject";
        Object audioDevice = null;
        long frames = 0;
        long emptyPolls = 0;
        double squareSum = 0;
        int peak = 0;
        long started = SystemClock.elapsedRealtime();
        String failure = null;
        try {
            audioDevice = createAudioDevice();
            AudioFormat format = new AudioFormat.Builder().setSampleRate(RATE)
                    .setEncoding(AudioFormat.ENCODING_PCM_16BIT)
                    // AudioMix uses output masks; createAudioRecordSink converts its capture mask.
                    .setChannelMask(AudioFormat.CHANNEL_OUT_MONO)
                    .build();
            Object stream = invoke(audioDevice, capture ? "startAudioCapture" : "startAudioInjection",
                    new Class<?>[] { AudioFormat.class }, format);
            Method transfer = stream.getClass().getMethod(capture ? "read" : "write",
                    short[].class, int.class, int.class, int.class);
            started = SystemClock.elapsedRealtime();
            long deadline = started + seconds * 1000L;
            long maxFrames = seconds * (long) RATE;
            event("virtualAudioStarted", "direction", direction, "label", label, "file", file.getName(),
                    "sampleRate", RATE, "channels", 1, "encoding", "pcm16le", "seconds", seconds,
                    "frequencyHz", frequency, "acceptance", "API started; PCM and receiver evidence required");
            short[] samples = new short[960];
            byte[] bytes = new byte[samples.length * 2];
            try (FileOutputStream output = new FileOutputStream(file)) {
                while (!cancelled && frames < maxFrames && SystemClock.elapsedRealtime() < deadline) {
                    int requested = (int) Math.min(samples.length, maxFrames - frames);
                    if (!capture) for (int i = 0; i < requested; i++) samples[i] = (short) Math.round(
                            8191.0 * Math.sin(2 * Math.PI * frequency * (frames + i) / RATE));
                    int count = (Integer) transfer.invoke(stream, samples, 0, requested,
                            capture ? AudioRecord.READ_NON_BLOCKING : AudioTrack.WRITE_NON_BLOCKING);
                    if (count < 0) throw new IllegalStateException("Audio transfer returned " + count);
                    if (count == 0) {
                        emptyPolls++;
                        // No callback exists for a missing or empty route; bounded retry avoids spinning.
                        Thread.sleep(10);
                        continue;
                    }
                    for (int i = 0; i < count; i++) {
                        short value = samples[i];
                        bytes[i * 2] = (byte) value;
                        bytes[i * 2 + 1] = (byte) (value >> 8);
                        squareSum += (double) value * value;
                        peak = Math.max(peak, Math.abs((int) value));
                    }
                    output.write(bytes, 0, count * 2);
                    frames += count;
                }
            }
        } catch (InterruptedException error) {
            if (!cancelled) failure = error.toString();
        } catch (Exception error) {
            failure = unwrap(error).toString();
        } finally {
            if (audioDevice != null) try { invoke(audioDevice, "close", new Class<?>[0]); }
            catch (Exception error) { event("virtualAudioCloseError", "error", unwrap(error).toString()); }
            event("virtualAudioCompleted", "direction", direction, "label", label, "file", file.getName(),
                    "frames", frames, "bytes", frames * 2, "rms", frames == 0 ? 0 : Math.sqrt(squareSum / frames) / 32768.0,
                    "peak", peak, "emptyPolls", emptyPolls, "cancelled", cancelled,
                    "durationMs", SystemClock.elapsedRealtime() - started, "error", failure == null ? JSONObject.NULL : failure);
            synchronized (this) { worker = null; }
        }
    }

    public void stop() {
        Thread active;
        synchronized (this) { cancelled = true; active = worker; }
        if (active != null) active.interrupt();
    }

    @Override public void close() {
        stop();
        Thread active;
        synchronized (this) { active = worker; }
        if (active != null && active != Thread.currentThread()) {
            try { active.join(1500); }
            catch (InterruptedException error) { Thread.currentThread().interrupt(); }
            if (active.isAlive()) throw new IllegalStateException("Audio disposal still pending; retain virtual device");
        }
    }

    private void event(String name, Object... values) {
        JSONObject detail = object("event", name, "displayId", display.getDisplay().getDisplayId(),
                "elapsedRealtimeMs", SystemClock.elapsedRealtime());
        try { for (int i = 0; i < values.length; i += 2) detail.put((String) values[i], values[i + 1]); }
        catch (Exception error) { throw new IllegalStateException(error); }
        reporter.accept(detail);
    }

    private static JSONObject object(Object... fields) {
        JSONObject result = new JSONObject();
        try { for (int i = 0; i < fields.length; i += 2) result.put((String) fields[i], fields[i + 1]); }
        catch (Exception error) { throw new IllegalStateException(error); }
        return result;
    }

    private static Object invoke(Object target, String name, Class<?>[] parameters, Object... args) throws Exception {
        return target.getClass().getMethod(name, parameters).invoke(target, args);
    }

    private static Throwable unwrap(Throwable error) {
        while (error instanceof InvocationTargetException && error.getCause() != null) error = error.getCause();
        return error;
    }
}
