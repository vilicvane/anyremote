package dev.anyremote.research.virtualdevice;

import android.app.Activity;
import android.app.ActivityOptions;
import android.app.PendingIntent;
import android.app.role.RoleManager;
import android.content.ComponentName;
import android.content.Intent;
import android.content.pm.PermissionInfo;
import android.graphics.Bitmap;
import android.graphics.PixelFormat;
import android.hardware.display.VirtualDisplay;
import android.media.Image;
import android.media.ImageReader;
import android.os.Binder;
import android.os.Bundle;
import android.os.Handler;
import android.os.Process;
import android.os.SystemClock;
import android.view.Surface;
import android.widget.Button;
import android.widget.LinearLayout;
import android.widget.ScrollView;
import android.widget.TextView;
import org.json.JSONObject;
import java.io.File;
import java.io.FileOutputStream;
import java.lang.reflect.InvocationTargetException;
import java.nio.ByteBuffer;
import java.nio.charset.StandardCharsets;
import java.util.Collections;
import java.util.LinkedHashMap;
import java.util.Map;
import java.util.Set;
import java.util.UUID;
import java.util.concurrent.Executor;
import java.util.function.IntConsumer;

/** Android 16 SystemApi experiment. Environment grants are external and always recorded. */
public final class ProbeActivity extends Activity {
    private final String instance = UUID.randomUUID().toString();
    private final Map<String, Screen> screens = new LinkedHashMap<>();
    private Object virtualDevice;
    private LabAudio audio;
    private TextView output;
    private int requestId;

    private static Object call(Object receiver, String method, Class<?>[] types, Object... args) throws Exception {
        try {
            return receiver.getClass().getMethod(method, types).invoke(receiver, args);
        } catch (InvocationTargetException error) {
            Throwable cause = error.getCause();
            if (cause instanceof Exception) throw (Exception) cause;
            throw error;
        }
    }

    private static Object construct(String name, Class<?>[] types, Object... args) throws Exception {
        return Class.forName(name).getConstructor(types).newInstance(args);
    }

    private void event(String name, Object... fields) {
        try {
            JSONObject value = new JSONObject().put("event", name);
            for (int i = 0; i < fields.length; i += 2) value.put((String) fields[i], fields[i + 1]);
            writeEvent(value);
        } catch (Exception error) {
            throw new IllegalStateException("Cannot record evidence", error);
        }
    }

    private synchronized void writeEvent(JSONObject value) {
        try {
            value.put("elapsedRealtimeMs", SystemClock.elapsedRealtime()).put("wallTimeMs", System.currentTimeMillis())
                    .put("uid", Process.myUid()).put("binderCallingUid", Binder.getCallingUid())
                    .put("pid", Process.myPid()).put("instance", instance);
            String line = value.toString();
            try (FileOutputStream file = openFileOutput("events.jsonl", MODE_APPEND)) {
                file.write((line + "\n").getBytes(StandardCharsets.UTF_8));
            }
            android.util.Log.i("AnyRemoteVirtualDevice", line);
            runOnUiThread(() -> output.append(line + "\n"));
        } catch (Exception error) {
            throw new IllegalStateException("Cannot record evidence", error);
        }
    }

    @Override public void onCreate(Bundle state) {
        super.onCreate(state);
        ScrollView scroll = new ScrollView(this);
        LinearLayout content = new LinearLayout(this);
        content.setOrientation(LinearLayout.VERTICAL);
        content.setPadding(16, 64, 16, 32);
        scroll.addView(content);
        output = new TextView(this);
        output.setTextSize(12);
        output.setTextIsSelectable(true);
        Button status = new Button(this);
        status.setText("Record status");
        status.setOnClickListener(view -> command(new Intent().putExtra("command", "status")));
        content.addView(status);
        Button close = new Button(this);
        close.setText("Close all lab resources");
        close.setOnClickListener(view -> command(new Intent().putExtra("command", "close")));
        content.addView(close);
        content.addView(output);
        setContentView(scroll);
        event("activityCreated", "restored", state != null);
        if (state == null) command(getIntent());
    }

    @Override public void onNewIntent(Intent intent) {
        super.onNewIntent(intent);
        setIntent(intent);
        command(intent);
    }

