package dev.anyremote.research.remote;

import android.app.Activity;
import android.app.Notification;
import android.app.NotificationChannel;
import android.app.NotificationManager;
import android.app.PendingIntent;
import android.app.Service;
import android.content.ComponentName;
import android.content.Context;
import android.content.Intent;
import android.content.pm.ServiceInfo;
import android.graphics.Bitmap;
import android.graphics.PixelFormat;
import android.hardware.display.DisplayManager;
import android.hardware.display.VirtualDisplay;
import android.media.Image;
import android.media.ImageReader;
import android.media.projection.MediaProjection;
import android.media.projection.MediaProjectionManager;
import android.os.Handler;
import android.os.HandlerThread;
import android.os.IBinder;
import android.util.Base64;
import android.view.WindowManager;
import java.io.ByteArrayOutputStream;
import java.nio.ByteBuffer;
import java.util.concurrent.atomic.AtomicBoolean;
import org.json.JSONObject;

public final class ProjectionService extends Service {
    private static ProjectionService current;
    private LabConnection connection;
    private MediaProjection projection;
    private Intent consent;
    private int resultCode;
    private VirtualDisplay display;
    private ImageReader reader;
    private HandlerThread imageThread;
    private Handler imageHandler;
    private final Object frameLock = new Object();
    private Bitmap latestFrame;
    private long latestTimestampNs;
    private long frames;
    private int width;
    private int height;
    private int density;
    private String mode;
    private AudioCapture audio;
    private final AtomicBoolean capturing = new AtomicBoolean();
    private volatile boolean stopping;

    public static boolean isActive() { return current != null && current.projection != null; }

    static void onNetworkLost(ConnectionOutput output) {
        if (current != null && current.audio != null) current.audio.onNetworkLost(output);
    }

    @Override public void onCreate() {
        super.onCreate();
        current = this;
        connection = LabConnection.get(this);
        imageThread = new HandlerThread("projection-images");
        imageThread.start();
        imageHandler = new Handler(imageThread.getLooper());
        NotificationManager notifications = getSystemService(NotificationManager.class);
        notifications.createNotificationChannel(new NotificationChannel("research-projection",
                "Research projection", NotificationManager.IMPORTANCE_LOW));
    }

    @Override public int onStartCommand(Intent intent, int flags, int startId) {
        if (intent == null) { stopSelf(); return START_NOT_STICKY; }
        if (projection != null) {
            connection.event("projectionStartRejected", "reason", "Already active");
            return START_NOT_STICKY;
        }
        try {
            PendingIntent open = PendingIntent.getActivity(this, 0, new Intent(this, MainActivity.class),
                    PendingIntent.FLAG_UPDATE_CURRENT | PendingIntent.FLAG_IMMUTABLE);
            Notification notification = new Notification.Builder(this, "research-projection")
                    .setSmallIcon(android.R.drawable.ic_menu_camera).setContentTitle("AnyRemote 研究投屏")
                    .setContentText("普通权限投屏正在运行；打开 APP 可停止")
                    .setContentIntent(open).setOngoing(true).build();
            startForeground(1, notification, ServiceInfo.FOREGROUND_SERVICE_TYPE_MEDIA_PROJECTION);
            resultCode = intent.getIntExtra("resultCode", Activity.RESULT_CANCELED);
            consent = intent.getParcelableExtra("consent", Intent.class);
            mode = intent.getStringExtra("mode");
            projection = getSystemService(MediaProjectionManager.class).getMediaProjection(resultCode, consent);
            projection.registerCallback(new MediaProjection.Callback() {
                @Override public void onStop() {
                    connection.event("projectionOnStop", "mode", mode);
                    stopProjection("system_onStop");
                }
                @Override public void onCapturedContentResize(int newWidth, int newHeight) {
                    connection.event("projectionResize", "width", newWidth, "height", newHeight);
                    resize(newWidth, newHeight);
                }
                @Override public void onCapturedContentVisibilityChanged(boolean visible) {
                    connection.event("projectionVisibility", "visible", visible);
                }
            }, new Handler(getMainLooper()));
            android.graphics.Rect bounds = getSystemService(WindowManager.class).getMaximumWindowMetrics().getBounds();
            width = bounds.width();
            height = bounds.height();
            density = getResources().getDisplayMetrics().densityDpi;
            synchronized (frameLock) { reader = newReader(width, height); }
            display = projection.createVirtualDisplay("AnyRemote ordinary projection", width, height, density,
                    DisplayManager.VIRTUAL_DISPLAY_FLAG_AUTO_MIRROR, reader.getSurface(), null, null);
            audio = new AudioCapture(this);
            connection.event("projectionStarted", "mode", mode, "width", width, "height", height,
                    "displayId", display.getDisplay().getDisplayId());
        } catch (Exception error) {
            connection.event("projectionStartError", "error", error.toString());
            stopProjection("start_failed");
        }
        return START_NOT_STICKY;
    }

