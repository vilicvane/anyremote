package dev.anyremote.research.fixture;

import android.app.Activity;
import android.content.ComponentName;
import android.content.Intent;
import android.content.res.Configuration;
import android.graphics.Color;
import android.os.Bundle;
import android.os.Process;
import android.text.Editable;
import android.text.TextWatcher;
import android.view.KeyEvent;
import android.view.MotionEvent;
import android.view.View;
import android.view.WindowManager;
import android.view.inputmethod.BaseInputConnection;
import android.view.inputmethod.EditorInfo;
import android.view.inputmethod.InputConnection;
import android.view.inputmethod.InputConnectionWrapper;
import android.widget.Button;
import android.widget.EditText;
import android.widget.LinearLayout;
import android.widget.ScrollView;
import android.widget.Switch;
import android.widget.TextView;
import java.util.UUID;

public class MainActivity extends Activity {
    private final String instance = UUID.randomUUID().toString();
    private int count;
    private boolean secure;
    private EditText editor;
    private TextView status;
    private Button counter;

    private void event(String name, Object... fields) {
        EventLog.write(this, instance, name, fields);
    }

    @Override
    public void onCreate(Bundle savedState) {
        super.onCreate(savedState);
        count = savedState == null ? 0 : savedState.getInt("count");
        secure = savedState != null && savedState.getBoolean("secure");

        ScrollView scroll = new ScrollView(this);
        LinearLayout content = new LinearLayout(this);
        content.setOrientation(LinearLayout.VERTICAL);
        content.setPadding(24, 24, 24, 24);
        content.setBackgroundColor(getPackageName().endsWith("alpha") ? 0xffbbdefb : 0xffc8e6c9);
        scroll.addView(content);
        scroll.setOnApplyWindowInsetsListener((view, insets) -> {
            view.setPadding(insets.getSystemWindowInsetLeft(), insets.getSystemWindowInsetTop(),
                    insets.getSystemWindowInsetRight(), insets.getSystemWindowInsetBottom());
            return insets;
        });

        TextView title = new TextView(this);
        title.setText(getPackageName() + "\n" + getClass().getSimpleName());
        title.setTextSize(23);
        title.setTextColor(Color.BLACK);
        content.addView(title);

        status = new TextView(this);
        status.setTextSize(14);
        status.setTextIsSelectable(true);
        content.addView(status);

        counter = button(content, "Count: " + count, () -> {
            count++;
            counter.setText("Count: " + count);
            event("click", "count", count);
        });
        counter.setContentDescription("increment-counter");

        editor = new FixtureEditor();
        editor.setId(1001);
        editor.setSingleLine(false);
        editor.setMinLines(2);
        editor.setHint("Type here / 输入中文");
        editor.setContentDescription("text-input");
        if (savedState != null) editor.setText(savedState.getString("text", ""));
        editor.addTextChangedListener(new TextWatcher() {
            @Override public void beforeTextChanged(CharSequence text, int start, int length, int after) {}
            @Override public void onTextChanged(CharSequence text, int start, int before, int length) {
                event("text", "text", text.toString(), "start", start, "before", before, "length", length,
                        "composingStart", BaseInputConnection.getComposingSpanStart(editor.getText()),
                        "composingEnd", BaseInputConnection.getComposingSpanEnd(editor.getText()));
            }
            @Override public void afterTextChanged(Editable text) { editorState("afterTextChanged"); }
        });
        editor.setOnFocusChangeListener((view, focused) -> event("editorFocus", "focused", focused));
        content.addView(editor);

        Switch secureSwitch = new Switch(this);
        secureSwitch.setText("FLAG_SECURE");
        secureSwitch.setChecked(secure);
        secureSwitch.setOnCheckedChangeListener((view, checked) -> {
            secure = checked;
            applySecure();
            event("secure", "enabled", secure);
        });
        content.addView(secureSwitch);
        applySecure();

        button(content, "Open second Activity", () -> startActivity(new Intent(this, SecondActivity.class)));
        button(content, "Open other APP", () -> {
            String other = getPackageName().endsWith("alpha") ? "beta" : "alpha";
            Intent intent = new Intent().setComponent(new ComponentName(
                    "dev.anyremote.research." + other, MainActivity.class.getName()));
            event("crossAppLaunch", "target", intent.getComponent().flattenToString());
            try {
                startActivity(intent);
            } catch (RuntimeException error) {
                event("launchError", "error", error.toString());
            }
        });
        button(content, "Open system file picker", () -> {
            Intent intent = new Intent(Intent.ACTION_OPEN_DOCUMENT).setType("*/*")
                    .addCategory(Intent.CATEGORY_OPENABLE);
            event("filePickerLaunch");
            startActivityForResult(intent, 100);
        });
        button(content, "Open ordinary-permission probe", () -> startActivity(new Intent(this, ProbeActivity.class)));
        button(content, "Open audio capture test", () -> startActivity(new Intent(this, AudioActivity.class)));
        button(content, "Open native vs Canvas input test", () -> startActivity(new Intent(this, CanvasActivity.class)));

        setContentView(scroll);
        updateStatus();
        Configuration configuration = getResources().getConfiguration();
        event("create", "restored", savedState != null, "count", count,
                "text", editor.getText().toString(), "widthDp", configuration.screenWidthDp,
                "heightDp", configuration.screenHeightDp, "densityDpi", configuration.densityDpi);
        if (savedState == null) command(getIntent());
    }

    @Override public void onNewIntent(Intent intent) {
        super.onNewIntent(intent);
        setIntent(intent);
        command(intent);
    }