    private void command(Intent intent) {
        String operation = intent.getStringExtra("command");
        if (operation == null) operation = "status";
        final String op = operation;
        event("command", "command", op, "extras", String.valueOf(intent.getExtras()));
        try {
            if (op.equals("status")) status();
            else if (op.equals("create")) create(intent);
            else if (op.equals("close")) closeResources();
            else if (op.equals("inputs")) {
                String slot = intent.getStringExtra("slot");
                if (slot == null) for (Screen screen : screens.values()) createInputs(screen);
                else createInputs(screen(slot));
            } else if (op.equals("launch")) launch(intent);
            else if (op.equals("tap")) {
                Screen screen = screen(intent.getStringExtra("slot"));
                float x = intent.getFloatExtra("x", 100), y = intent.getFloatExtra("y", 100);
                touch(screen, 0, x, y);
                touch(screen, 1, x, y);
            } else if (op.equals("touch")) touch(screen(intent.getStringExtra("slot")), intent.getIntExtra("action", 0),
                    intent.getFloatExtra("x", 100), intent.getFloatExtra("y", 100));
            else if (op.equals("press")) {
                Screen screen = screen(intent.getStringExtra("slot"));
                key(screen, 0, intent.getIntExtra("keycode", 29));
                key(screen, 1, intent.getIntExtra("keycode", 29));
            } else if (op.equals("key")) key(screen(intent.getStringExtra("slot")), intent.getIntExtra("action", 0),
                    intent.getIntExtra("keycode", 29));
            else if (op.equals("snapshot")) {
                String label = intent.getStringExtra("label");
                if (label == null || !label.matches("[a-zA-Z0-9_-]+")) throw new IllegalArgumentException("simple label required");
                for (Screen screen : screens.values()) snapshot(screen, label);
            } else if (op.equals("audio-capture") || op.equals("audio-inject")) {
                if (audio != null) audio.close();
                Screen screen = screen(intent.getStringExtra("slot"));
                audio = LabAudio.open(this, virtualDevice, screen.display, this::writeEvent);
                String label = intent.getStringExtra("label");
                if (label == null) label = op;
                int seconds = intent.getIntExtra("seconds", 8);
                if (op.equals("audio-capture")) audio.startCapture(label, seconds);
                else audio.startInjection(label, seconds, intent.getIntExtra("frequency", 660));
            } else if (op.equals("audio-stop")) { if (audio != null) audio.stop(); }
            else throw new IllegalArgumentException("Unknown command " + op);
            event("commandReturned", "command", op);
        } catch (Exception error) {
            event("commandError", "command", op, "exception", error.getClass().getName(), "error", error.toString(),
                    "stack", android.util.Log.getStackTraceString(error));
        }
    }

    private Screen screen(String name) {
        Screen screen = screens.get(name == null ? "alpha" : name);
        if (screen == null) throw new IllegalStateException("No screen " + name);
        return screen;
    }

    private void status() throws Exception {
        event("identity", "applicationUid", getApplicationInfo().uid, "applicationFlags", getApplicationInfo().flags,
                "sourceDir", getApplicationInfo().sourceDir, "virtualDeviceLive", virtualDevice != null);
        String[] permissions = {"CREATE_VIRTUAL_DEVICE", "ADD_TRUSTED_DISPLAY", "ADD_ALWAYS_UNLOCKED_DISPLAY",
                "REQUEST_COMPANION_PROFILE_APP_STREAMING", "MODIFY_AUDIO_ROUTING", "RECORD_AUDIO"};
        for (String suffix : permissions) {
            String permission = "android.permission." + suffix;
            PermissionInfo info = getPackageManager().getPermissionInfo(permission, 0);
            event("permission", "permission", permission, "protectionLevel", info.protectionLevel,
                    "grantResult", checkSelfPermission(permission));
        }
        RoleManager roleManager = getSystemService(RoleManager.class);
        event("role", "held", roleManager.isRoleHeld("android.app.role.COMPANION_DEVICE_APP_STREAMING"));
        for (Screen screen : screens.values()) event("screenStatus", "slot", screen.name, "displayId", screen.id(),
                "frames", screen.frames, "bitmap", screen.latest != null, "keyboard", screen.keyboard != null,
                "touchscreen", screen.touchscreen != null, "display", screen.display.getDisplay().toString());
    }

