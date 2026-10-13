package dev.anyremote.research.fixture;

import android.app.Activity;
import android.app.ActivityOptions;
import android.app.Presentation;
import android.content.ComponentName;
import android.content.Intent;
import android.graphics.PixelFormat;
import android.hardware.display.DisplayManager;
import android.hardware.display.VirtualDisplay;
import android.media.Image;
import android.media.ImageReader;
import android.os.Bundle;
import android.os.Handler;
import android.os.Process;
import android.view.View;
import android.view.ViewTreeObserver;
import android.widget.Button;
import android.widget.LinearLayout;
import android.widget.ScrollView;
import android.widget.TextView;
import java.util.UUID;

/** No shell bridge, reflection, or root. API calls use the APK's actual permission grants. */
public final class ProbeActivity extends Activity {
    // API 36 DisplayManager.java system/test API constants; numeric values do not grant permissions.
    private static final int TRUSTED = 1 << 10;
    private static final int OWN_FOCUS = 1 << 14;
    private final String instance = UUID.randomUUID().toString();
    private VirtualDisplay display;
    private ImageReader reader;
    private Presentation presentation;
    private TextView output;

    private void report(String name, Object... fields) {
        EventLog.write(this, instance, name, fields);
        StringBuilder line = new StringBuilder(name);
        for (int i = 0; i < fields.length; i += 2) line.append(" ").append(fields[i]).append("=").append(fields[i + 1]);
        output.append(line + "\n");
    }

    @Override public void onCreate(Bundle state) {
        super.onCreate(state);
        ScrollView scroll = new ScrollView(this);
        LinearLayout content = new LinearLayout(this);
        content.setOrientation(LinearLayout.VERTICAL);
        content.setPadding(24, 60, 24, 24);
        scroll.addView(content);
        output = new TextView(this);
        output.setTextIsSelectable(true);
        content.addView(output);
        button(content, "Run permission matrix", this::matrix);
        button(content, "Create public own-content display", () -> create(9));
        button(content, "Show own Presentation on display", this::showPresentation);
        button(content, "Launch same-UID Activity", () -> launch(getPackageName(), MainActivity.class.getName()));
        button(content, "Launch same-UID EmbeddedActivity", () -> launch(getPackageName(), EmbeddedActivity.class.getName()));
        button(content, "Launch other APP MainActivity", () -> launch(otherPackage(), MainActivity.class.getName()));
        button(content, "Launch other APP EmbeddedActivity", () -> launch(otherPackage(), EmbeddedActivity.class.getName()));
        button(content, "Launch Settings", () -> launch("com.android.settings", "com.android.settings.Settings"));
        button(content, "Release display", this::release);
        setContentView(scroll);
        report("probeCreate");
        // Commands are requests, not durable state. Never replay a launch after recreation.
        if (state == null) command(getIntent());
        else report("probeRecreated", "displayRestored", false);
    }

    @Override public void onNewIntent(Intent intent) {
        super.onNewIntent(intent);
        setIntent(intent);
        command(intent);
    }

    private String otherPackage() {
        return "dev.anyremote.research." + (getPackageName().endsWith("alpha") ? "beta" : "alpha");
    }

    private void button(LinearLayout content, String title, Runnable action) {
        Button button = new Button(this);
        button.setText(title);
        button.setAllCaps(false);
        button.setOnClickListener(view -> action.run());
        content.addView(button);
    }

    private void command(Intent intent) {
        String command = intent.getStringExtra("command");
        if (command == null) return;
        if (command.equals("matrix")) matrix();
        else if (command.equals("create")) create(intent.getIntExtra("flags", 9));
        else if (command.equals("release")) release();
        else if (command.equals("presentation")) showPresentation();
        else if (command.equals("dismiss-presentation")) dismissPresentation();
        else if (command.equals("launch")) launch(intent.getStringExtra("package"), intent.getStringExtra("activity"));
    }

    private void matrix() {
        int[] flags = {0, 9, 9 | TRUSTED, 9 | OWN_FOCUS, 9 | TRUSTED | OWN_FOCUS};
        for (int flag : flags) {
            create(flag);
            release();
        }
    }

