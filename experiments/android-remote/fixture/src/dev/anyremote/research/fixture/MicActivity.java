package dev.anyremote.research.fixture;

import android.Manifest;
import android.app.Activity;
import android.content.Intent;
import android.content.pm.PackageManager;
import android.media.AudioFormat;
import android.media.AudioRecord;
import android.media.MediaRecorder;
import android.os.Bundle;
import android.os.SystemClock;
import android.widget.Button;
import android.widget.LinearLayout;
import android.widget.TextView;
import java.io.File;
import java.io.FileOutputStream;
import java.util.UUID;

/** Records bounded synthetic virtual-microphone evidence, never starts without RECORD_AUDIO. */
public final class MicActivity extends Activity {
    private static final int RATE = 48000;
    private final String instance = UUID.randomUUID().toString();
    private volatile boolean cancelled;
    private volatile Thread worker;
    private TextView status;

    @Override public void onCreate(Bundle saved) {
        super.onCreate(saved);
        LinearLayout layout = new LinearLayout(this);
        layout.setOrientation(LinearLayout.VERTICAL);
        layout.setPadding(24, 64, 24, 24);
        status = new TextView(this);
        status.setTextSize(20);
        layout.addView(status);
        Button stop = new Button(this);
        stop.setText("Stop microphone research capture");
        stop.setOnClickListener(view -> stopRecording());
        layout.addView(stop);
        setContentView(layout);
        report("micCreate", "restored", saved != null);
        command(getIntent());
    }

    @Override public void onNewIntent(Intent intent) {
        super.onNewIntent(intent);
        setIntent(intent);
        command(intent);
    }

    private void command(Intent intent) {
        String command = intent.getStringExtra("command");
        try {
            if ("mic-start".equals(command)) startRecording(intent);
            else if ("mic-stop".equals(command)) stopRecording();
            else if ("request-permission".equals(command)) {
                report("micPermissionRequested", "deviceId", getDeviceId(),
                        "before", checkSelfPermission(Manifest.permission.RECORD_AUDIO));
                requestPermissions(new String[] { Manifest.permission.RECORD_AUDIO }, 731);
            }
            else if (command == null || "status".equals(command))
                report("micStatus", "active", worker != null, "deviceId", getDeviceId(),
                        "recordPermission", checkSelfPermission(Manifest.permission.RECORD_AUDIO));
            else throw new IllegalArgumentException("Unknown microphone command: " + command);
        } catch (Exception error) { report("micError", "error", error.toString()); }
    }

    @Override public void onRequestPermissionsResult(int requestCode, String[] permissions, int[] grantResults) {
        super.onRequestPermissionsResult(requestCode, permissions, grantResults);
        org.json.JSONArray names = new org.json.JSONArray();
        org.json.JSONArray results = new org.json.JSONArray();
        for (String permission : permissions) names.put(permission);
        for (int result : grantResults) results.put(result);
        report("micPermissionResult", "requestCode", requestCode, "permissions", names,
                "grantResults", results, "deviceId", getDeviceId(),
                "recordPermission", checkSelfPermission(Manifest.permission.RECORD_AUDIO));
        // The grant is evidence only. A separate explicit mic-start command starts recording.
    }

    private void startRecording(Intent intent) {
        if (worker != null) throw new IllegalStateException("Microphone job still active");
        if (checkSelfPermission(Manifest.permission.RECORD_AUDIO) != PackageManager.PERMISSION_GRANTED)
            throw new SecurityException("RECORD_AUDIO has not been granted");
        String label = intent.getStringExtra("label");
        if (label == null) label = "mic";
        if (!label.matches("[A-Za-z0-9_-]{1,64}")) throw new IllegalArgumentException("Invalid label");
        int seconds = intent.getIntExtra("seconds", 8);
        if (seconds < 1 || seconds > 20) throw new IllegalArgumentException("seconds must be 1..20");
        int source = intent.getIntExtra("source", MediaRecorder.AudioSource.MIC);
        File file = new File(getFilesDir(), "mic-" + label + ".pcm");
        if (file.exists()) throw new IllegalArgumentException("Evidence label already exists");
        cancelled = false;
        worker = new Thread(() -> record(file, seconds, source), "fixture-microphone");
        worker.start();
    }

    private void record(File file, int seconds, int source) {
        AudioRecord recorder = null;
        long frames = 0;
        double squareSum = 0;
        int peak = 0;
        String error = null;
        long started = SystemClock.elapsedRealtime();
        try {
            recorder = new AudioRecord.Builder().setContext(this).setAudioSource(source)
                    .setAudioFormat(new AudioFormat.Builder().setSampleRate(RATE)
                            .setEncoding(AudioFormat.ENCODING_PCM_16BIT).setChannelMask(AudioFormat.CHANNEL_IN_MONO).build())
                    .setBufferSizeInBytes(Math.max(19200, AudioRecord.getMinBufferSize(RATE,
                            AudioFormat.CHANNEL_IN_MONO, AudioFormat.ENCODING_PCM_16BIT))).build();
            recorder.startRecording();
            started = SystemClock.elapsedRealtime();
            report("micStarted", "file", file.getName(), "source", source, "sampleRate", RATE,
                    "channels", 1, "encoding", "pcm16le", "audioSessionId", recorder.getAudioSessionId(),
                    "recordingState", recorder.getRecordingState(), "deviceId", getDeviceId(),
                    "configuration", String.valueOf(recorder.getActiveRecordingConfiguration()));
            short[] samples = new short[960];
            byte[] bytes = new byte[1920];
            long maxFrames = seconds * (long) RATE;
            try (FileOutputStream output = new FileOutputStream(file)) {
                while (!cancelled && frames < maxFrames && SystemClock.elapsedRealtime() - started < seconds * 1000L) {
                    int count = recorder.read(samples, 0, (int) Math.min(samples.length, maxFrames - frames), AudioRecord.READ_NON_BLOCKING);
                    if (count < 0) throw new IllegalStateException("AudioRecord.read returned " + count);
                    if (count == 0) { Thread.sleep(10); continue; }
                    for (int i = 0; i < count; i++) {
                        int value = samples[i];
                        bytes[i * 2] = (byte) value;
                        bytes[i * 2 + 1] = (byte) (value >> 8);
                        squareSum += (double) value * value;
                        peak = Math.max(peak, Math.abs(value));
                    }
                    output.write(bytes, 0, count * 2);
                    frames += count;
                }
            }
        } catch (InterruptedException caught) {
            if (!cancelled) error = caught.toString();
        } catch (Exception caught) { error = caught.toString(); }
        finally {
            if (recorder != null) recorder.release();
            report("micCompleted", "file", file.getName(), "frames", frames, "bytes", frames * 2,
                    "rms", frames == 0 ? 0 : Math.sqrt(squareSum / frames) / 32768.0, "peak", peak,
                    "cancelled", cancelled, "durationMs", SystemClock.elapsedRealtime() - started,
                    "error", error == null ? org.json.JSONObject.NULL : error);
            worker = null;
        }
    }

    private void stopRecording() {
        cancelled = true;
        Thread active = worker;
        if (active != null) active.interrupt();
    }

    private void report(String event, Object... fields) {
        EventLog.write(this, instance, event, fields);
        runOnUiThread(() -> status.setText(getPackageName() + "\n" + event + "\nactive=" + (worker != null)));
    }

    @Override public void onDestroy() {
        stopRecording();
        report("micDestroy", "changingConfigurations", isChangingConfigurations());
        super.onDestroy();
    }
}