    private void create(Intent intent) throws Exception {
        if (virtualDevice != null) throw new IllegalStateException("Close existing device first");
        status();
        int association = intent.getIntExtra("association", -1);
        if (association < 0) throw new IllegalArgumentException("association ID required");
        Class<?> paramsType = Class.forName("android.companion.virtual.VirtualDeviceParams");
        Object builder = construct("android.companion.virtual.VirtualDeviceParams$Builder", new Class<?>[]{});
        call(builder, "setName", new Class<?>[]{String.class}, "AnyRemote privileged lab");
        call(builder, "setUsersWithMatchingAccounts", new Class<?>[]{Set.class}, Collections.singleton(Process.myUserHandle()));
        call(builder, "setDevicePolicy", new Class<?>[]{int.class, int.class}, 1, 1); // AUDIO / CUSTOM
        int lockState = intent.getIntExtra("lockState", 0);
        call(builder, "setLockState", new Class<?>[]{int.class}, lockState);
        Object params = call(builder, "build", new Class<?>[]{});
        Object manager = getSystemService(Class.forName("android.companion.virtual.VirtualDeviceManager"));
        virtualDevice = call(manager, "createVirtualDevice", new Class<?>[]{int.class, paramsType}, association, params);
        event("virtualDeviceCreated", "association", association, "deviceId", call(virtualDevice, "getDeviceId", new Class<?>[]{}),
                "lockState", lockState, "audioPolicy", 1);
        try {
            int flags = intent.getIntExtra("flags", 17419); // PUBLIC | PRESENTATION | OWN_CONTENT_ONLY | TRUSTED | OWN_FOCUS
            int width = intent.getIntExtra("width", 800), height = intent.getIntExtra("height", 600);
            createScreen("alpha", width, height, flags);
            createScreen("beta", width, height, flags);
        } catch (Exception error) {
            event("createRollback", "error", error.toString());
            closeResources();
            throw error;
        }
    }

    private void createScreen(String name, int width, int height, int flags) throws Exception {
        Screen screen = new Screen(name, width, height);
        screen.reader = ImageReader.newInstance(width, height, PixelFormat.RGBA_8888, 2);
        screens.put(name, screen);
        screen.reader.setOnImageAvailableListener(reader -> {
            try (Image image = reader.acquireLatestImage()) {
                if (image == null) return;
                Image.Plane plane = image.getPlanes()[0];
                int stride = plane.getRowStride(), pixelStride = plane.getPixelStride();
                ByteBuffer source = plane.getBuffer();
                Bitmap bitmap = Bitmap.createBitmap(width, height, Bitmap.Config.ARGB_8888);
                ByteBuffer compact = ByteBuffer.allocate(width * height * 4);
                byte[] row = new byte[width * 4];
                if (pixelStride != 4) throw new IllegalStateException("RGBA pixelStride=" + pixelStride);
                for (int y = 0; y < height; y++) {
                    source.position(y * stride);
                    source.get(row);
                    compact.put(row);
                }
                compact.flip();
                bitmap.copyPixelsFromBuffer(compact);
                if (screen.latest != null) screen.latest.recycle();
                screen.latest = bitmap;
                screen.frames++;
                screen.lastFrameMs = SystemClock.elapsedRealtime();
                if (screen.frames == 1) event("firstFrame", "slot", name, "displayId", screen.id(), "width", width, "height", height);
            } catch (Exception error) { event("frameError", "slot", name, "error", error.toString()); }
        }, new Handler(getMainLooper()));
        screen.display = (VirtualDisplay) call(virtualDevice, "createVirtualDisplay",
                new Class<?>[]{int.class, int.class, int.class, Surface.class, int.class, Executor.class, VirtualDisplay.Callback.class},
                width, height, 160, screen.reader.getSurface(), flags, getMainExecutor(), new VirtualDisplay.Callback() {
                    @Override public void onPaused() { event("displayPaused", "slot", name); }
                    @Override public void onResumed() { event("displayResumed", "slot", name); }
                    @Override public void onStopped() { event("displayStopped", "slot", name); }
                });
        if (screen.display == null) throw new IllegalStateException("createVirtualDisplay returned null");
        event("displayCreated", "slot", name, "displayId", screen.id(), "requestedFlags", flags,
                "actualFlags", screen.display.getDisplay().getFlags(), "display", screen.display.getDisplay().toString());
    }

