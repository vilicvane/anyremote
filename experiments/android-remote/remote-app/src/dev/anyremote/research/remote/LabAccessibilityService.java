package dev.anyremote.research.remote;

import android.accessibilityservice.AccessibilityService;
import android.accessibilityservice.GestureDescription;
import android.accessibilityservice.InputMethod;
import android.content.Intent;
import android.graphics.Path;
import android.graphics.Rect;
import android.os.Bundle;
import android.os.Handler;
import android.os.Looper;
import android.util.Log;
import android.util.SparseArray;
import android.view.accessibility.AccessibilityEvent;
import android.view.accessibility.AccessibilityNodeInfo;
import android.view.accessibility.AccessibilityWindowInfo;
import android.view.inputmethod.EditorInfo;
import android.view.inputmethod.SurroundingText;
import java.util.ArrayList;
import java.util.List;
import java.util.function.Consumer;
import org.json.JSONArray;
import org.json.JSONObject;

/** API 36 ordinary-UID probe. Node contents and editor writes are fixture-only. */
public final class LabAccessibilityService extends AccessibilityService {
    public static volatile Consumer<JSONObject> eventSink;
    private static volatile LabAccessibilityService instance;
    private final Handler main = new Handler(Looper.getMainLooper());
    private long sequence;
    private long editorGeneration;
    private Object precedingImeRequest;
    private String precedingImeConnectionId;
    private int pendingGestures;
    private JSONObject lastGesture = new JSONObject();

    public static boolean isConnected() { return instance != null; }

    /** Must be called on the main thread. ok means API dispatch, never target-side acceptance. */
    public static JSONObject execute(JSONObject command, LabConnection.Request request) {
        JSONObject result = A11yEvidence.json("op", command.optString("op"),
                "id", command.opt("id"), "ok", false, "connected", isConnected());
        try {
            if (Looper.myLooper() != Looper.getMainLooper()) {
                return result.put("error", "main_thread_required");
            }
            LabAccessibilityService service = instance;
            if (service == null) return result.put("error", "accessibility_service_not_connected");
            service.run(command, result, request);
        } catch (Exception error) {
            try { result.put("ok", false).put("error", error.getClass().getSimpleName())
                    .put("message", error.getMessage()); } catch (Exception ignored) { /* JSON literals only. */ }
        }
        return result;
    }

    @Override protected void onServiceConnected() {
        instance = this;
        emit("connected", A11yEvidence.json("flags", getServiceInfo().flags));
    }

    @Override public boolean onUnbind(Intent intent) {
        if (instance == this) instance = null;
        emit("disconnected", new JSONObject());
        return super.onUnbind(intent);
    }

    @Override public void onDestroy() {
        if (instance == this) instance = null;
        emit("destroyed", new JSONObject());
        super.onDestroy();
    }

    @Override public void onInterrupt() { emit("interrupted", new JSONObject()); }

    @Override public void onAccessibilityEvent(AccessibilityEvent event) {
        // Do not read event text or sources from Settings, credential UIs or other apps.
        if (!A11yEvidence.allowed(event.getPackageName())) return;
        AccessibilityNodeInfo source = event.getSource();
        JSONObject data = A11yEvidence.json("eventType", AccessibilityEvent.eventTypeToString(event.getEventType()),
                "package", event.getPackageName().toString(), "windowId", event.getWindowId(),
                "displayId", source == null ? -1 : displayOf(source),
                "fromIndex", event.getFromIndex(), "toIndex", event.getToIndex(),
                "addedCount", event.getAddedCount(), "removedCount", event.getRemovedCount());
        if (source != null && A11yEvidence.allowed(source.getPackageName()) && !source.isPassword()) {
            try { data.put("source", describe(source, "")); } catch (Exception ignored) { /* Static JSON. */ }
        }
        emit("accessibility", data);
    }