    private void create(int flags) {
        release();
        reader = ImageReader.newInstance(480, 800, PixelFormat.RGBA_8888, 2);
        reader.setOnImageAvailableListener(source -> {
            try (Image image = source.acquireLatestImage()) { /* Drain, without retaining image data. */ }
        }, new Handler(getMainLooper()));
        try {
            display = getSystemService(DisplayManager.class).createVirtualDisplay(
                    "AnyRemote ordinary UID probe", 480, 800, 160, reader.getSurface(), flags);
            if (display == null) {
                report("virtualDisplayNull", "requestedFlags", flags);
                release();
            } else {
                report("virtualDisplayCreated", "requestedFlags", flags, "newDisplayId", display.getDisplay().getDisplayId(),
                        "actualDisplayFlags", display.getDisplay().getFlags(), "display", display.getDisplay().toString());
            }
        } catch (RuntimeException error) {
            report("virtualDisplayError", "requestedFlags", flags, "error", error.toString());
            release();
        }
    }

    private void launch(String packageName, String activityName) {
        if (display == null) {
            report("launchSkipped", "reason", "no active virtual display");
            return;
        }
        Intent intent = new Intent().setComponent(new ComponentName(packageName, activityName))
                .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK | Intent.FLAG_ACTIVITY_MULTIPLE_TASK);
        ActivityOptions options = ActivityOptions.makeBasic().setLaunchDisplayId(display.getDisplay().getDisplayId());
        try {
            startActivity(intent, options.toBundle());
            // Acceptance is asynchronous: verify target events/dumpsys, not this event alone.
            report("launchRequested", "target", intent.getComponent().flattenToString(), "targetDisplayId", display.getDisplay().getDisplayId());
        } catch (RuntimeException error) {
            report("launchError", "target", intent.getComponent().flattenToString(), "error", error.toString());
        }
    }

    private void showPresentation() {
        if (display == null) {
            report("presentationSkipped", "reason", "no active virtual display");
            return;
        }
        dismissPresentation();
        final int targetDisplayId = display.getDisplay().getDisplayId();
        Presentation current = new Presentation(this, display.getDisplay());
        TextView content = new TextView(current.getContext());
        content.setText("Ordinary UID Presentation\nuid=" + Process.myUid()
                + "\ndisplay=" + targetDisplayId + "\n" + getPackageName());
        content.setTextSize(25);
        content.setTextColor(0xff000000);
        content.setBackgroundColor(0xffffd180);
        content.setPadding(24, 24, 24, 24);
        current.setContentView(content);
        current.setOnShowListener(dialog -> report("presentationShown", "targetDisplayId", targetDisplayId));
        current.setOnDismissListener(dialog -> report("presentationDismissed", "targetDisplayId", targetDisplayId));
        content.addOnAttachStateChangeListener(new View.OnAttachStateChangeListener() {
            @Override public void onViewAttachedToWindow(View view) {
                report("presentationAttached", "targetDisplayId", targetDisplayId);
            }
            @Override public void onViewDetachedFromWindow(View view) {
                report("presentationDetached", "targetDisplayId", targetDisplayId);
            }
        });
        content.getViewTreeObserver().addOnDrawListener(new ViewTreeObserver.OnDrawListener() {
            private boolean drawn;
            @Override public void onDraw() {
                if (!drawn) {
                    drawn = true;
                    report("presentationFirstDraw", "targetDisplayId", targetDisplayId);
                }
            }
        });
        presentation = current;
        try {
            current.show();
        } catch (RuntimeException error) {
            report("presentationError", "targetDisplayId", targetDisplayId, "error", error.toString());
            dismissPresentation();
        }
    }

    private void dismissPresentation() {
        if (presentation != null) {
            Presentation current = presentation;
            presentation = null;
            current.dismiss();
        }
    }

    private void release() {
        dismissPresentation();
        if (display != null) {
            int id = display.getDisplay().getDisplayId();
            display.release();
            display = null;
            report("virtualDisplayReleased", "releasedDisplayId", id);
        }
        if (reader != null) {
            reader.setOnImageAvailableListener(null, null);
            reader.close();
            reader = null;
        }
    }

    @Override public void onDestroy() {
        release();
        report("probeDestroy", "changingConfigurations", isChangingConfigurations());
        super.onDestroy();
    }
}
