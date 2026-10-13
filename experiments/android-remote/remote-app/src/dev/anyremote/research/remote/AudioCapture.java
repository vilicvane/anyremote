package dev.anyremote.research.remote;

import android.Manifest;
import android.content.Context;
import android.content.pm.PackageManager;
import android.media.AudioAttributes;
import android.media.AudioFormat;
import android.media.AudioPlaybackCaptureConfiguration;
import android.media.AudioRecord;
import android.media.projection.MediaProjection;
import android.os.SystemClock;
import android.os.Handler;
import android.os.Looper;
import android.util.Base64;
import org.json.JSONArray;
import org.json.JSONObject;

/** Playback-only capture. A bounded worker owns AudioRecord release and responds to the start id. */
public final class AudioCapture {
    private final Context context;
    private volatile Thread worker;
    private volatile AudioRecord record;
    private volatile LabConnection.Request activeRequest;
    private volatile boolean stopping;
    private volatile String stopReason;

    public AudioCapture(Context context) {
        this.context = context;
    }

    public boolean isActive() { return worker != null; }

    public synchronized void start(MediaProjection projection, LabConnection.Request request) throws Exception {
        JSONObject command = request.command;
        if (worker != null) throw new IllegalStateException("Audio capture already active");
        if (context.checkSelfPermission(Manifest.permission.RECORD_AUDIO) != PackageManager.PERMISSION_GRANTED)
            throw new SecurityException("Grant RECORD_AUDIO from the foreground APP first");
        int seconds = command.optInt("durationSeconds", command.optInt("duration", 10));
        if (seconds < 1 || seconds > 30) throw new IllegalArgumentException("durationSeconds must be 1..30");
        AudioPlaybackCaptureConfiguration.Builder capture = new AudioPlaybackCaptureConfiguration.Builder(projection);
        JSONArray uids = command.optJSONArray("uids");
        if (uids == null || uids.length() == 0) throw new IllegalArgumentException("uids must explicitly name research fixture UIDs");
        int alpha = context.getPackageManager().getApplicationInfo("dev.anyremote.research.alpha", 0).uid;
        int beta = context.getPackageManager().getApplicationInfo("dev.anyremote.research.beta", 0).uid;
        for (int i = 0; i < uids.length(); i++) {
            int uid = uids.getInt(i);
            if (uid != alpha && uid != beta) throw new IllegalArgumentException("Only research fixture UIDs are permitted");
            capture.addMatchingUid(uid);
        }
        JSONArray usages = command.optJSONArray("usages");
        if (usages == null) {
            capture.addMatchingUsage(command.optInt("usage", AudioAttributes.USAGE_MEDIA));
        } else for (int i = 0; i < usages.length(); i++) capture.addMatchingUsage(usages.getInt(i));
        AudioFormat format = new AudioFormat.Builder().setEncoding(AudioFormat.ENCODING_PCM_16BIT)
                .setSampleRate(48000).setChannelMask(AudioFormat.CHANNEL_IN_MONO).build();
        int minimum = AudioRecord.getMinBufferSize(48000, AudioFormat.CHANNEL_IN_MONO, AudioFormat.ENCODING_PCM_16BIT);
        if (minimum <= 0) throw new IllegalStateException("Invalid minimum audio buffer: " + minimum);
        AudioRecord next = new AudioRecord.Builder().setAudioFormat(format)
                .setBufferSizeInBytes(Math.max(minimum, 19200))
                .setAudioPlaybackCaptureConfig(capture.build()).build();
        try {
            if (next.getState() != AudioRecord.STATE_INITIALIZED) throw new IllegalStateException("AudioRecord failed initialization");
            next.startRecording();
        } catch (Exception error) { next.release(); throw error; }
        record = next;
        activeRequest = request;
        stopping = false;
        stopReason = "duration_complete";
        final int duration = seconds;
        worker = new Thread(() -> read(next, request, duration), "playback-capture");
        request.event("audioStarted", "id", command.opt("id"), "uids", uids,
                "sampleRate", 48000, "channels", 1, "durationSeconds", seconds);
        worker.start();
        // A hard deadline also interrupts a blocked read; the worker still owns release.
        new Handler(Looper.getMainLooper()).postDelayed(() -> {
            if (record == next) stop("deadline");
        }, (seconds + 2L) * 1000);
    }

    private void read(AudioRecord source, LabConnection.Request request, int seconds) {
        JSONObject command = request.command;
        long total = 0;
        long chunks = 0;
        double sumSquares = 0;
        long start = SystemClock.elapsedRealtime();
        Exception failure = null;
        try {
            short[] samples = new short[4800];
            while (!stopping && total < (long) seconds * 48000
                    && SystemClock.elapsedRealtime() - start < (seconds + 2L) * 1000) {
                int count = source.read(samples, 0, (int) Math.min(samples.length, seconds * 48000L - total), AudioRecord.READ_BLOCKING);
                if (count < 0) {
                    if (stopping) break;
                    throw new IllegalStateException("AudioRecord.read returned " + count);
                }
                if (count == 0) continue;
                byte[] pcm = new byte[count * 2];
                double squares = 0;
                for (int i = 0; i < count; i++) {
                    pcm[i * 2] = (byte) samples[i];
                    pcm[i * 2 + 1] = (byte) (samples[i] >> 8);
                    double normalized = samples[i] / 32768.0;
                    squares += normalized * normalized;
                }
                total += count;
                sumSquares += squares;
                chunks++;
                if (!request.send(LabConnection.object("type", "audio", "id", command.opt("id"),
                        "data", Base64.encodeToString(pcm, Base64.NO_WRAP), "frames", count,
                        "sampleRate", 48000, "channels", 1, "encoding", "pcm16le",
                        "sequence", chunks, "rms", Math.sqrt(squares / count)))) {
                    stopReason = "network_unavailable";
                    break;
                }
            }
        } catch (Exception error) { failure = error; }
        finally {
            try { source.stop(); } catch (Exception ignored) { }
            source.release();
            JSONObject result = LabConnection.object("frames", total, "samples", total, "chunks", chunks,
                    "rms", total == 0 ? 0 : Math.sqrt(sumSquares / total), "sampleRate", 48000,
                    "channels", 1, "encoding", "pcm16le", "reason", stopReason,
                    "elapsedMs", SystemClock.elapsedRealtime() - start);
            if (failure != null) {
                try { result.put("ok", false).put("error", failure.toString()); } catch (Exception ignored) { }
            }
            request.event("audioStopped", "id", command.opt("id"), "result", result);
            request.reply(result);
            synchronized (this) { record = null; activeRequest = null; worker = null; }
        }
    }

    void onNetworkLost(ConnectionOutput output) {
        LabConnection.Request request = activeRequest;
        if (request != null && request.belongsTo(output)) stop("network_lost");
    }

    public void stop(String reason) {
        stopping = true;
        stopReason = reason;
        AudioRecord active = record;
        if (active != null) try { active.stop(); } catch (IllegalStateException ignored) { }
        Thread activeWorker = worker;
        if (activeWorker != null && activeWorker != Thread.currentThread()) {
            try { activeWorker.join(2000); } catch (InterruptedException interrupted) { Thread.currentThread().interrupt(); }
            LabConnection.Request request = activeRequest;
            if (activeWorker.isAlive() && request != null) request.event("audioStopPending", "reason", reason);
        }
    }
}
