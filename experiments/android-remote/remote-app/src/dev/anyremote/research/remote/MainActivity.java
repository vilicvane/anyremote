package dev.anyremote.research.remote;

import android.Manifest;
import android.app.Activity;
import android.content.Intent;
import android.media.projection.MediaProjectionConfig;
import android.media.projection.MediaProjectionManager;
import android.os.Bundle;
import android.provider.Settings;
import android.view.WindowInsets;
import android.widget.Button;
import android.widget.EditText;
import android.widget.LinearLayout;
import android.widget.ScrollView;
import android.widget.TextView;

public final class MainActivity extends Activity {
    private static final int PROJECTION_REQUEST = 10;
    private static final int PERMISSION_REQUEST = 11;
    private LabConnection connection;
    private TextView status;
    private EditText host;
    private EditText port;
    private String requestedMode;

    @Override public void onCreate(Bundle state) {
        super.onCreate(state);
        connection = LabConnection.get(this);
        requestedMode = state == null ? null : state.getString("requestedMode");
        ScrollView scroll = new ScrollView(this);
        LinearLayout content = new LinearLayout(this);
        content.setOrientation(LinearLayout.VERTICAL);
        content.setPadding(24, 24, 24, 24);
        scroll.addView(content);
        scroll.setOnApplyWindowInsetsListener((view, insets) -> {
            android.graphics.Insets bars = insets.getInsets(WindowInsets.Type.systemBars());
            view.setPadding(bars.left, bars.top, bars.right, bars.bottom);
            return insets;
        });
        TextView title = new TextView(this);
        title.setText("AnyRemote 普通权限研究\n仅向本机实验 host 连接；每次投屏均需系统同意。\nUID "
                + android.os.Process.myUid() + " / PID " + android.os.Process.myPid());
        content.addView(title);
        host = new EditText(this);
        host.setSingleLine(true);
        host.setHint("Host");
        host.setText(getPreferences(0).getString("host", "10.0.2.2"));
        content.addView(host);
        port = new EditText(this);
        port.setSingleLine(true);
        port.setInputType(android.text.InputType.TYPE_CLASS_NUMBER);
        port.setText(getPreferences(0).getString("port", "28200"));
        content.addView(port);
        button(content, "连接实验 Host", () -> {
            try {
                int number = Integer.parseInt(port.getText().toString());
                if (number < 1 || number > 65535) throw new IllegalArgumentException("Invalid port");
                String address = host.getText().toString().trim();
                getPreferences(0).edit().putString("host", address).putString("port", String.valueOf(number)).apply();
                connection.connect(address, number);
            } catch (Exception error) { connection.event("uiError", "error", error.toString()); }
        });
        button(content, "断开网络", () -> connection.disconnect());
        button(content, "授权整屏投影", () -> requestProjection("full-display"));
        button(content, "授权单 APP / 系统选择器", () -> requestProjection("user-choice"));
        button(content, "停止投影", () -> ProjectionService.execute(this,
                connection.localRequest(LabConnection.object("op", "projection-stop", "id", "ui-stop"))));
        button(content, "授予音频及通知权限", () -> requestPermissions(new String[] {
                Manifest.permission.RECORD_AUDIO, Manifest.permission.POST_NOTIFICATIONS }, PERMISSION_REQUEST));
        button(content, "打开无障碍设置", () -> startActivity(new Intent(Settings.ACTION_ACCESSIBILITY_SETTINGS)));
        button(content, "打开输入法设置", () -> startActivity(new Intent(Settings.ACTION_INPUT_METHOD_SETTINGS)));
        status = new TextView(this);
        status.setTextIsSelectable(true);
        content.addView(status);
        setContentView(scroll);
    }

    private void button(LinearLayout content, String label, Runnable action) {
        Button button = new Button(this);
        button.setText(label);
        button.setOnClickListener(view -> action.run());
        content.addView(button);
    }

    private void requestProjection(String mode) {
        if (ProjectionService.isActive() || requestedMode != null) {
            connection.event("projectionRequestRejected", "reason", "Stop active projection or finish pending consent first");
            return;
        }
        MediaProjectionManager manager = getSystemService(MediaProjectionManager.class);
        requestedMode = mode;
        Intent consent = mode.equals("full-display") && android.os.Build.VERSION.SDK_INT >= 34
                ? manager.createScreenCaptureIntent(MediaProjectionConfig.createConfigForDefaultDisplay())
                : manager.createScreenCaptureIntent();
        connection.event("projectionConsentRequested", "mode", mode);
        startActivityForResult(consent, PROJECTION_REQUEST);
    }

    @Override protected void onActivityResult(int requestCode, int resultCode, Intent data) {
        super.onActivityResult(requestCode, resultCode, data);
        if (requestCode != PROJECTION_REQUEST) return;
        String mode = requestedMode;
        requestedMode = null;
        connection.event("projectionConsentResult", "mode", mode, "resultCode", resultCode);
        if (resultCode != RESULT_OK || data == null) return;
        Intent service = new Intent(this, ProjectionService.class)
                .putExtra("resultCode", resultCode).putExtra("consent", data).putExtra("mode", mode);
        try { startForegroundService(service); }
        catch (Exception error) { connection.event("projectionServiceStartError", "error", error.toString()); }
    }

    @Override public void onRequestPermissionsResult(int code, String[] permissions, int[] results) {
        super.onRequestPermissionsResult(code, permissions, results);
        for (int i = 0; i < permissions.length; i++) connection.event("runtimePermission", "permission", permissions[i],
                "granted", i < results.length && results[i] == android.content.pm.PackageManager.PERMISSION_GRANTED);
    }

    @Override protected void onResume() {
        super.onResume();
        connection.observe(text -> status.setText(text));
    }

    @Override protected void onPause() {
        connection.observe(null);
        super.onPause();
    }

    @Override protected void onSaveInstanceState(Bundle state) {
        state.putString("requestedMode", requestedMode);
        super.onSaveInstanceState(state);
    }
}
