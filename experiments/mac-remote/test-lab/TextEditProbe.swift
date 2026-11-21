import AppKit
import ApplicationServices

// Call on the main thread of the already-authorized containing process.
// No @main, subprocess, permission prompt, CGEvent, AppleScript, or clipboard use.
// The containing host supplies menuLabPID and menuLabFrontmost; never compare
// NSRunningApplication.processIdentifier values, which returned -1 on this host.
func runTextEditProbe() -> [[String: Any]] {
    guard Thread.isMainThread else {
        return [["event": "textedit_probe_error", "reason": "main_thread_required"]]
    }
    guard !TextEditMenuProbe.running else {
        return [["event": "textedit_probe_error", "reason": "probe_already_running"]]
    }
    TextEditMenuProbe.running = true
    defer { TextEditMenuProbe.running = false }
    return TextEditMenuProbe().run()
}

private final class TextEditOpenResult: @unchecked Sendable {
    private let lock = NSLock()
    private var completed = false
    private var app: NSRunningApplication?
    private var failure: String?

    func finish(_ app: NSRunningApplication?, _ error: Error?) {
        lock.lock()
        self.app = app
        self.failure = error.map { String(describing: ($0 as NSError).domain) + ":" + String(($0 as NSError).code) }
        completed = true
        lock.unlock()
    }

    func read() -> (Bool, NSRunningApplication?, String?) {
        lock.lock()
        defer { lock.unlock() }
        return (completed, app, failure)
    }
}

private final class TextEditMenuProbe {
    static var running = false // Only accessed on the containing app's main thread.
    private struct Document {
        let label: String
        let url: URL
        var window: AXUIElement?
    }
    private struct ProbeError: Error {
        let reason: String
    }

    private let runID = UUID().uuidString
    private var rows: [[String: Any]] = []
    private var documents: [Document] = []
    private var target: NSRunningApplication?
    private var targetPID: pid_t?
    private var targetLaunch: Date?
    private var appAX: AXUIElement?
    private var operationDeadline = ProcessInfo.processInfo.systemUptime + 45
    private var lateOpenPossible = false

    private func record(_ event: String, _ fields: [String: Any] = [:]) {
        var row = fields
        row["event"] = event
        row["run_id"] = runID
        row["uptime"] = ProcessInfo.processInfo.systemUptime
        row["timestamp_utc"] = ISO8601DateFormatter().string(from: Date())
        rows.append(row)
    }

    private func require(_ condition: Bool, _ reason: String) throws {
        if !condition { throw ProbeError(reason: reason) }
    }

    private func read(_ element: AXUIElement, _ name: String) -> CFTypeRef? {
        AXUIElementSetMessagingTimeout(element, 0.25)
        var value: CFTypeRef?
        return AXUIElementCopyAttributeValue(element, name as CFString, &value) == .success ? value : nil
    }

    private func element(_ object: CFTypeRef?) -> AXUIElement? {
        guard let object = object, CFGetTypeID(object) == AXUIElementGetTypeID() else { return nil }
        return object as! AXUIElement
    }

    private func children(_ object: AXUIElement, _ name: String = "AXChildren") throws -> [AXUIElement] {
        AXUIElementSetMessagingTimeout(object, 0.25)
        var count: CFIndex = 0
        let status = AXUIElementGetAttributeValueCount(object, name as CFString, &count)
        try require(status == .success && count >= 0 && count <= 128, "bounded_" + name + "_unavailable")
        if count == 0 { return [] }
        var result: CFArray?
        let copied = AXUIElementCopyAttributeValues(object, name as CFString, 0, count, &result)
        guard copied == .success, let values = result as? [AXUIElement], values.count == count else {
            throw ProbeError(reason: "copy_" + name + "_failed")
        }
        return values
    }

    private func wait(_ seconds: Double, _ condition: () throws -> Bool) throws {
        let end = min(operationDeadline, ProcessInfo.processInfo.systemUptime + seconds)
        while ProcessInfo.processInfo.systemUptime < end {
            if try condition() { return }
            // Bounded test synchronization, not a production polling service.
            RunLoop.current.run(until: Date(timeIntervalSinceNow: 0.025))
        }
        throw ProbeError(reason: "observation_deadline_expired")
    }

