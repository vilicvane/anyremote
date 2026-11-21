import AppKit
import ApplicationServices
import Foundation

// Build with the authorized GUI probe, then call on its main thread. The caller
// restores the original foreground app after this function returns.
// No page/window/AXValue/AXDescription text or dynamic menu titles are retained.
private let safariProbeKnownTitles: Set<String> = [
    "Apple", "苹果", "蘋果", "Safari", "File", "文件", "檔案", "Edit", "编辑", "編輯",
    "View", "显示", "顯示方式", "History", "历史记录", "歷史記錄", "Bookmarks", "书签", "書籤",
    "Window", "窗口", "視窗", "Help", "帮助", "輔助說明", "Develop", "开发", "開發",
    "Minimize", "最小化", "縮到最小", "Zoom", "缩放", "縮放", "Fill", "填充", "Center", "居中",
    "Move & Resize", "移动与调整大小", "Move & Resize Window", "Bring All to Front", "前置全部窗口",
    "將所有視窗移至最前", "Merge All Windows", "合并所有窗口", "合併所有視窗",
    "Show Previous Tab", "显示上一个标签页", "Show Next Tab", "显示下一个标签页",
    "Tile Window to Left of Screen", "Tile Window to Right of Screen", "Enter Full Screen", "Exit Full Screen"
]

private func safariProbeRead(_ element: AXUIElement, _ name: String) -> (AXError, CFTypeRef?) {
    var value: CFTypeRef?
    let error = AXUIElementCopyAttributeValue(element, name as CFString, &value)
    return (error, value)
}

private func safariProbeElement(_ value: CFTypeRef?) -> AXUIElement? {
    guard let value, CFGetTypeID(value) == AXUIElementGetTypeID() else { return nil }
    return unsafeBitCast(value, to: AXUIElement.self)
}

private func safariProbeChildren(_ element: AXUIElement) -> ([AXUIElement], [String: Any]) {
    var count = 0
    let countError = AXUIElementGetAttributeValueCount(element, "AXChildren" as CFString, &count)
    guard countError == .success else {
        return ([], ["count_status": countError.rawValue])
    }
    if count == 0 { return ([], ["count_status": 0, "count": 0, "read_status": 0]) }
    var array: CFArray?
    let error = AXUIElementCopyAttributeValues(element, "AXChildren" as CFString, 0, min(count, 256), &array)
    let children = (array as? [AXUIElement]) ?? []
    return (children, ["count_status": countError.rawValue, "count": count,
                       "read_status": error.rawValue, "returned": children.count, "truncated": count > 256])
}

private func safariProbeActions(_ element: AXUIElement) -> [String: Any] {
    var array: CFArray?
    let error = AXUIElementCopyActionNames(element, &array)
    let names = (array as? [String]) ?? []
    // AX action names are protocol identifiers, not localized user content.
    return ["status": error.rawValue, "names": names]
}

private func safariProbeFlags(_ element: AXUIElement) -> [String: Any] {
    var result: [String: Any] = [:]
    for name in ["AXEnabled", "AXSelected", "AXExpanded", "AXVisible", "AXFocused", "AXHidden"] {
        let (error, value) = safariProbeRead(element, name)
        var field: [String: Any] = ["status": error.rawValue]
        if let number = value as? NSNumber { field["value"] = number }
        result[name] = field
    }
    return result
}

private func safariProbeNode(_ element: AXUIElement, index: Int, shortcut: Bool) -> [String: Any] {
    let (titleError, titleValue) = safariProbeRead(element, "AXTitle")
    let title = titleValue as? String
    let (roleError, roleValue) = safariProbeRead(element, "AXRole")
    let role = roleValue as? String ?? ""
    var result: [String: Any] = ["index": index, "title_status": titleError.rawValue,
        "title": title.map { safariProbeKnownTitles.contains($0) ? $0 : "<redacted>" } ?? "<unavailable>",
        "role_status": roleError.rawValue, "role": role.hasPrefix("AX") ? role : "<unavailable>",
        "flags": safariProbeFlags(element), "actions": safariProbeActions(element),
        "children": safariProbeChildren(element).1]
    if shortcut {
        var keys: [String: Any] = [:]
        for name in ["AXMenuItemCmdChar", "AXMenuItemCmdVirtualKey", "AXMenuItemCmdGlyph", "AXMenuItemCmdModifiers", "AXMenuItemMarkChar"] {
            let (error, value) = safariProbeRead(element, name)
            var field: [String: Any] = ["status": error.rawValue]
            if let number = value as? NSNumber { field["value"] = number }
            else if let text = value as? String {
                // A shortcut/mark is at most one scalar; never keep arbitrary text.
                field["value"] = text.unicodeScalars.count <= 1 ? text : "<redacted>"
            }
            keys[name] = field
        }
        result["shortcut_and_mark"] = keys
    }
    return result
}