    private ImageReader newReader(int imageWidth, int imageHeight) {
        ImageReader next = ImageReader.newInstance(imageWidth, imageHeight, PixelFormat.RGBA_8888, 2);
        next.setOnImageAvailableListener(source -> {
            synchronized (frameLock) {
                if (source != reader || stopping) return;
            }
            try (Image image = source.acquireLatestImage()) {
                if (image == null) return;
                Image.Plane plane = image.getPlanes()[0];
                ByteBuffer pixels = plane.getBuffer();
                int paddedWidth = plane.getRowStride() / plane.getPixelStride();
                Bitmap padded = Bitmap.createBitmap(paddedWidth, image.getHeight(), Bitmap.Config.ARGB_8888);
                padded.copyPixelsFromBuffer(pixels);
                Bitmap cropped = Bitmap.createBitmap(padded, 0, 0, image.getWidth(), image.getHeight());
                if (cropped != padded) padded.recycle();
                synchronized (frameLock) {
                    if (source != reader || stopping) { cropped.recycle(); return; }
                    if (latestFrame != null) latestFrame.recycle();
                    latestFrame = cropped;
                    latestTimestampNs = image.getTimestamp();
                    frames++;
                }
            } catch (Exception error) {
                if (!stopping) connection.event("projectionFrameError", "error", error.toString());
            }
        }, imageHandler);
        return next;
    }

    private void retireReader(ImageReader previous) {
        if (previous == null) return;
        previous.setOnImageAvailableListener(null, null);
        // Image.close and the final plane copy must finish before ImageReader.close invalidates
        // acquired buffers. The callback handler owns both acquisition and reader disposal.
        imageHandler.post(previous::close);
    }

    private void resize(int newWidth, int newHeight) {
        if (display == null || stopping || newWidth <= 0 || newHeight <= 0
                || (newWidth == width && newHeight == height)) return;
        ImageReader previous = reader;
        ImageReader next = newReader(newWidth, newHeight);
        synchronized (frameLock) {
            width = newWidth;
            height = newHeight;
            reader = next;
            if (latestFrame != null) latestFrame.recycle();
            latestFrame = null;
        }
        try {
            display.resize(width, height, density);
            display.setSurface(next.getSurface());
        } catch (Exception error) {
            connection.event("projectionResizeError", "error", error.toString());
            stopProjection("resize_failed");
        } finally {
            retireReader(previous);
        }
    }

    private JSONObject status() {
        synchronized (frameLock) {
            return LabConnection.object("active", projection != null, "mode", mode, "width", width,
                    "height", height, "frames", frames, "frameAvailable", latestFrame != null,
                    "audioActive", audio != null && audio.isActive());
        }
    }

    private void capture(LabConnection.Request request) {
        JSONObject command = request.command;
        if (!capturing.compareAndSet(false, true)) throw new IllegalStateException("Capture already in progress");
        new Thread(() -> {
            try {
                String format = command.optString("format", "png");
                if (!format.equals("png") && !format.equals("jpeg")) throw new IllegalArgumentException("format must be png or jpeg");
                Bitmap frame;
                long timestamp;
                synchronized (frameLock) {
                    if (latestFrame == null) throw new IllegalStateException("No captured frame yet");
                    frame = latestFrame.copy(Bitmap.Config.ARGB_8888, false);
                    timestamp = latestTimestampNs;
                }
                ByteArrayOutputStream data = new ByteArrayOutputStream();
                int frameWidth = frame.getWidth();
                int frameHeight = frame.getHeight();
                try { frame.compress(format.equals("png") ? Bitmap.CompressFormat.PNG : Bitmap.CompressFormat.JPEG,
                        Math.max(1, Math.min(100, command.optInt("quality", 90))), data); }
                finally { frame.recycle(); }
                if (!request.send(LabConnection.object("type", "frame", "id", command.opt("id"),
                        "format", format, "data", Base64.encodeToString(data.toByteArray(), Base64.NO_WRAP),
                        "width", frameWidth, "height", frameHeight, "timestampNs", timestamp))) {
                    request.event("captureUndelivered", "bytes", data.size());
                    return;
                }
                request.reply(LabConnection.object("width", frameWidth, "height", frameHeight,
                        "bytes", data.size(), "format", format, "timestampNs", timestamp));
            } catch (Exception error) { request.fail(error); }
            finally { capturing.set(false); }
        }, "projection-capture").start();
    }