    private void createInputs(Screen screen) throws Exception {
        if (screen.touchscreen == null) {
            Object builder = construct("android.hardware.input.VirtualTouchscreenConfig$Builder",
                    new Class<?>[]{int.class, int.class}, screen.width, screen.height);
            configureInput(builder, screen, "touch");
            Object config = call(builder, "build", new Class<?>[]{});
            screen.touchscreen = call(virtualDevice, "createVirtualTouchscreen",
                    new Class<?>[]{Class.forName("android.hardware.input.VirtualTouchscreenConfig")}, config);
            event("touchscreenCreated", "slot", screen.name, "displayId", screen.id(),
                    "inputDeviceId", call(screen.touchscreen, "getInputDeviceId", new Class<?>[]{}));
        }
        if (screen.keyboard == null) {
            Object builder = construct("android.hardware.input.VirtualKeyboardConfig$Builder", new Class<?>[]{});
            configureInput(builder, screen, "keyboard");
            call(builder, "setLanguageTag", new Class<?>[]{String.class}, "en-US");
            call(builder, "setLayoutType", new Class<?>[]{String.class}, "qwerty");
            Object config = call(builder, "build", new Class<?>[]{});
            screen.keyboard = call(virtualDevice, "createVirtualKeyboard",
                    new Class<?>[]{Class.forName("android.hardware.input.VirtualKeyboardConfig")}, config);
            event("keyboardCreated", "slot", screen.name, "displayId", screen.id(),
                    "inputDeviceId", call(screen.keyboard, "getInputDeviceId", new Class<?>[]{}));
        }
    }

    private void configureInput(Object builder, Screen screen, String suffix) throws Exception {
        call(builder, "setInputDeviceName", new Class<?>[]{String.class}, "AnyRemote " + screen.name + " " + suffix);
        call(builder, "setAssociatedDisplayId", new Class<?>[]{int.class}, screen.id());
        call(builder, "setVendorId", new Class<?>[]{int.class}, 0);
        call(builder, "setProductId", new Class<?>[]{int.class}, 0);
    }

