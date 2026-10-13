package dev.anyremote.research.fixture;

import android.app.Activity;
import android.content.Intent;
import android.media.AudioAttributes;
import android.media.AudioFormat;
import android.media.AudioManager;
import android.media.AudioTrack;
import android.os.Bundle;
import android.widget.Button;
import android.widget.LinearLayout;
import android.widget.ScrollView;
import android.widget.TextView;
import java.util.UUID;

/** Stable, distinguishable PCM sources for capture-policy and per-UID audio experiments. */
public final class AudioActivity extends Activity {
    private static final int SAMPLE_RATE = 48000;
    private final String instance = UUID.randomUUID().toString();
    private AudioTrack track;
    private int policy = AudioAttributes.ALLOW_CAPTURE_BY_ALL;
    private int usage = AudioAttributes.USAGE_MEDIA;
    private TextView status;

    private int frequency() { return getPackageName().endsWith("alpha") ? 440 : 880; }

    private void event(String name, Object... fields) {
        EventLog.write(this, instance, name, fields);
    }

    @Override public void onCreate(Bundle state) {
        super.onCreate(state);
        ScrollView scroll = new ScrollView(this);
        LinearLayout content = new LinearLayout(this);
        content.setOrientation(LinearLayout.VERTICAL);
        content.setPadding(24, 64, 24, 32);
        content.setBackgroundColor(getPackageName().endsWith("alpha") ? 0xffbbdefb : 0xffc8e6c9);
        scroll.addView(content);
        status = new TextView(this);
        status.setTextSize(20);
        content.addView(status);
        button(content, "Tone ON", () -> startTone("button"));
        button(content, "Tone OFF", () -> stopTone("button"));
        button(content, "Policy ALL", () -> setPolicy(AudioAttributes.ALLOW_CAPTURE_BY_ALL));
        button(content, "Policy SYSTEM", () -> setPolicy(AudioAttributes.ALLOW_CAPTURE_BY_SYSTEM));
        button(content, "Policy NONE", () -> setPolicy(AudioAttributes.ALLOW_CAPTURE_BY_NONE));
        button(content, "Usage MEDIA", () -> setUsage(AudioAttributes.USAGE_MEDIA));
        button(content, "Usage VOICE_COMMUNICATION", () -> setUsage(AudioAttributes.USAGE_VOICE_COMMUNICATION));
        button(content, "Log audio status", this::reportStatus);
        setContentView(scroll);
        event("audioCreate", "restored", state != null);
        if (state == null) command(getIntent());
        else {
            policy = state.getInt("policy", AudioAttributes.ALLOW_CAPTURE_BY_ALL);
            usage = state.getInt("usage", AudioAttributes.USAGE_MEDIA);
            if (state.getBoolean("playing")) startTone("activityRecreated");
        }
        refreshStatus();
    }

    @Override public void onNewIntent(Intent intent) {
        super.onNewIntent(intent);
        setIntent(intent);
        command(intent);
    }

    private void button(LinearLayout content, String label, Runnable action) {
        Button button = new Button(this);
        button.setText(label);
        button.setAllCaps(false);
        button.setOnClickListener(view -> action.run());
        content.addView(button);
    }

    private static int parsePolicy(String value) {
        if (value.equals("all")) return AudioAttributes.ALLOW_CAPTURE_BY_ALL;
        if (value.equals("system")) return AudioAttributes.ALLOW_CAPTURE_BY_SYSTEM;
        if (value.equals("none")) return AudioAttributes.ALLOW_CAPTURE_BY_NONE;
        throw new IllegalArgumentException("policy must be all, system, or none");
    }

    private static int parseUsage(String value) {
        if (value.equals("media")) return AudioAttributes.USAGE_MEDIA;
        if (value.equals("voice-communication")) return AudioAttributes.USAGE_VOICE_COMMUNICATION;
        throw new IllegalArgumentException("usage must be media or voice-communication");
    }

    private void command(Intent intent) {
        String command = intent.getStringExtra("command");
        if (command == null) return;
        event("audioCommand", "command", command);
        try {
            int requestedPolicy = intent.hasExtra("policy") ? parsePolicy(intent.getStringExtra("policy")) : policy;
            int requestedUsage = intent.hasExtra("usage") ? parseUsage(intent.getStringExtra("usage")) : usage;
            if (command.equals("tone-on")) {
                policy = requestedPolicy;
                usage = requestedUsage;
                startTone("command");
            } else if (command.equals("tone-off")) stopTone("command");
            else if (command.equals("capture-policy")) {
                boolean playing = track != null;
                policy = requestedPolicy;
                usage = requestedUsage;
                if (playing) startTone("policyOrUsageChanged");
                reportStatus();
            } else if (command.equals("status")) reportStatus();
            else throw new IllegalArgumentException("Unknown audio command: " + command);
        } catch (RuntimeException error) {
            event("audioCommandError", "command", command, "error", error.toString());
        }
        refreshStatus();
    }