    private func verifyInstance() throws -> (NSRunningApplication, pid_t) {
        try require(AXIsProcessTrusted(), "accessibility_permission_missing_or_revoked")
        guard let app = target, let pid = targetPID, pid > 0, !app.isTerminated,
              app.bundleIdentifier == "com.apple.TextEdit", app.launchDate == targetLaunch,
              menuLabPID(app) == pid else {
            throw ProbeError(reason: "textedit_instance_changed")
        }
        return (app, pid)
    }

    private func documentMatches(_ window: AXUIElement, _ document: Document) -> Bool {
        // Never read document contents or log unrelated titles/URLs. A title alone
        // is insufficient; the AXDocument file URL must also match our own file.
        guard let title = read(window, "AXTitle") as? String,
              title == document.url.lastPathComponent || title == document.url.deletingPathExtension().lastPathComponent,
              let raw = read(window, "AXDocument") as? String,
              let url = URL(string: raw), url.isFileURL else { return false }
        return url.standardizedFileURL.resolvingSymlinksInPath() == document.url
    }

    private func findWindow(_ document: Document) throws -> AXUIElement? {
        let (_, targetPID) = try verifyInstance()
        guard let root = appAX else { throw ProbeError(reason: "missing_application_ax") }
        var matches: [AXUIElement] = []
        for window in try children(root, "AXWindows") {
            var pid: pid_t = 0
            if AXUIElementGetPid(window, &pid) == .success, pid == targetPID,
               documentMatches(window, document) { matches.append(window) }
        }
        try require(matches.count <= 1, "ambiguous_owned_document_window")
        return matches.first
    }

    private func focused(_ document: Document) throws {
        let (app, pid) = try verifyInstance()
        try require(menuLabFrontmost(app, pid),
                    "textedit_not_foreground")
        guard let root = appAX, let expected = document.window,
              let current = element(read(root, "AXFocusedWindow")),
              CFEqual(current, expected), documentMatches(current, document) else {
            throw ProbeError(reason: "focused_document_is_not_the_owned_test_window")
        }
        if let edited = read(current, "AXEdited") as? NSNumber {
            try require(!edited.boolValue, "owned_document_has_unsaved_edits")
        }
        let sheets = (try? children(current, "AXSheets")) ?? []
        try require(sheets.isEmpty, "owned_document_has_a_sheet")
    }

    private func open(_ index: Int) throws {
        guard let applicationURL = NSWorkspace.shared.urlForApplication(withBundleIdentifier: "com.apple.TextEdit") else {
            throw ProbeError(reason: "textedit_not_installed")
        }
        let configuration = NSWorkspace.OpenConfiguration()
        configuration.activates = true
        configuration.createsNewApplicationInstance = false
        configuration.addsToRecentItems = false
        configuration.promptsUserIfNeeded = false
        let completion = TextEditOpenResult()
        NSWorkspace.shared.open([documents[index].url], withApplicationAt: applicationURL,
                                configuration: configuration) { app, error in
            completion.finish(app, error)
        }
        do {
            try wait(8) { completion.read().0 }
        } catch {
            // NSWorkspace has no cancellation handle; do not claim late open is impossible.
            lateOpenPossible = true
            throw error
        }
        let (_, opened, failure) = completion.read()
        guard failure == nil, let app = opened, app.bundleIdentifier == "com.apple.TextEdit" else {
            throw ProbeError(reason: "open_owned_document_failed:" + (failure ?? "unknown"))
        }
        guard let pid = menuLabPID(app), pid > 0 else {
            throw ProbeError(reason: "positive_unique_textedit_pid_unavailable")
        }
        if target != nil {
            let (_, existingPID) = try verifyInstance()
            try require(existingPID == pid && targetLaunch == app.launchDate,
                        "open_returned_a_different_textedit_instance")
        } else {
            target = app
            targetPID = pid
            targetLaunch = app.launchDate
            appAX = AXUIElementCreateApplication(pid)
        }
        try wait(5) {
            if let window = try self.findWindow(self.documents[index]) {
                self.documents[index].window = window
                return true
            }
            return false
        }
        try focused(documents[index])
        record("owned_document_opened", ["document": documents[index].label,
                                         "filename": documents[index].url.lastPathComponent,
                                         "target_pid": pid])
    }

