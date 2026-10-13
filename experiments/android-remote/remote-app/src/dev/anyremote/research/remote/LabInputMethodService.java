package dev.anyremote.research.remote;

import android.inputmethodservice.InputMethodService;
import android.os.Looper;
import android.util.Log;
import android.view.inputmethod.EditorInfo;
import android.view.inputmethod.InputConnection;
import android.view.inputmethod.SurroundingText;
import java.util.function.Consumer;
import org.json.JSONObject;

/** Real ordinary-APK IME; activate through Android's input method chooser for the lab. */
public final class LabInputMethodService extends InputMethodService {
    public static volatile Consumer<JSONObject> eventSink;
    private static volatile LabInputMethodService instance;
    private long editorGeneration;
    private Object precedingRequest;
    private String precedingConnectionId;

    public static boolean isConnected() { return instance != null; }

    /** Runs on the main thread; native input connection booleans are not editor-state evidence. */
    public static JSONObject execute(JSONObject command, LabConnection.Request request) {
        JSONObject result = A11yEvidence.json("op", command.optString("op"), "id", command.opt("id"),
                "ok", false, "connected", isConnected());
        try {
            if (Looper.myLooper() != Looper.getMainLooper()) return result.put("error", "main_thread_required");
            LabInputMethodService service = instance;
            if (service == null) return result.put("error", "native_ime_not_created_or_selected");
            service.run(command, result, request);
        } catch (Exception error) {
            try { result.put("ok", false).put("error", error.getClass().getSimpleName())
                    .put("message", error.getMessage()); } catch (Exception ignored) { /* JSON literals only. */ }
        }
        return result;
    }

    @Override public void onCreate() {
        super.onCreate();
        instance = this;
        emit("created", new JSONObject());
    }

    @Override public void onDestroy() {
        if (instance == this) instance = null;
        emit("destroyed", new JSONObject());
        super.onDestroy();
    }

    @Override public void onBindInput() {
        super.onBindInput();
        emit("bound", A11yEvidence.json("bindingUid", getCurrentInputBinding() == null ? -1 : getCurrentInputBinding().getUid(),
                "bindingPid", getCurrentInputBinding() == null ? -1 : getCurrentInputBinding().getPid()));
    }

    @Override public void onUnbindInput() {
        emit("unbound", A11yEvidence.json("editorGeneration", editorGeneration));
        precedingRequest = null;
        precedingConnectionId = null;
        super.onUnbindInput();
    }

    @Override public void onStartInput(EditorInfo attribute, boolean restarting) {
        super.onStartInput(attribute, restarting);
        editorGeneration++;
        precedingRequest = null;
        precedingConnectionId = null;
        emit("startInput", A11yEvidence.json("editor", A11yEvidence.editor(attribute), "restarting", restarting,
                "editorGeneration", editorGeneration, "imeDisplayId", imeDisplayId()));
    }

    @Override public void onFinishInput() {
        emit("finishInput", A11yEvidence.json("editor", A11yEvidence.editor(getCurrentInputEditorInfo()),
                "editorGeneration", editorGeneration));
        precedingRequest = null;
        precedingConnectionId = null;
        super.onFinishInput();
    }

    @Override public boolean onEvaluateFullscreenMode() { return false; }

    @Override public void onUpdateSelection(int oldStart, int oldEnd, int newStart, int newEnd,
            int candidatesStart, int candidatesEnd) {
        super.onUpdateSelection(oldStart, oldEnd, newStart, newEnd, candidatesStart, candidatesEnd);
        if (!A11yEvidence.editable(getCurrentInputEditorInfo())) return;
        emit("selection", A11yEvidence.json("oldStart", oldStart, "oldEnd", oldEnd, "start", newStart, "end", newEnd,
                "candidatesStart", candidatesStart, "candidatesEnd", candidatesEnd,
                "editorGeneration", editorGeneration, "precedingRequestId", precedingRequest,
                "precedingConnectionId", precedingConnectionId,
                "correlation", "observed_after_not_causal_ack"));
    }