    private void command(Intent intent) {
        if ("editor-state".equals(intent.getStringExtra("command"))) editorState("command");
    }

    private void editorState(String reason) {
        if (editor == null) return;
        Editable text = editor.getText();
        event("editorState", "reason", reason, "text", text.toString(),
                "selectionStart", editor.getSelectionStart(), "selectionEnd", editor.getSelectionEnd(),
                "composingStart", BaseInputConnection.getComposingSpanStart(text),
                "composingEnd", BaseInputConnection.getComposingSpanEnd(text));
    }

    private final class FixtureEditor extends EditText {
        FixtureEditor() { super(MainActivity.this); }

        @Override protected void onSelectionChanged(int start, int end) {
            super.onSelectionChanged(start, end);
            editorState("selectionChanged");
        }

        @Override public InputConnection onCreateInputConnection(EditorInfo info) {
            InputConnection connection = super.onCreateInputConnection(info);
            if (connection == null) return null;
            event("inputConnectionCreated", "inputType", info.inputType, "imeOptions", info.imeOptions);
            return new InputConnectionWrapper(connection, false) {
                @Override public boolean setComposingText(CharSequence text, int cursor) {
                    boolean result = super.setComposingText(text, cursor);
                    event("inputConnectionOperation", "operation", "setComposingText", "text", text.toString(),
                            "newCursorPosition", cursor, "result", result);
                    editorState("afterSetComposingText");
                    return result;
                }

                @Override public boolean setComposingRegion(int start, int end) {
                    boolean result = super.setComposingRegion(start, end);
                    event("inputConnectionOperation", "operation", "setComposingRegion", "start", start,
                            "end", end, "result", result);
                    editorState("afterSetComposingRegion");
                    return result;
                }

                @Override public boolean commitText(CharSequence text, int cursor) {
                    boolean result = super.commitText(text, cursor);
                    event("inputConnectionOperation", "operation", "commitText", "text", text.toString(),
                            "newCursorPosition", cursor, "result", result);
                    editorState("afterCommitText");
                    return result;
                }

                @Override public boolean finishComposingText() {
                    boolean result = super.finishComposingText();
                    event("inputConnectionOperation", "operation", "finishComposingText", "result", result);
                    editorState("afterFinishComposingText");
                    return result;
                }
            };
        }
    }

    private Button button(LinearLayout parent, String title, Runnable action) {
        Button button = new Button(this);
        button.setText(title);
        button.setAllCaps(false);
        button.setOnClickListener(view -> action.run());
        parent.addView(button, new LinearLayout.LayoutParams(-1, -2));
        return button;
    }

    private void applySecure() {
        if (secure) getWindow().addFlags(WindowManager.LayoutParams.FLAG_SECURE);
        else getWindow().clearFlags(WindowManager.LayoutParams.FLAG_SECURE);
    }

    private void updateStatus() {
        if (status == null) return;
        Configuration config = getResources().getConfiguration();
        status.setText("pid=" + Process.myPid() + " task=" + getTaskId()
                + " display=" + getWindowManager().getDefaultDisplay().getDisplayId()
                + "\ninstance=" + instance + "\nconfig=" + config.screenWidthDp + "x"
                + config.screenHeightDp + "dp @" + config.densityDpi + "dpi"
                + "\nwindowFocus=" + hasWindowFocus() + " multiWindow=" + isInMultiWindowMode());
    }

    @Override public void onStart() { super.onStart(); event("start"); }
    @Override public void onResume() { super.onResume(); event("resume"); updateStatus(); }
    @Override public void onPause() { event("pause"); super.onPause(); }
    @Override public void onStop() { event("stop"); super.onStop(); }
    @Override public void onDestroy() { event("destroy", "changingConfigurations", isChangingConfigurations(), "finishing", isFinishing()); super.onDestroy(); }

    @Override public void onTopResumedActivityChanged(boolean top) {
        super.onTopResumedActivityChanged(top);
        event("topResumed", "top", top);
    }

    @Override public void onWindowFocusChanged(boolean focused) {
        super.onWindowFocusChanged(focused);
        event("windowFocus", "focused", focused);
        updateStatus();
    }

    @Override public void onSaveInstanceState(Bundle state) {
        state.putInt("count", count);
        state.putBoolean("secure", secure);
        state.putString("text", editor.getText().toString());
        event("saveInstanceState", "count", count, "text", editor.getText().toString());
        super.onSaveInstanceState(state);
    }

    @Override public void onActivityResult(int requestCode, int resultCode, Intent data) {
        super.onActivityResult(requestCode, resultCode, data);
        event("activityResult", "requestCode", requestCode, "resultCode", resultCode,
                "uri", data == null || data.getData() == null ? "" : data.getData().toString());
    }

    @Override public boolean dispatchKeyEvent(KeyEvent event) {
        event("key", "action", event.getAction(), "keyCode", event.getKeyCode(),
                "scanCode", event.getScanCode(), "repeat", event.getRepeatCount(),
                "metaState", event.getMetaState(), "deviceId", event.getDeviceId(),
                "source", event.getSource(), "eventTime", event.getEventTime(), "downTime", event.getDownTime());
        return super.dispatchKeyEvent(event);
    }

    @Override public boolean dispatchTouchEvent(MotionEvent event) {
        event("touch", "action", event.getActionMasked(), "x", event.getX(), "y", event.getY(),
                "pointers", event.getPointerCount(), "deviceId", event.getDeviceId(),
                "source", event.getSource(), "eventTime", event.getEventTime(), "downTime", event.getDownTime());
        return super.dispatchTouchEvent(event);
    }
}
