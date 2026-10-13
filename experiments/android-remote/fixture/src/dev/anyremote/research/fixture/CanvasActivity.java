package dev.anyremote.research.fixture;

import android.app.Activity;
import android.graphics.Canvas;
import android.graphics.Paint;
import android.os.Bundle;
import android.view.KeyEvent;
import android.view.MotionEvent;
import android.view.View;
import android.widget.Button;
import android.widget.EditText;
import android.widget.LinearLayout;
import android.widget.TextView;
import java.util.UUID;

/** Native semantic controls and an intentionally inaccessible custom-drawn input target. */
public final class CanvasActivity extends Activity {
    private final String instance = UUID.randomUUID().toString();
    private int nativeClicks;

    private void event(String name, Object... fields) {
        EventLog.write(this, instance, name, fields);
    }

    @Override public void onCreate(Bundle state) {
        super.onCreate(state);
        LinearLayout content = new LinearLayout(this);
        content.setOrientation(LinearLayout.VERTICAL);
        content.setPadding(16, 64, 16, 24);
        TextView title = new TextView(this);
        title.setText("Native nodes above; coordinate-only Canvas below");
        content.addView(title);
        Button button = new Button(this);
        button.setText("Native counter: 0");
        button.setContentDescription("native-counter");
        button.setOnClickListener(view -> {
            nativeClicks++;
            button.setText("Native counter: " + nativeClicks);
            event("nativeClick", "count", nativeClicks);
        });
        content.addView(button);
        EditText editor = new EditText(this);
        editor.setId(2001);
        editor.setHint("Native accessible editor");
        editor.setContentDescription("native-editor");
        editor.addTextChangedListener(new android.text.TextWatcher() {
            @Override public void beforeTextChanged(CharSequence text, int start, int length, int after) {}
            @Override public void onTextChanged(CharSequence text, int start, int before, int count) {
                event("nativeText", "text", text.toString());
            }
            @Override public void afterTextChanged(android.text.Editable text) {}
        });
        content.addView(editor);
        content.addView(new InputCanvas(), new LinearLayout.LayoutParams(-1, 0, 1));
        setContentView(content);
        event("canvasCreate");
    }

    private final class InputCanvas extends View {
        private final Paint paint = new Paint(Paint.ANTI_ALIAS_FLAG);
        private int taps;
        private String keys = "";

        InputCanvas() {
            super(CanvasActivity.this);
            setFocusableInTouchMode(true);
            setImportantForAccessibility(View.IMPORTANT_FOR_ACCESSIBILITY_NO_HIDE_DESCENDANTS);
        }

        @Override protected void onSizeChanged(int width, int height, int oldWidth, int oldHeight) {
            super.onSizeChanged(width, height, oldWidth, oldHeight);
            post(() -> {
                int[] location = new int[2];
                getLocationOnScreen(location);
                event("canvasBounds", "x", location[0], "y", location[1], "width", getWidth(), "height", getHeight());
            });
        }

        @Override protected void onDraw(Canvas canvas) {
            canvas.drawColor(0xffffcc80);
            paint.setColor(0xff000000);
            paint.setTextSize(24 * getResources().getDisplayMetrics().density);
            canvas.drawText("CANVAS: tap anywhere", 20, 50, paint);
            canvas.drawText("Taps: " + taps, 20, 95, paint);
            canvas.drawText("Physical keys: " + keys, 20, 140, paint);
            canvas.drawText("No A11y node / no IME", 20, 185, paint);
        }

        @Override public boolean onTouchEvent(MotionEvent motion) {
            event("canvasTouch", "action", motion.getActionMasked(), "x", motion.getX(), "y", motion.getY(),
                    "source", motion.getSource(), "deviceId", motion.getDeviceId());
            if (motion.getActionMasked() == MotionEvent.ACTION_DOWN) requestFocus();
            if (motion.getActionMasked() == MotionEvent.ACTION_UP) {
                taps++;
                event("canvasTap", "count", taps);
                invalidate();
            }
            return true;
        }

        @Override public boolean onKeyDown(int keyCode, KeyEvent key) {
            event("canvasKey", "keyCode", keyCode, "unicode", key.getUnicodeChar(), "action", key.getAction());
            if (keyCode == KeyEvent.KEYCODE_DEL && !keys.isEmpty()) keys = keys.substring(0, keys.length() - 1);
            else if (key.getUnicodeChar() != 0) keys += new String(Character.toChars(key.getUnicodeChar()));
            else return super.onKeyDown(keyCode, key);
            invalidate();
            return true;
        }
    }
}