    /** Deliberately exercise the framework's one-consent / one-createVirtualDisplay restrictions. */
    private JSONObject testReuse(LabConnection.Request request) {
        JSONObject command = request.command;
        String kind = command.optString("kind", "create-vd");
        ImageReader temporary = ImageReader.newInstance(64, 64, PixelFormat.RGBA_8888, 2);
        VirtualDisplay extra = null;
        MediaProjection duplicate = null;
        MediaProjection.Callback callback = null;
        String stage = "createVirtualDisplay";
        try {
            MediaProjection target = projection;
            if (kind.equals("token")) {
                stage = "getMediaProjection";
                duplicate = getSystemService(MediaProjectionManager.class).getMediaProjection(resultCode, consent);
                callback = new MediaProjection.Callback() {
                    @Override public void onStop() { request.event("projectionReuseOnStop"); }
                };
                duplicate.registerCallback(callback, new Handler(getMainLooper()));
                target = duplicate;
                stage = "createVirtualDisplay";
            } else if (!kind.equals("create-vd")) throw new IllegalArgumentException("kind must be token or create-vd");
            extra = target.createVirtualDisplay("AnyRemote token reuse probe", 64, 64, density,
                    DisplayManager.VIRTUAL_DISPLAY_FLAG_AUTO_MIRROR, temporary.getSurface(), null, null);
            request.event("projectionReuseUnexpectedlyAllowed", "kind", kind);
            return LabConnection.object("rejected", false, "kind", kind, "stage", stage);
        } catch (Exception error) {
            request.event("projectionReuseRejected", "kind", kind, "stage", stage, "error", error.toString());
            return LabConnection.object("rejected", true, "kind", kind, "stage", stage,
                    "error", error.toString(), "errorClass", error.getClass().getName());
        } finally {
            if (extra != null) extra.release();
            if (duplicate != null && callback != null) duplicate.unregisterCallback(callback);
            temporary.close();
            // A duplicate wraps the same underlying token; stopping it would stop the active session.
        }
    }

    public static void execute(Context context, LabConnection.Request request) {
        JSONObject command = request.command;
        LabConnection connection = LabConnection.get(context);
        String op = command.optString("op");
        try {
            if (op.startsWith("native-ime-")) {
                request.reply(LabInputMethodService.execute(command, request));
            } else if (op.startsWith("a11y-") || op.startsWith("ime-")) {
                request.reply(LabAccessibilityService.execute(command, request));
            } else if (op.equals("status")) {
                request.reply(LabConnection.object("network", connection.status(),
                        "projection", current == null ? LabConnection.object("active", false) : current.status(),
                        "accessibilityConnected", LabAccessibilityService.isConnected(),
                        "inputMethodConnected", LabInputMethodService.isConnected()));
            } else if (op.equals("launch-fixture")) {
                String target = command.optString("package", "dev.anyremote.research.alpha");
                if (!target.equals("dev.anyremote.research.alpha") && !target.equals("dev.anyremote.research.beta"))
                    throw new IllegalArgumentException("Only research fixtures are permitted");
                String activity = command.optString("activity", "dev.anyremote.research.fixture.MainActivity");
                if (!activity.startsWith("dev.anyremote.research.fixture.")) throw new IllegalArgumentException("Invalid fixture activity");
                Intent launch = new Intent().setComponent(new ComponentName(target, activity)).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK);
                context.startActivity(launch);
                request.reply(LabConnection.object("launchRequested", true, "package", target,
                        "activity", activity, "note", "Request return does not prove background launch succeeded"));
            } else if (op.equals("projection-stop")) {
                if (current != null) current.stopProjection("host_command");
                request.reply(LabConnection.object("active", false));
            } else if (op.equals("capture")) {
                requireActive().capture(request);
            } else if (op.equals("projection-reuse")) {
                request.reply(requireActive().testReuse(request));
            } else if (op.equals("audio-start")) {
                ProjectionService service = requireActive();
                service.audio.start(service.projection, request);
            } else if (op.equals("audio-stop")) {
                if (current != null && current.audio != null) current.audio.stop("host_command");
                request.reply(LabConnection.object("active", current != null && current.audio != null && current.audio.isActive()));
            } else throw new IllegalArgumentException("Unknown op: " + op);
        } catch (Exception error) { request.fail(error); }
    }

    private static ProjectionService requireActive() {
        if (!isActive()) throw new IllegalStateException("Fresh MediaProjection consent required");
        return current;
    }

    private void stopProjection(String reason) {
        if (stopping) return;
        ImageReader previousReader;
        synchronized (frameLock) {
            stopping = true;
            previousReader = reader;
            reader = null;
            if (latestFrame != null) latestFrame.recycle();
            latestFrame = null;
        }
        if (audio != null) audio.stop(reason);
        MediaProjection previous = projection;
        projection = null;
        consent = null;
        if (display != null) { display.release(); display = null; }
        retireReader(previousReader);
        if (previous != null) previous.stop();
        connection.event("projectionStopped", "reason", reason, "frames", frames);
        stopForeground(STOP_FOREGROUND_REMOVE);
        stopSelf();
    }

    @Override public void onDestroy() {
        stopProjection("service_destroyed");
        // Queue shutdown after every reader disposal, including any callback already in flight.
        if (imageHandler != null) imageHandler.post(() -> imageThread.quitSafely());
        if (current == this) current = null;
        super.onDestroy();
    }

    @Override public IBinder onBind(Intent intent) { return null; }
}