private func safariProbeWindowItem(_ app: AXUIElement) -> (AXUIElement?, [String: Any]) {
    let (error, value) = safariProbeRead(app, "AXMenuBar")
    guard let bar = safariProbeElement(value) else { return (nil, ["menu_bar_status": error.rawValue]) }
    let (children, counts) = safariProbeChildren(bar)
    var item: AXUIElement?
    for child in children {
        let title = safariProbeRead(child, "AXTitle").1 as? String
        if ["Window", "窗口", "視窗"].contains(title ?? "") { item = child; break }
    }
    return (item, ["menu_bar_status": error.rawValue, "menu_bar_flags": safariProbeFlags(bar),
                   "children": counts, "items": children.enumerated().map { safariProbeNode($0.element, index: $0.offset, shortcut: false) }])
}

private func safariProbeMenuSnapshot(_ item: AXUIElement) -> [String: Any] {
    let (children, counts) = safariProbeChildren(item)
    // Only the Window menu's immediate child menus/items. Never recurse into
    // History, recent windows, bookmarks, tab groups, or any dynamic submenu.
    let menus: [[String: Any]] = children.enumerated().map { index, child in
        var result = safariProbeNode(child, index: index, shortcut: true)
        if safariProbeRead(child, "AXRole").1 as? String == "AXMenu" {
            let (items, counts) = safariProbeChildren(child)
            result["children"] = counts
            result["items"] = items.enumerated().map { safariProbeNode($0.element, index: $0.offset, shortcut: true) }
        }
        return result
    }
    return ["window_item": safariProbeNode(item, index: 0, shortcut: false), "children": counts, "menus": menus]
}

private final class SafariProbeNotifications {
    var opened = 0
    var closed = 0
}

private func safariProbeCallback(_ observer: AXObserver, _ element: AXUIElement,
                                 _ notification: CFString, _ refcon: UnsafeMutableRawPointer?) {
    guard let refcon else { return }
    let state = Unmanaged<SafariProbeNotifications>.fromOpaque(refcon).takeUnretainedValue()
    if notification as String == "AXMenuOpened" { state.opened += 1 }
    if notification as String == "AXMenuClosed" { state.closed += 1 }
}

private func safariProbeWait(_ timeout: TimeInterval, until ready: () -> Bool) -> Bool {
    let deadline = Date().addingTimeInterval(timeout)
    repeat {
        if ready() { return true }
        RunLoop.current.run(until: Date().addingTimeInterval(0.02))
    } while Date() < deadline
    return ready()
}

private func safariProbeBool(_ element: AXUIElement, _ name: String) -> Bool? {
    safariProbeRead(element, name).1.flatMap { ($0 as? NSNumber)?.boolValue }
}

