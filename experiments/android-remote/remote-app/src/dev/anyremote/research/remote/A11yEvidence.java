package dev.anyremote.research.remote;

import android.os.Process;
import android.os.SystemClock;
import android.text.InputType;
import android.view.inputmethod.EditorInfo;
import org.json.JSONException;
import org.json.JSONObject;

/** Shared evidence formatting; content and editing are limited to the synthetic fixtures. */
final class A11yEvidence {
    private A11yEvidence() {}

    static JSONObject json(Object... fields) {
        JSONObject result = new JSONObject();
        try {
            for (int i = 0; i < fields.length; i += 2) {
                result.put((String) fields[i], fields[i + 1] == null ? JSONObject.NULL : fields[i + 1]);
            }
            return result;
        } catch (JSONException error) {
            throw new IllegalArgumentException(error);
        }
    }

    static JSONObject stamp(String type, String name) {
        return json("type", type, "event", name, "elapsedMs", SystemClock.elapsedRealtime(),
                "uid", Process.myUid(), "pid", Process.myPid());
    }

    static boolean allowed(CharSequence packageName) {
        return "dev.anyremote.research.alpha".contentEquals(packageName == null ? "" : packageName)
                || "dev.anyremote.research.beta".contentEquals(packageName == null ? "" : packageName);
    }

    static boolean editable(EditorInfo info) {
        if (info == null || !allowed(info.packageName)) return false;
        int kind = info.inputType & InputType.TYPE_MASK_CLASS;
        int variant = info.inputType & InputType.TYPE_MASK_VARIATION;
        return !(kind == InputType.TYPE_CLASS_TEXT
                && (variant == InputType.TYPE_TEXT_VARIATION_PASSWORD
                    || variant == InputType.TYPE_TEXT_VARIATION_VISIBLE_PASSWORD
                    || variant == InputType.TYPE_TEXT_VARIATION_WEB_PASSWORD))
                && !(kind == InputType.TYPE_CLASS_NUMBER && variant == InputType.TYPE_NUMBER_VARIATION_PASSWORD);
    }

    static JSONObject editor(EditorInfo info) {
        if (info == null) return json("present", false);
        return json("present", true, "package", info.packageName, "fieldId", info.fieldId,
                "inputType", info.inputType, "imeOptions", info.imeOptions,
                "initialSelStart", info.initialSelStart, "initialSelEnd", info.initialSelEnd,
                "syntheticEditable", editable(info));
    }

    static String text(CharSequence text) {
        if (text == null) return "";
        String value = text.toString();
        return value.length() <= 4096 ? value : value.substring(0, 4096);
    }
}