    private func focus(_ document: Document) throws {
        let (app, pid) = try verifyInstance()
        try require(menuLabFrontmost(app, pid),
                    "foreground_changed_do_not_reclaim_for_cleanup")
        guard let root = appAX, let saved = document.window,
              let current = try findWindow(document), CFEqual(saved, current) else {
            throw ProbeError(reason: "owned_window_identity_changed")
        }
        // Only our existing window is raised. Do not reopen a document as fallback.
        let raised = AXUIElementPerformAction(saved, "AXRaise" as CFString)
        let selected = AXUIElementSetAttributeValue(root, "AXFocusedWindow" as CFString, saved)
        record("owned_window_focus_requested", ["document": document.label,
                                                "raise_result": raised.rawValue,
                                                "focused_window_result": selected.rawValue])
        try wait(3) {
            guard let current = self.element(self.read(root, "AXFocusedWindow")) else { return false }
            return CFEqual(current, saved)
        }
        try focused(document)
    }

    private func canPress(_ node: AXUIElement) throws {
        let (_, targetPID) = try verifyInstance()
        var pid: pid_t = 0
        try require(AXUIElementGetPid(node, &pid) == .success && pid == targetPID,
                    "menu_element_not_owned_by_textedit")
        try require((read(node, "AXEnabled") as? NSNumber)?.boolValue == true, "menu_item_not_enabled")
        var names: CFArray?
        try require(AXUIElementCopyActionNames(node, &names) == .success
                    && (names as? [String] ?? []).contains("AXPress"), "menu_item_has_no_axpress")
    }

    private func closeByMenu(_ document: Document, cleanup: Bool, openFileMenu: Bool = true) throws {
        try focused(document)
        guard let root = appAX, let bar = element(read(root, "AXMenuBar")) else {
            throw ProbeError(reason: "ax_menu_bar_unavailable")
        }
        // Only top-level names are inspected. Never descend into Open Recent.
        let files = try children(bar).filter {
            ["File", "文件", "檔案"].contains(read($0, "AXTitle") as? String ?? "")
        }
        try require(files.count == 1, "file_menu_not_uniquely_identified_supported_locale")
        let file = files[0]
        if openFileMenu {
            try canPress(file)
            try focused(document)
            let opened = AXUIElementPerformAction(file, "AXPress" as CFString)
            record("file_menu_axpress", ["document": document.label, "cleanup": cleanup,
                                          "ax_result": opened.rawValue, "effect_verified": false])
            try require(opened == .success, "file_menu_axpress_failed")
        } else {
            let selected = read(file, "AXSelected") as? NSNumber
            try require(selected?.boolValue == false, "file_menu_not_confirmed_unselected")
            record("file_menu_initially_closed", ["document": document.label, "selected": false])
        }
        var closeItem: AXUIElement?
        try wait(2) {
            var matches: [AXUIElement] = []
            for menu in try self.children(file) where self.read(menu, "AXRole") as? String == "AXMenu" {
                for item in try self.children(menu) {
                    // Read shortcut metadata first; do not read other item titles.
                    guard let key = self.read(item, "AXMenuItemCmdChar") as? String, key.lowercased() == "w",
                          let modifiers = self.read(item, "AXMenuItemCmdModifiers") as? NSNumber,
                          modifiers.uint32Value == 0 else { continue } // Cmd, without Shift/Option/Control.
                    guard let title = self.read(item, "AXTitle") as? String,
                          ["Close", "关闭", "關閉"].contains(title) else { continue }
                    matches.append(item)
                }
            }
            try self.require(matches.count <= 1, "close_menu_item_ambiguous")
            closeItem = matches.first
            return closeItem != nil
        }
        guard let close = closeItem else { throw ProbeError(reason: "close_menu_item_missing") }
        try canPress(close)
        try focused(document) // Last guard immediately before this app-global menu action.
        let status = AXUIElementPerformAction(close, "AXPress" as CFString)
        record("close_menu_axpress", ["document": document.label, "cleanup": cleanup,
                                       "ax_result": status.rawValue, "effect_verified": false])
        try require(status == .success, "close_menu_axpress_failed_unknown_outcome")
        try wait(4) { try self.findWindow(document) == nil }
        record("owned_document_closed", ["document": document.label, "cleanup": cleanup,
                                          "effect_verified": true, "observed": "exact_owned_window_absent"])
    }