    private JSONObject state() {
        return A11yEvidence.json("inputStarted", getCurrentInputStarted(), "connection", getCurrentInputConnection() != null,
                "editor", A11yEvidence.editor(getCurrentInputEditorInfo()), "editorGeneration", editorGeneration,
                "imeDisplayId", imeDisplayId(),
                "routing", "current_input_connection_not_arbitrary_display", "setComposingTextSupported", true);
    }

    private int imeDisplayId() {
        // A service Context need not have a display. This is the IME window, not the editor.
        if (getWindow() == null || getWindow().getWindow() == null) return -1;
        android.view.Display display = getWindow().getWindow().getDecorView().getDisplay();
        return display == null ? -1 : display.getDisplayId();
    }

    private void run(JSONObject command, JSONObject result, LabConnection.Request request) throws Exception {
        result.put("ime", state());
        String op = command.getString("op");
        if (op.equals("native-ime-state")) {
            observe(result);
            result.put("ok", true);
            return;
        }
        if (command.has("displayId")) throw new IllegalArgumentException("IME_uses_current_editor_switch_focus_instead_of_displayId");
        EditorInfo editor = getCurrentInputEditorInfo();
        if (!A11yEvidence.editable(editor)) throw new IllegalStateException("synthetic_fixture_editor_not_current");
        if (command.has("package") && !command.getString("package").equals(editor.packageName)) {
            throw new IllegalStateException("current_editor_package_mismatch");
        }
        InputConnection connection = getCurrentInputConnection();
        if (connection == null) throw new IllegalStateException("no_input_connection");
        precedingRequest = command.opt("id");
        precedingConnectionId = request.connectionId();
        boolean accepted;
        switch (op) {
            case "native-ime-compose":
                accepted = connection.setComposingText(command.getString("text"), command.optInt("newCursorPosition", 1));
                break;
            case "native-ime-commit":
                accepted = connection.commitText(command.getString("text"), command.optInt("newCursorPosition", 1));
                break;
            case "native-ime-finish":
                accepted = connection.finishComposingText();
                break;
            case "native-ime-delete":
                accepted = connection.deleteSurroundingText(command.getInt("beforeLength"), command.getInt("afterLength"));
                break;
            case "native-ime-selection":
                accepted = connection.setSelection(command.getInt("start"), command.getInt("end"));
                break;
            default:
                throw new IllegalArgumentException("unknown_native_ime_operation");
        }
        result.put("ok", true).put("apiReturn", accepted)
                .put("targetAcceptance", "verify_selection_callbacks_and_fixture_composing_spans");
        emit("command", A11yEvidence.json("requestId", precedingRequest, "op", op, "apiReturn", accepted,
                "editorGeneration", editorGeneration, "editor", A11yEvidence.editor(editor)), request::eventObject);
        observe(result);
    }

    private void observe(JSONObject result) throws Exception {
        if (!A11yEvidence.editable(getCurrentInputEditorInfo())) return;
        InputConnection connection = getCurrentInputConnection();
        if (connection == null) return;
        SurroundingText surrounding = connection.getSurroundingText(128, 128, 0);
        if (surrounding != null) result.put("observedSurrounding", A11yEvidence.json("text", A11yEvidence.text(surrounding.getText()),
                "selectionStart", surrounding.getSelectionStart(), "selectionEnd", surrounding.getSelectionEnd(), "offset", surrounding.getOffset()));
    }

    private void emit(String name, JSONObject data) {
        emit(name, data, eventSink);
    }

    private void emit(String name, JSONObject data, Consumer<JSONObject> sink) {
        JSONObject event = A11yEvidence.stamp("native-ime-event", name);
        try { event.put("data", data); } catch (Exception ignored) { /* Static JSON. */ }
        Log.i("AnyRemoteNativeIme", event.toString());
        if (sink != null) sink.accept(event);
    }
}