    @Override public InputMethod onCreateInputMethod() {
        return new InputMethod(this) {
            @Override public void onStartInput(EditorInfo info, boolean restarting) {
                super.onStartInput(info, restarting);
                editorGeneration++;
                precedingImeRequest = null;
                precedingImeConnectionId = null;
                emit("imeStart", A11yEvidence.json("editor", A11yEvidence.editor(info),
                        "restarting", restarting, "editorGeneration", editorGeneration));
            }

            @Override public void onFinishInput() {
                emit("imeFinish", A11yEvidence.json("editor", A11yEvidence.editor(getCurrentInputEditorInfo()),
                        "editorGeneration", editorGeneration));
                precedingImeRequest = null;
                precedingImeConnectionId = null;
                super.onFinishInput();
            }

            @Override public void onUpdateSelection(int oldStart, int oldEnd, int newStart, int newEnd,
                    int candidatesStart, int candidatesEnd) {
                if (!A11yEvidence.editable(getCurrentInputEditorInfo())) return;
                emit("imeSelection", A11yEvidence.json("oldStart", oldStart, "oldEnd", oldEnd,
                        "start", newStart, "end", newEnd, "candidatesStart", candidatesStart,
                        "candidatesEnd", candidatesEnd, "editorGeneration", editorGeneration,
                        "precedingRequestId", precedingImeRequest,
                        "precedingConnectionId", precedingImeConnectionId,
                        "correlation", "observed_after_not_causal_ack"));
            }
        };
    }

    private void run(JSONObject command, JSONObject result, LabConnection.Request request) throws Exception {
        String op = command.getString("op");
        if (op.equals("a11y-state")) {
            result.put("state", state()).put("ok", true);
        } else if (op.equals("a11y-back")) {
            result.put("before", state()).put("apiReturn", performGlobalAction(GLOBAL_ACTION_BACK))
                    .put("routing", "global_action_has_no_display_argument").put("ok", true);
        } else if (op.equals("a11y-gesture")) {
            gesture(command, result, request);
        } else if (op.startsWith("ime-")) {
            ime(command, result, request);
        } else if (op.equals("a11y-dump") || op.equals("a11y-click") || op.equals("a11y-set-text")) {
            AccessibilityNodeInfo root = fixtureRoot(command);
            List<Node> nodes = new ArrayList<>();
            collect(root, "0", nodes);
            if (op.equals("a11y-dump")) {
                JSONArray dump = new JSONArray();
                for (Node node : nodes) dump.put(describe(node.info, node.path));
                result.put("nodes", dump).put("truncated", nodes.size() >= 256).put("ok", true);
            } else {
                AccessibilityNodeInfo target = select(nodes, command);
                if (target.isPassword()) throw new IllegalArgumentException("password_editor_excluded");
                result.put("target", describe(target, ""));
                boolean accepted;
                if (op.equals("a11y-click")) {
                    accepted = target.performAction(AccessibilityNodeInfo.ACTION_CLICK);
                } else {
                    if (!target.isEditable()) throw new IllegalArgumentException("node_not_editable");
                    Bundle args = new Bundle();
                    args.putCharSequence(AccessibilityNodeInfo.ACTION_ARGUMENT_SET_TEXT_CHARSEQUENCE,
                            command.getString("text"));
                    accepted = target.performAction(AccessibilityNodeInfo.ACTION_SET_TEXT, args);
                }
                result.put("apiReturn", accepted).put("ok", true);
            }
        } else {
            result.put("error", "unknown_accessibility_operation");
        }
    }

    private JSONObject state() throws Exception {
        JSONArray windows = new JSONArray();
        SparseArray<List<AccessibilityWindowInfo>> all = getWindowsOnAllDisplays();
        for (int d = 0; d < all.size(); d++) {
            for (AccessibilityWindowInfo window : all.valueAt(d)) {
                AccessibilityNodeInfo root = window.getRoot();
                windows.put(A11yEvidence.json("windowId", window.getId(), "displayId", all.keyAt(d),
                        "type", window.getType(), "active", window.isActive(), "focused", window.isFocused(),
                        "package", root == null ? null : root.getPackageName(),
                        "fixture", root != null && A11yEvidence.allowed(root.getPackageName())));
            }
        }
        AccessibilityNodeInfo active = getRootInActiveWindow();
        return A11yEvidence.json("windows", windows, "activePackage", active == null ? null : active.getPackageName(),
                "activeWindowId", active == null ? -1 : active.getWindowId(),
                "activeDisplayId", active == null ? -1 : displayOf(active), "ime", imeState(),
                "pendingGestures", pendingGestures, "lastGesture", lastGesture);
    }