    func run() -> [[String: Any]] {
        record("textedit_probe_started", ["accessibility": AXIsProcessTrusted(),
                                            "caller_pid": ProcessInfo.processInfo.processIdentifier,
                                            "test": "two_saved_owned_documents_file_close_focus",
                                            "reads_document_text": false, "reads_clipboard": false])
        guard AXIsProcessTrusted() else {
            record("textedit_probe_error", ["reason": "authorize_the_containing_process_before_running"])
            return rows
        }
        var passed = false
        do {
            let directory = FileManager.default.temporaryDirectory.resolvingSymlinksInPath()
                .appendingPathComponent("AnyRemote-MenuTest-" + runID, isDirectory: true)
            try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: false,
                                                    attributes: [.posixPermissions: 0o700])
            for label in ["A", "B"] {
                let url = directory.appendingPathComponent("AnyRemote-MenuTest-" + runID + "-" + label + ".txt")
                try Data(("AnyRemote AX menu test " + label + "\nOwned temporary document.\n").utf8)
                    .write(to: url, options: .withoutOverwriting)
                documents.append(Document(label: label, url: url))
            }
            record("owned_files_created", ["directory": directory.path,
                                            "files": documents.map { $0.url.lastPathComponent }])
            try open(0)
            try open(1)
            guard let a = documents[0].window, let b = documents[1].window else {
                throw ProbeError(reason: "two_test_windows_not_available")
            }
            try require(!CFEqual(a, b) && (try findWindow(documents[0])) != nil,
                        "two_independent_test_windows_required_no_tab_preference_changes")
            record("two_independent_owned_windows_verified")

            // B was opened last. Intentionally select A before the first File>Close.
            try focus(documents[0])
            try closeByMenu(documents[0], cleanup: false, openFileMenu: false)
            guard let stillB = try findWindow(documents[1]), CFEqual(stillB, b) else {
                throw ProbeError(reason: "other_owned_window_not_preserved")
            }
            record("close_A_result", ["A_absent": true, "B_same_window_present": true])
            try focus(documents[1])
            try closeByMenu(documents[1], cleanup: false)
            record("close_B_result", ["A_absent": (try findWindow(documents[0])) == nil,
                                       "B_absent": true])
            passed = true
        } catch {
            let reason = (error as? ProbeError)?.reason ?? "temporary_file_operation_failed"
            record("textedit_probe_error", ["reason": reason])
        }

        // Cleanup is also ownership-checked File>Close; never quit TextEdit,
        // close an arbitrary front window, press a save dialog, or reopen a file.
        operationDeadline = ProcessInfo.processInfo.systemUptime + 12
        for document in documents {
            do {
                if document.window == nil {
                    record("owned_window_cleanup_not_attempted", ["document": document.label,
                        "reason": "no_verified_window_identity_do_not_guess"])
                    continue
                }
                if let saved = document.window, let current = try findWindow(document), CFEqual(saved, current) {
                    try focus(document)
                    try closeByMenu(document, cleanup: true)
                }
            } catch {
                record("owned_window_cleanup_pending", ["document": document.label,
                    "reason": (error as? ProbeError)?.reason ?? "cleanup_failed"])
            }
        }
        record("textedit_probe_finished", ["passed": passed,
            "late_open_possible": lateOpenPossible,
            "temporary_files_retained": documents.map { $0.url.path },
            "frontmost_restoration": "caller_responsibility",
            "scope": "AXPress result plus owned-window disappearance; not arbitrary-app/menu coverage"])
        return rows
    }
}