    private void setPolicy(int value) {
        policy = value;
        if (track != null) startTone("policyChanged");
        else reportStatus();
    }

    private void setUsage(int value) {
        usage = value;
        if (track != null) startTone("usageChanged");
        else reportStatus();
    }

    private void startTone(String reason) {
        stopTone("replace");
        AudioAttributes attributes = new AudioAttributes.Builder().setUsage(usage)
                .setContentType(usage == AudioAttributes.USAGE_MEDIA
                        ? AudioAttributes.CONTENT_TYPE_MUSIC : AudioAttributes.CONTENT_TYPE_SPEECH)
                .setAllowedCapturePolicy(policy).build();
        // Exactly one second gives integer 440/880 cycles, so the loop boundary is continuous.
        short[] pcm = new short[SAMPLE_RATE];
        for (int i = 0; i < pcm.length; i++) {
            pcm[i] = (short) Math.round(8191.0 * Math.sin(2.0 * Math.PI * frequency() * i / SAMPLE_RATE));
        }
        AudioTrack next = new AudioTrack.Builder().setAudioAttributes(attributes)
                .setAudioFormat(new AudioFormat.Builder().setSampleRate(SAMPLE_RATE)
                        .setEncoding(AudioFormat.ENCODING_PCM_16BIT).setChannelMask(AudioFormat.CHANNEL_OUT_MONO).build())
                .setTransferMode(AudioTrack.MODE_STATIC).setBufferSizeInBytes(pcm.length * 2).build();
        try {
            int written = next.write(pcm, 0, pcm.length);
            if (written != pcm.length) throw new IllegalStateException("PCM write returned " + written);
            int loopResult = next.setLoopPoints(0, pcm.length, -1);
            if (loopResult != AudioTrack.SUCCESS) throw new IllegalStateException("setLoopPoints returned " + loopResult);
            next.play();
            track = next;
            event("toneStarted", "reason", reason, "frequencyHz", frequency(), "sampleRate", SAMPLE_RATE,
                    "channels", 1, "peakAmplitude", 8191, "policy", policy, "usage", usage,
                    "audioSessionId", track.getAudioSessionId(), "playState", track.getPlayState(),
                    "applicationPolicy", getSystemService(AudioManager.class).getAllowedCapturePolicy());
        } catch (RuntimeException error) {
            next.release();
            event("toneError", "reason", reason, "error", error.toString());
            throw error;
        }
        refreshStatus();
    }

    private void stopTone(String reason) {
        if (track != null) {
            AudioTrack previous = track;
            track = null;
            int head = previous.getPlaybackHeadPosition();
            previous.release();
            event("toneStopped", "reason", reason, "playbackHeadFrames", Integer.toUnsignedLong(head));
        }
        refreshStatus();
    }

    private void reportStatus() {
        AudioManager manager = getSystemService(AudioManager.class);
        event("audioStatus", "playing", track != null, "frequencyHz", frequency(), "policy", policy,
                "usage", usage, "applicationPolicy", manager.getAllowedCapturePolicy(),
                "playbackHeadFrames", track == null ? 0 : Integer.toUnsignedLong(track.getPlaybackHeadPosition()),
                "musicVolume", manager.getStreamVolume(AudioManager.STREAM_MUSIC),
                "voiceVolume", manager.getStreamVolume(AudioManager.STREAM_VOICE_CALL));
        refreshStatus();
    }

    private void refreshStatus() {
        if (status != null) status.setText(getPackageName() + "\n" + frequency() + " Hz / 48 kHz mono"
                + "\nplaying=" + (track != null) + "\npolicy=" + policy + " usage=" + usage);
    }

    @Override public void onSaveInstanceState(Bundle state) {
        state.putInt("policy", policy);
        state.putInt("usage", usage);
        state.putBoolean("playing", track != null);
        super.onSaveInstanceState(state);
    }

    @Override public void onPause() {
        event("audioPause", "playing", track != null);
        super.onPause();
    }

    @Override public void onStop() {
        event("audioStop", "playing", track != null);
        super.onStop();
    }

    @Override public void onDestroy() {
        stopTone("activityDestroyed");
        event("audioDestroy", "changingConfigurations", isChangingConfigurations());
        super.onDestroy();
    }
}