    private AccessibilityNodeInfo fixtureRoot(JSONObject command) throws Exception {
        String targetPackage = command.optString("package", "dev.anyremote.research.alpha");
        if (!A11yEvidence.allowed(targetPackage)) throw new IllegalArgumentException("fixture_package_required");
        int displayId = command.optInt("displayId", 0);
        List<AccessibilityWindowInfo> windows = getWindowsOnAllDisplays().get(displayId);
        if (windows != null) {
            for (AccessibilityWindowInfo window : windows) {
                if (command.has("windowId") && window.getId() != command.getInt("windowId")) continue;
                AccessibilityNodeInfo root = window.getRoot();
                if (root != null && targetPackage.contentEquals(root.getPackageName() == null ? "" : root.getPackageName())) {
                    return root;
                }
            }
        }
        throw new IllegalStateException("fixture_window_not_found_on_requested_display");
    }

    private static final class Node {
        final AccessibilityNodeInfo info;
        final String path;
        Node(AccessibilityNodeInfo info, String path) { this.info = info; this.path = path; }
    }

    private static void collect(AccessibilityNodeInfo node, String path, List<Node> nodes) {
        if (node == null || nodes.size() >= 256 || !A11yEvidence.allowed(node.getPackageName())) return;
        nodes.add(new Node(node, path));
        for (int i = 0; i < node.getChildCount() && nodes.size() < 256; i++) {
            collect(node.getChild(i), path + "." + i, nodes);
        }
    }

    private static AccessibilityNodeInfo select(List<Node> nodes, JSONObject command) throws Exception {
        List<AccessibilityNodeInfo> matches = new ArrayList<>();
        boolean selector = command.has("nodePath") || command.has("description")
                || command.has("viewId") || command.has("editable");
        if (!selector) throw new IllegalArgumentException("node_selector_required");
        for (Node node : nodes) {
            if (command.has("nodePath") && !command.getString("nodePath").equals(node.path)) continue;
            if (command.has("description") && !command.getString("description").equals(A11yEvidence.text(node.info.getContentDescription()))) continue;
            if (command.has("viewId") && !command.getString("viewId").equals(node.info.getViewIdResourceName())) continue;
            if (command.has("editable") && command.getBoolean("editable") != node.info.isEditable()) continue;
            matches.add(node.info);
        }
        if (matches.size() != 1) throw new IllegalArgumentException("selector_matches_" + matches.size() + "_nodes");
        return matches.get(0);
    }

    private static int displayOf(AccessibilityNodeInfo node) {
        AccessibilityWindowInfo window = node.getWindow();
        return window == null ? -1 : window.getDisplayId();
    }

    private static JSONObject describe(AccessibilityNodeInfo node, String path) {
        Rect bounds = new Rect();
        node.getBoundsInScreen(bounds);
        return A11yEvidence.json("nodePath", path, "package", node.getPackageName(), "class", node.getClassName(),
                "windowId", node.getWindowId(), "displayId", displayOf(node), "viewId", node.getViewIdResourceName(),
                "description", node.isPassword() ? "[redacted]" : A11yEvidence.text(node.getContentDescription()),
                "text", node.isPassword() ? "[redacted]" : A11yEvidence.text(node.getText()),
                "password", node.isPassword(), "editable", node.isEditable(), "clickable", node.isClickable(),
                "focused", node.isFocused(), "visible", node.isVisibleToUser(),
                "selectionStart", node.getTextSelectionStart(), "selectionEnd", node.getTextSelectionEnd(),
                "bounds", A11yEvidence.json("left", bounds.left, "top", bounds.top, "right", bounds.right, "bottom", bounds.bottom));
    }