func runSafariProbe() -> [[String: Any]] {
    guard Thread.isMainThread else { return [["stage": "error", "error": "main_thread_required"]] }
    guard AXIsProcessTrusted() else { return [["stage": "error", "error": "accessibility_not_authorized"]] }
    guard let safari = NSRunningApplication.runningApplications(withBundleIdentifier: "com.apple.Safari").first else {
        return [["stage": "error", "error": "safari_not_running"]]
    }
    guard let pid = menuLabPID(safari) else { return [["stage":"error", "error":"no_unique_safari_pid"]] }
    let app = AXUIElementCreateApplication(pid)
    AXUIElementSetMessagingTimeout(app, 0.4)
    var rows: [[String: Any]] = []
    let wasForeground = menuLabFrontmost(safari, pid)
    let (backgroundItem, background) = safariProbeWindowItem(app)
    rows.append(["stage": "before_activation", "pid": pid, "safari_frontmost": wasForeground,
                 "background_read_verified": !wasForeground, "menu_bar": background])
    if let backgroundItem, !wasForeground {
        rows.append(["stage": "background_window_menu", "snapshot": safariProbeMenuSnapshot(backgroundItem)])
    }

    let activated = safari.activate(options: [])
    var foreground = safariProbeWait(1.0) { menuLabFrontmost(safari, pid) }
    var askedLaunchServices = false
    if !foreground, let url = safari.bundleURL {
        askedLaunchServices = true
        let config = NSWorkspace.OpenConfiguration()
        config.activates = true
        NSWorkspace.shared.openApplication(at: url, configuration: config) { _, _ in }
        foreground = safariProbeWait(2.0) { menuLabFrontmost(safari, pid) }
    }
    rows.append(["stage": "activate", "request_returned": activated, "launch_services_attempted": askedLaunchServices, "foreground_verified": foreground])
    guard foreground else { return rows }
    let (maybeItem, foregroundBar) = safariProbeWindowItem(app)
    rows.append(["stage": "foreground_menu_bar", "menu_bar": foregroundBar])
    guard let item = maybeItem else { rows.append(["stage": "error", "error": "window_menu_not_found_en_zh"]); return rows }

    let notifications = SafariProbeNotifications()
    var observer: AXObserver?
    let observerError = AXObserverCreate(pid, safariProbeCallback, &observer)
    var subscriptions: [[String: Any]] = []
    let refcon = Unmanaged.passUnretained(notifications).toOpaque()
    if let observer {
        for (target, element) in [("application", app), ("window_menu_item", item)] {
            for name in ["AXMenuOpened", "AXMenuClosed"] {
                let error = AXObserverAddNotification(observer, element, name as CFString, refcon)
                subscriptions.append(["target": target, "notification": name, "status": error.rawValue])
            }
        }
        CFRunLoopAddSource(CFRunLoopGetCurrent(), AXObserverGetRunLoopSource(observer), .defaultMode)
    }
    defer {
        if let observer { CFRunLoopRemoveSource(CFRunLoopGetCurrent(), AXObserverGetRunLoopSource(observer), .defaultMode) }
        withExtendedLifetime(notifications) {}
    }
    rows.append(["stage": "observer", "status": observerError.rawValue, "subscriptions": subscriptions])
    rows.append(["stage": "foreground_before_open", "snapshot": safariProbeMenuSnapshot(item)])
    guard menuLabFrontmost(safari, pid) else {
        rows.append(["stage": "error", "error": "foreground_changed_before_open"]); return rows
    }
    let press = AXUIElementPerformAction(item, "AXPress" as CFString)
    let openObserved = safariProbeWait(0.5) {
        notifications.opened > 0 || safariProbeBool(item, "AXExpanded") == true || safariProbeBool(item, "AXSelected") == true
    }
    let expandedWhenOpen = safariProbeBool(item, "AXExpanded")
    let selectedWhenOpen = safariProbeBool(item, "AXSelected")
    rows.append(["stage": "foreground_after_open", "press_status": press.rawValue,
                 "open_observed": openObserved, "opened_notifications": notifications.opened,
                 "snapshot": safariProbeMenuSnapshot(item)])

    let closeBaseline = notifications.closed
    var cancelResults: [[String: Any]] = []
    let menuChildren = safariProbeChildren(item).0.filter { safariProbeRead($0, "AXRole").1 as? String == "AXMenu" }
    // Cancel the menu itself first; never press a command in the menu.
    for (index, element) in (menuChildren + [item]).enumerated() {
        let error = AXUIElementPerformAction(element, "AXCancel" as CFString)
        cancelResults.append(["target_index": index, "status": error.rawValue])
        if error == .success { break }
    }
    func safariProbeClosed() -> Bool {
        if notifications.closed > closeBaseline { return true }
        if expandedWhenOpen == true && safariProbeBool(item, "AXExpanded") == false { return true }
        return selectedWhenOpen == true && safariProbeBool(item, "AXSelected") == false
    }
    var closed = safariProbeWait(0.35, until: safariProbeClosed)
    var escapePosted = false
    if !closed && openObserved && !cancelResults.contains(where: { ($0["status"] as? Int32) == 0 }) && menuLabFrontmost(safari, pid),
       let source = CGEventSource(stateID: .privateState),
       let down = CGEvent(keyboardEventSource: source, virtualKey: 53, keyDown: true),
       let up = CGEvent(keyboardEventSource: source, virtualKey: 53, keyDown: false) {
        down.flags = []; up.flags = []
        down.postToPid(pid); up.postToPid(pid)
        escapePosted = true
        closed = safariProbeWait(0.5, until: safariProbeClosed)
    }
    rows.append(["stage": "foreground_after_close", "cancel_results": cancelResults,
                 "escape_posted_to_safari_pid": escapePosted, "closed_observed": closed,
                 "closed_notifications": notifications.closed - closeBaseline,
                 "safari_frontmost": menuLabFrontmost(safari, pid),
                 "snapshot": safariProbeMenuSnapshot(item),
                 "note": closed ? "closure_observed" : "closure_unverified_not_claimed_success"])
    return rows
}