    private void launch(Intent command) throws Exception {
        Screen screen = screen(command.getStringExtra("slot"));
        String pkg = command.getStringExtra("package");
        if (pkg == null) pkg = "dev.anyremote.research." + screen.name;
        String activity = command.getStringExtra("activity");
        if (activity == null) activity = "dev.anyremote.research.fixture.MainActivity";
        Intent intent = new Intent().setComponent(new ComponentName(pkg, activity)).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK);
        String targetCommand = command.getStringExtra("targetCommand");
        if (targetCommand != null) intent.putExtra("command", targetCommand);
        for (String key : new String[]{"policy", "usage", "label"}) if (command.hasExtra(key)) intent.putExtra(key, command.getStringExtra(key));
        if (command.hasExtra("seconds")) intent.putExtra("seconds", command.getIntExtra("seconds", 8));
        String mode = command.getStringExtra("mode");
        if ("options".equals(mode)) {
            startActivity(intent, ActivityOptions.makeBasic().setLaunchDisplayId(screen.id()).toBundle());
            event("activityLaunchReturned", "slot", screen.name, "target", intent.getComponent().flattenToString(), "mode", mode);
        } else {
            PendingIntent pending = PendingIntent.getActivity(this, ++requestId, intent, PendingIntent.FLAG_IMMUTABLE | PendingIntent.FLAG_CANCEL_CURRENT);
            call(virtualDevice, "launchPendingIntent", new Class<?>[]{int.class, PendingIntent.class, Executor.class, IntConsumer.class},
                    screen.id(), pending, getMainExecutor(), (IntConsumer) result -> {
                        event("pendingIntentResult", "slot", screen.name, "displayId", screen.id(), "result", result,
                                "target", intent.getComponent().flattenToString());
                        pending.cancel();
                    });
        }
    }

    private void touch(Screen screen, int action, float x, float y) throws Exception {
        if (screen.touchscreen == null) throw new IllegalStateException("Create inputs first");
        Object builder = construct("android.hardware.input.VirtualTouchEvent$Builder", new Class<?>[]{});
        call(builder, "setAction", new Class<?>[]{int.class}, action);
        call(builder, "setPointerId", new Class<?>[]{int.class}, 0);
        // SDK 36 VirtualTouchEvent requires CANCEL (3) paired with PALM (5), never FINGER (1).
        // The uinput path expresses cancellation by changing the pointer to a rejected palm.
        int toolType = action == 3 ? 5 : 1;
        call(builder, "setToolType", new Class<?>[]{int.class}, toolType);
        call(builder, "setX", new Class<?>[]{float.class}, x);
        call(builder, "setY", new Class<?>[]{float.class}, y);
        call(builder, "setPressure", new Class<?>[]{float.class}, action == 1 ? 0f : 1f);
        call(screen.touchscreen, "sendTouchEvent", new Class<?>[]{Class.forName("android.hardware.input.VirtualTouchEvent")},
                call(builder, "build", new Class<?>[]{}));
        event("touchCallReturned", "slot", screen.name, "displayId", screen.id(), "action", action,
                "toolType", toolType, "pointerId", 0, "x", x, "y", y);
    }

    private void key(Screen screen, int action, int keycode) throws Exception {
        if (screen.keyboard == null) throw new IllegalStateException("Create inputs first");
        Object builder = construct("android.hardware.input.VirtualKeyEvent$Builder", new Class<?>[]{});
        call(builder, "setAction", new Class<?>[]{int.class}, action);
        call(builder, "setKeyCode", new Class<?>[]{int.class}, keycode);
        call(screen.keyboard, "sendKeyEvent", new Class<?>[]{Class.forName("android.hardware.input.VirtualKeyEvent")},
                call(builder, "build", new Class<?>[]{}));
        event("keyCallReturned", "slot", screen.name, "displayId", screen.id(), "action", action, "keycode", keycode);
    }

    private void snapshot(Screen screen, String label) throws Exception {
        if (screen.latest == null) throw new IllegalStateException("No frame for " + screen.name);
        String name = label + "-" + screen.name + ".png";
        File file = new File(getFilesDir(), name);
        if (file.exists()) throw new IllegalArgumentException("Snapshot already exists: " + name);
        try (FileOutputStream out = new FileOutputStream(file)) {
            if (!screen.latest.compress(Bitmap.CompressFormat.PNG, 100, out)) throw new IllegalStateException("PNG encoding failed");
        }
        event("snapshot", "slot", screen.name, "displayId", screen.id(), "file", name,
                "frames", screen.frames, "lastFrameElapsedRealtimeMs", screen.lastFrameMs);
    }

    private void closeResources() throws Exception {
        if (audio != null) { audio.close(); audio = null; }
        Exception failure = null;
        for (Screen screen : screens.values()) {
            for (Object input : new Object[]{screen.keyboard, screen.touchscreen}) {
                if (input == null) continue;
                try { call(input, "close", new Class<?>[]{}); }
                catch (Exception error) { event("inputCloseError", "slot", screen.name, "error", error.toString()); failure = error; }
            }
            if (screen.display != null) {
                int displayId = screen.id();
                screen.display.release();
                event("displayReleased", "slot", screen.name, "displayId", displayId);
            }
            if (screen.reader != null) { screen.reader.setOnImageAvailableListener(null, null); screen.reader.close(); }
            if (screen.latest != null) screen.latest.recycle();
        }
        screens.clear();
        if (virtualDevice != null) {
            call(virtualDevice, "close", new Class<?>[]{});
            virtualDevice = null;
            event("virtualDeviceClosed");
        }
        if (failure != null) throw failure;
    }

    @Override public void onDestroy() {
        try { closeResources(); }
        catch (Exception error) { event("destroyCleanupError", "error", error.toString()); }
        event("activityDestroyed", "changingConfigurations", isChangingConfigurations());
        super.onDestroy();
    }

    private static final class Screen {
        final String name;
        final int width, height;
        ImageReader reader;
        VirtualDisplay display;
        Object keyboard, touchscreen;
        Bitmap latest;
        long frames, lastFrameMs;
        Screen(String name, int width, int height) { this.name = name; this.width = width; this.height = height; }
        int id() { return display == null ? -1 : display.getDisplay().getDisplayId(); }
    }
}
