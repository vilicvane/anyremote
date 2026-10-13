package dev.anyremote.research.fixture;

import android.app.Activity;
import android.os.Binder;
import android.os.Process;
import android.os.SystemClock;
import android.util.Log;
import org.json.JSONObject;
import java.io.FileOutputStream;
import java.nio.charset.StandardCharsets;

final class EventLog {
    private EventLog() {}

    static synchronized void write(Activity activity, String instance, String event, Object... fields) {
        try {
            JSONObject value = new JSONObject();
            value.put("event", event);
            value.put("elapsedRealtimeMs", SystemClock.elapsedRealtime());
            value.put("wallTimeMs", System.currentTimeMillis());
            value.put("package", activity.getPackageName());
            value.put("activity", activity.getClass().getSimpleName());
            value.put("instance", instance);
            value.put("pid", Process.myPid());
            value.put("uid", Process.myUid());
            value.put("binderCallingUid", Binder.getCallingUid());
            value.put("taskId", activity.getTaskId());
            value.put("displayId", activity.getWindowManager().getDefaultDisplay().getDisplayId());

            for (int i = 0; i < fields.length; i += 2) {
                value.put((String) fields[i], fields[i + 1]);
            }

            String line = value.toString() + "\n";
            try (FileOutputStream stream = activity.openFileOutput("events.jsonl", Activity.MODE_APPEND)) {
                stream.write(line.getBytes(StandardCharsets.UTF_8));
            }
            Log.i("AnyRemoteFixture", line.trim());
        } catch (Exception error) {
            // A broken evidence sink must be visible; logcat preserves the exception.
            Log.e("AnyRemoteFixture", "Unable to write event " + event, error);
            throw new IllegalStateException("Unable to write research evidence", error);
        }
    }
}