    private void gesture(JSONObject command, JSONObject result, LabConnection.Request request) throws Exception {
        fixtureRoot(command); // Require a synthetic fixture window on the requested display.
        int displayId = command.optInt("displayId", 0);
        float x = (float) command.getDouble("x"), y = (float) command.getDouble("y");
        float endX = (float) command.optDouble("endX", x), endY = (float) command.optDouble("endY", y);
        if (!Float.isFinite(x) || !Float.isFinite(y) || !Float.isFinite(endX) || !Float.isFinite(endY)) {
            throw new IllegalArgumentException("finite_coordinates_required");
        }
        Path path = new Path();
        path.moveTo(x, y);
        if (x != endX || y != endY) path.lineTo(endX, endY);
        long duration = command.optLong("durationMs", 100);
        GestureDescription gesture = new GestureDescription.Builder().setDisplayId(displayId)
                .addStroke(new GestureDescription.StrokeDescription(path, 0, duration)).build();
        Object requestId = command.has("id") ? command.opt("id") : "gesture-" + (++sequence);
        boolean accepted = dispatchGesture(gesture, new GestureResultCallback() {
            @Override public void onCompleted(GestureDescription description) {
                pendingGestures--;
                lastGesture = A11yEvidence.json("requestId", requestId, "connectionId", request.connectionId(),
                        "displayId", displayId, "status", "completed");
                emit("gestureCompleted", lastGesture, request::eventObject);
            }
            @Override public void onCancelled(GestureDescription description) {
                pendingGestures--;
                lastGesture = A11yEvidence.json("requestId", requestId, "connectionId", request.connectionId(),
                        "displayId", displayId, "status", "cancelled");
                emit("gestureCancelled", lastGesture, request::eventObject);
            }
        }, main);
        if (accepted) pendingGestures++;
        lastGesture = A11yEvidence.json("requestId", requestId, "connectionId", request.connectionId(), "displayId", displayId,
                "status", accepted ? "dispatched" : "rejected");
        result.put("ok", true).put("apiReturn", accepted).put("gestureRequestId", requestId)
                .put("displayId", displayId).put("completionPending", accepted);
    }

    private JSONObject imeState() {
        InputMethod ime = getInputMethod();
        return A11yEvidence.json("available", ime != null, "inputStarted", ime != null && ime.getCurrentInputStarted(),
                "connection", ime != null && ime.getCurrentInputConnection() != null,
                "editor", A11yEvidence.editor(ime == null ? null : ime.getCurrentInputEditorInfo()),
                "editorGeneration", editorGeneration, "setComposingTextSupported", false,
                "routing", "current_input_connection_not_arbitrary_display");
    }

    private void ime(JSONObject command, JSONObject result, LabConnection.Request request) throws Exception {
        result.put("ime", imeState());
        String op = command.getString("op");
        if (op.equals("ime-state")) { result.put("ok", true); return; }
        if (op.equals("ime-compose")) {
            result.put("error", "unsupported_public_accessibility_input_connection_api")
                    .put("method", "setComposingText").put("sdkBaseline", 36);
            return;
        }
        if (command.has("displayId")) throw new IllegalArgumentException("IME_uses_current_editor_switch_focus_instead_of_displayId");
        InputMethod ime = getInputMethod();
        if (ime == null || !A11yEvidence.editable(ime.getCurrentInputEditorInfo())) {
            throw new IllegalStateException("synthetic_fixture_editor_not_current");
        }
        if (command.has("package") && !command.getString("package").equals(ime.getCurrentInputEditorInfo().packageName)) {
            throw new IllegalStateException("current_editor_package_mismatch");
        }
        InputMethod.AccessibilityInputConnection connection = ime.getCurrentInputConnection();
        if (connection == null) throw new IllegalStateException("no_input_connection");
        precedingImeRequest = command.opt("id");
        precedingImeConnectionId = request.connectionId();
        if (op.equals("ime-commit")) {
            connection.commitText(command.getString("text"), command.optInt("newCursorPosition", 1), null);
        } else if (op.equals("ime-delete")) {
            connection.deleteSurroundingText(command.getInt("beforeLength"), command.getInt("afterLength"));
        } else if (op.equals("ime-selection")) {
            connection.setSelection(command.getInt("start"), command.getInt("end"));
        } else {
            throw new IllegalArgumentException("unknown_accessibility_ime_operation");
        }
        result.put("ok", true).put("apiReturn", "void").put("targetAcceptance", "verify_callbacks_and_fixture_log");
        // This read is an observation; a cross-process edit may not have completed yet.
        SurroundingText surrounding = connection.getSurroundingText(128, 128, 0);
        if (surrounding != null) result.put("observedSurrounding", A11yEvidence.json("text", A11yEvidence.text(surrounding.getText()),
                "selectionStart", surrounding.getSelectionStart(), "selectionEnd", surrounding.getSelectionEnd(), "offset", surrounding.getOffset()));
    }

    private void emit(String name, JSONObject data) {
        emit(name, data, eventSink);
    }

    private void emit(String name, JSONObject data, Consumer<JSONObject> sink) {
        JSONObject event = A11yEvidence.stamp("a11y-event", name);
        try { event.put("data", data); } catch (Exception ignored) { /* Static JSON. */ }
        Log.i("AnyRemoteA11y", event.toString());
        if (sink != null) sink.accept(event); // Caller must enqueue without blocking the service thread.
    }
}
