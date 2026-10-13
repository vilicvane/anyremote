import AppKit
import ApplicationServices

// AppKit, the IPC owner, and all methods below share the main thread.
final class InputSession {
    private let log: (String, [String: Any]) -> Void
    private let notify: ([String: Any]) -> Void
    private var observers: [NSObjectProtocol] = []
    private var application: NSRunningApplication?
    private var windowID: UInt32?
    private var nextEpoch: UInt64 = 0
    private var epoch: UInt64?
    private var source: CGEventSource?
    private enum Routing: String { case pid, session }
    private var routing: Routing = .pid
    private var heldKeys = Set<CGKeyCode>()
    private var heldButtons: [Int: Int64] = [:]
    private var mouseEventNumber: Int64 = 0
    private var lastPoint: CGPoint?
    private var sawSessionResign = false
    private var targetTerminationObserved = false
    private var cleanupEpoch: UInt64?

    private var cleanupPending: Bool { epoch == nil && (!heldKeys.isEmpty || !heldButtons.isEmpty) }

    private static let bundles: Set<String> = [
        "com.apple.TextEdit", "com.apple.Safari", "dev.anyremote.research.MacFixture"
    ]
    private static let localRevocationReasons: Set<String> = [
        "session_return", "workspace_sleep", "target_terminated",
        "local_release_button", "post_event_permission_lost"
    ]
    private static let modifiers: [CGKeyCode: CGEventFlags] = [
        54: .maskCommand, 55: .maskCommand, 56: .maskShift, 60: .maskShift,
        58: .maskAlternate, 61: .maskAlternate, 59: .maskControl, 62: .maskControl,
        63: .maskSecondaryFn
    ]

    init(log: @escaping (String, [String: Any]) -> Void, notify: @escaping ([String: Any]) -> Void) {
        precondition(Thread.isMainThread)
        self.log = log
        self.notify = notify
        let center = NSWorkspace.shared.notificationCenter
        observers.append(center.addObserver(forName: NSWorkspace.sessionDidResignActiveNotification,
                                             object: nil, queue: .main) { [weak self] _ in
            guard let self = self else { return }
            self.sawSessionResign = true
            self.emit("input_session_resigned", self.snapshot())
        })
        observers.append(center.addObserver(forName: NSWorkspace.sessionDidBecomeActiveNotification,
                                             object: nil, queue: .main) { [weak self] _ in
            guard let self = self else { return }
            let returned = self.sawSessionResign
            self.sawSessionResign = false
            if returned { _ = self.release(reason: "session_return") }
            var state = self.snapshot()
            state["resign_previously_observed"] = returned
            self.emit("input_session_became_active", state)
        })
        observers.append(center.addObserver(forName: NSWorkspace.willSleepNotification,
                                             object: nil, queue: .main) { [weak self] _ in
            _ = self?.release(reason: "workspace_sleep")
        })
        observers.append(center.addObserver(forName: NSWorkspace.didTerminateApplicationNotification,
                                             object: nil, queue: .main) { [weak self] note in
            guard let self = self,
                  let stopped = note.userInfo?[NSWorkspace.applicationUserInfoKey] as? NSRunningApplication,
                  stopped.processIdentifier == self.application?.processIdentifier,
                  stopped.launchDate == self.application?.launchDate else { return }
            self.targetTerminationObserved = true
            _ = self.release(reason: "target_terminated")
        })
    }

    deinit {
        for observer in observers { NSWorkspace.shared.notificationCenter.removeObserver(observer) }
    }

    private func error(_ message: String, code: Int = 1) -> NSError {
        NSError(domain: "AnyRemoteBridge", code: code, userInfo: [NSLocalizedDescriptionKey: message])
    }

    private func emit(_ name: String, _ fields: [String: Any]) {
        log(name, fields)
        var event = fields
        event["event"] = name
        notify(event)
    }

    private func liveApplication() throws -> NSRunningApplication {
        guard !targetTerminationObserved, let bound = application, !bound.isTerminated,
              let current = NSRunningApplication(processIdentifier: bound.processIdentifier), !current.isTerminated,
              let bundle = bound.bundleIdentifier, Self.bundles.contains(bundle), current.bundleIdentifier == bundle,
              current.launchDate == bound.launchDate else {
            throw error("Bound target is no longer the same live allowed application", code: 2)
        }
        return bound
    }

    func bind(pid: Int32, windowID: UInt32?) throws {
        precondition(Thread.isMainThread)
        guard pid > 0, let target = NSRunningApplication(processIdentifier: pid), !target.isTerminated,
              let bundle = target.bundleIdentifier, Self.bundles.contains(bundle) else {
            throw error("Target must be live TextEdit, Safari, or MacFixture", code: 2)
        }

        if let windowID = windowID {
            let windows = CGWindowListCopyWindowInfo(.optionIncludingWindow, windowID) as? [[String: Any]] ?? []
            guard windowID != 0, windows.contains(where: {
                ($0[kCGWindowNumber as String] as? NSNumber)?.uint32Value == windowID &&
                ($0[kCGWindowOwnerPID as String] as? NSNumber)?.int32Value == pid
            }) else { throw error("windowID does not identify a visible-to-this-session window owned by target", code: 2) }
        }

        _ = release(reason: "target_rebind")
        guard !cleanupPending else { throw error("Previous target still has unposted release events; retry release before bind", code: 6) }
        application = target
        targetTerminationObserved = false
        self.windowID = windowID
        lastPoint = nil
        emit("input_target_bound", snapshot())
    }

    func claim(route: String = "pid") throws -> UInt64 {
        precondition(Thread.isMainThread)
        guard let nextRouting = Routing(rawValue: route) else { throw error("route must be pid or session") }
        _ = try liveApplication()
        guard CGPreflightPostEventAccess() else { throw error("Post-event permission is absent", code: 3) }
        _ = release(reason: "claim_replaced")
        guard !cleanupPending else { throw error("Previous control still has unposted release events; retry release before claim", code: 6) }
        guard nextEpoch < UInt64.max, let newSource = CGEventSource(stateID: .privateState) else {
            throw error("Cannot allocate an independent event source or epoch", code: 4)
        }
        nextEpoch += 1
        epoch = nextEpoch
        source = newSource
        routing = nextRouting
        emit("input_claimed", snapshot())
        return nextEpoch
    }

    private func flags(for keys: Set<CGKeyCode>) -> CGEventFlags {
        keys.reduce(into: CGEventFlags()) { flags, key in
            if let modifier = Self.modifiers[key] { flags.formUnion(modifier) }
        }
    }

    private func keyboardEvent(key: CGKeyCode, down: Bool, flags: CGEventFlags, isRepeat: Bool = false) throws -> CGEvent {
        guard let source = source,
              let event = CGEvent(keyboardEventSource: source, virtualKey: key, keyDown: down) else {
            throw error("Cannot create keyboard event", code: 4)
        }
        if Self.modifiers[key] != nil { event.type = .flagsChanged }
        event.flags = flags
        event.setIntegerValueField(.keyboardEventAutorepeat, value: isRepeat ? 1 : 0)
        return event
    }

    private func mouseEvent(action: String, button: Int, point: CGPoint, number: Int64) throws -> CGEvent {
        let type: CGEventType
        switch (action, button) {
        case ("down", 0): type = .leftMouseDown
        case ("down", 1): type = .rightMouseDown
        case ("down", _): type = .otherMouseDown
        case ("up", 0): type = .leftMouseUp
        case ("up", 1): type = .rightMouseUp
        case ("up", _): type = .otherMouseUp
        case ("drag", 0): type = .leftMouseDragged
        case ("drag", 1): type = .rightMouseDragged
        case ("drag", _): type = .otherMouseDragged
        default: type = .mouseMoved
        }
        guard let source = source, let mouseButton = CGMouseButton(rawValue: UInt32(button)),
              let event = CGEvent(mouseEventSource: source, mouseType: type,
                                  mouseCursorPosition: point, mouseButton: mouseButton) else {
            throw error("Cannot create mouse event", code: 4)
        }
        event.flags = flags(for: heldKeys)
        event.setIntegerValueField(.mouseEventNumber, value: number)
        event.setIntegerValueField(.mouseEventClickState, value: 1)
        event.setDoubleValueField(.mouseEventPressure, value: action == "down" || action == "drag" ? 1 : 0)
        return event
    }

    private func post(_ event: CGEvent, to targetPID: pid_t) {
        switch routing {
        case .pid: event.postToPid(targetPID)
        case .session: event.post(tap: .cgSessionEventTap)
        }
    }

    private func requireSessionTarget(_ target: NSRunningApplication) throws {
        let session = CGSessionCopyCurrentDictionary() as? [String: Any] ?? [:]
        guard session[kCGSessionOnConsoleKey as String] as? Bool == true,
              session[kCGSessionLoginDoneKey as String] as? Bool == true,
              NSWorkspace.shared.frontmostApplication?.processIdentifier == target.processIdentifier else {
            throw error("Session input requires the bound app in the foreground of the active logged-in console", code: 8)
        }
    }

    private func topVisibleWindow(at point: CGPoint, targetPID: pid_t) throws -> UInt32 {
        let options: CGWindowListOption = [.optionOnScreenOnly, .excludeDesktopElements]
        guard let windows = CGWindowListCopyWindowInfo(options, kCGNullWindowID) as? [[String: Any]] else {
            throw error("Cannot inspect the visible window order for session pointer input", code: 8)
        }
        // CG metadata gives bounds and stacking order, not ignoresMouseEvents or
        // per-pixel hit regions. An overlay is conservatively treated as covering.
        for window in windows {
            if (window[kCGWindowIsOnscreen as String] as? Bool) == false { continue }
            if let alpha = (window[kCGWindowAlpha as String] as? NSNumber)?.doubleValue,
               !alpha.isFinite || alpha <= 0 { continue }
            guard let rawBounds = window[kCGWindowBounds as String] as? [String: Any],
                  let bounds = CGRect(dictionaryRepresentation: rawBounds as CFDictionary),
                  bounds.contains(point) else { continue }
            guard (window[kCGWindowOwnerPID as String] as? NSNumber)?.int32Value == targetPID,
                  let identifier = window[kCGWindowNumber as String] as? NSNumber else {
                throw error("Session point is covered by another app or a non-target overlay", code: 8)
            }
            return identifier.uint32Value
        }
        throw error("Session point does not lie inside a visible target window", code: 8)
    }

    @discardableResult
    func release(reason: String) -> [String: Any] {
        precondition(Thread.isMainThread)
        let oldEpoch = epoch ?? cleanupEpoch
        let keys = heldKeys.sorted()
        let buttons = heldButtons.keys.sorted()
        // Invalidate ownership before cleanup or notifications can admit another command.
        epoch = nil
        let target = try? liveApplication()
        let targetGone = targetTerminationObserved || application?.isTerminated == true
        let permission = CGPreflightPostEventAccess()
        var postedKeys: [Int] = []
        var postedButtons: [Int] = []
        var failed = 0

        let targetGoneWithoutDelivery = targetGone && routing == .pid
        if targetGoneWithoutDelivery {
            // The target instance is known to have exited; never direct its old key-ups to a reused PID.
            heldKeys.removeAll()
            heldButtons.removeAll()
        } else if source != nil, permission, routing == .session || target != nil {
            // Session cleanup must release our global events even if the target
            // exited or the foreground app changed. The PID is unused on that route.
            let targetPID = target?.processIdentifier ?? 0
            // Release ordinary keys/buttons before modifiers, preserving the remaining owned flags.
            for key in keys where Self.modifiers[key] == nil {
                var nextKeys = heldKeys
                nextKeys.remove(key)
                do {
                    let event = try keyboardEvent(key: key, down: false, flags: flags(for: nextKeys))
                    post(event, to: targetPID)
                    heldKeys = nextKeys
                    postedKeys.append(Int(key))
                } catch { failed += 1 }
            }
            for button in buttons {
                if let point = lastPoint {
                    do {
                        let event = try mouseEvent(action: "up", button: button, point: point,
                                                   number: heldButtons[button] ?? 0)
                        post(event, to: targetPID)
                        heldButtons.removeValue(forKey: button)
                        postedButtons.append(button)
                    } catch { failed += 1 }
                } else { failed += 1 }
            }
            for key in keys where Self.modifiers[key] != nil {
                var nextKeys = heldKeys
                nextKeys.remove(key)
                do {
                    let event = try keyboardEvent(key: key, down: false, flags: flags(for: nextKeys))
                    post(event, to: targetPID)
                    heldKeys = nextKeys
                    postedKeys.append(Int(key))
                } catch { failed += 1 }
            }
        }

        if cleanupPending {
            cleanupEpoch = oldEpoch
        } else {
            cleanupEpoch = nil
            source = nil
            lastPoint = nil
        }
        let posted = postedKeys.count + postedButtons.count
        let result: [String: Any] = [
            "reason": reason, "epoch": oldEpoch.map { $0 as Any } ?? NSNull(), "owned": false,
            "target_pid": application?.processIdentifier ?? 0,
            "owned_keys_before": keys.map { Int($0) }, "owned_buttons_before": buttons,
            "posted_key_ups": postedKeys, "posted_button_ups": postedButtons,
            "pending_keys": heldKeys.sorted().map { Int($0) }, "pending_buttons": heldButtons.keys.sorted(),
            "posted": posted > 0, "posted_count": posted, "event_creation_failures": failed,
            "cleanup_pending": cleanupPending, "target_gone_no_delivery": targetGoneWithoutDelivery,
            "post_event_access": permission, "target_live": target != nil, "deliveryAck": false,
            "routing": routing.rawValue
        ]
        if oldEpoch != nil || !keys.isEmpty || !buttons.isEmpty || Self.localRevocationReasons.contains(reason) {
            emit("input_released", result)
        }
        return result
    }

    private func integer(_ request: [String: Any], _ name: String, range: ClosedRange<Int>) throws -> Int {
        guard let number = request[name] as? NSNumber, CFGetTypeID(number) != CFBooleanGetTypeID(),
              number.doubleValue.isFinite, number.doubleValue.rounded(.towardZero) == number.doubleValue,
              number.doubleValue >= Double(range.lowerBound), number.doubleValue <= Double(range.upperBound) else {
            throw error("\(name) must be an integer in \(range)")
        }
        return number.intValue
    }

    private func authorizedTarget(_ request: [String: Any]) throws -> (NSRunningApplication, UInt64) {
        precondition(Thread.isMainThread)
        let target = try liveApplication()
        guard let ownedEpoch = epoch, let requested = request["epoch"] as? NSNumber,
              CFGetTypeID(requested) != CFBooleanGetTypeID(), requested.stringValue == String(ownedEpoch) else {
            throw error("Input requires the current control epoch", code: 5)
        }
        guard CGPreflightPostEventAccess() else {
            _ = release(reason: "post_event_permission_lost")
            throw error("Post-event permission is absent", code: 3)
        }
        return (target, ownedEpoch)
    }

    @MainActor
    func activate(_ request: [String: Any]) async throws -> [String: Any] {
        precondition(Thread.isMainThread)
        guard request["op"] as? String == "activate" else { throw error("Expected activate op") }
        let (target, ownedEpoch) = try authorizedTarget(request)
        guard let applicationURL = target.bundleURL else { throw error("Bound application has no bundle URL", code: 2) }
        let targetPID = target.processIdentifier
        let targetLaunchDate = target.launchDate
        let configuration = NSWorkspace.OpenConfiguration()
        configuration.activates = true
        configuration.createsNewApplicationInstance = false
        configuration.addsToRecentItems = false
        configuration.promptsUserIfNeeded = false
        var result: [String: Any] = ["op": "activate", "epoch": ownedEpoch, "target_pid": targetPID,
                                     "activation_requested": true, "deliveryAck": false,
                                     "activation_api": "NSWorkspace.openApplication", "routing": routing.rawValue]
        log("input_activate_requested", result)
        let opened: NSRunningApplication
        do {
            opened = try await NSWorkspace.shared.openApplication(at: applicationURL, configuration: configuration)
        } catch let launchError {
            throw error("Application activation failed: \(launchError.localizedDescription)", code: 7)
        }
        // Opening cannot be cancelled. A local revocation during the await must not
        // turn this completion into renewed ownership or an accepted stale command.
        let (current, currentEpoch) = try authorizedTarget(request)
        guard currentEpoch == ownedEpoch, current.processIdentifier == targetPID,
              current.launchDate == targetLaunchDate, opened.processIdentifier == targetPID,
              opened.launchDate == targetLaunchDate, !opened.isTerminated else {
            throw error("Activation completed for a different application instance or control epoch", code: 7)
        }
        result["open_application_completed"] = true
        result["same_instance_verified"] = true
        result["frontmost_pid"] = NSWorkspace.shared.frontmostApplication?.processIdentifier ?? 0
        log("input_activate_completed", result)
        return result
    }

    func handle(_ request: [String: Any], globalPoint: CGPoint?) throws -> [String: Any] {
        precondition(Thread.isMainThread)
        let (target, ownedEpoch) = try authorizedTarget(request)
        guard let op = request["op"] as? String else { throw error("Missing input op") }
        if let point = globalPoint, !point.x.isFinite || !point.y.isFinite {
            throw error("Global point must be finite")
        }

        var details: [String: Any] = [:]
        let buttonUp = op == "pointer" && request["action"] as? String == "up"
        if routing == .session && !buttonUp {
            try requireSessionTarget(target)
            if op == "pointer" || op == "scroll" {
                guard let point = globalPoint ?? (op == "scroll" ? lastPoint : nil) else {
                    throw error("Session pointer input requires a mapped point")
                }
                details["point_window_id"] = try topVisibleWindow(at: point, targetPID: target.processIdentifier)
                details["point_check"] = "frontmost_visible_window_bounds"
            }
        }
        var events: [CGEvent] = []
        switch op {
        case "key":
            let key = CGKeyCode(try integer(request, "keycodeMac", range: 0...127))
            guard key != 57 else { throw error("Caps Lock latching is not implemented in this input experiment") }
            guard let downValue = request["down"] as? NSNumber, CFGetTypeID(downValue) == CFBooleanGetTypeID() else {
                throw error("down must be a Boolean")
            }
            let down = downValue.boolValue
            var isRepeat = false
            if let rawRepeat = request["repeat"] {
                guard let value = rawRepeat as? NSNumber, CFGetTypeID(value) == CFBooleanGetTypeID() else {
                    throw error("repeat must be a Boolean")
                }
                isRepeat = value.boolValue
                guard down || !isRepeat else { throw error("Key up cannot repeat") }
            }
            if isRepeat {
                guard down, heldKeys.contains(key), Self.modifiers[key] == nil else {
                    throw error("Repeated down requires an already owned non-modifier key")
                }
            } else {
                guard down ? !heldKeys.contains(key) : heldKeys.contains(key) else {
                    throw error(down ? "Duplicate key down" : "Key up has no matching owned down")
                }
            }
            var nextKeys = heldKeys
            if !isRepeat {
                if down { nextKeys.insert(key) } else { nextKeys.remove(key) }
            }
            events = [try keyboardEvent(key: key, down: down, flags: flags(for: nextKeys), isRepeat: isRepeat)]
            heldKeys = nextKeys
            details.merge(["keycodeMac": Int(key), "down": down]) { _, value in value }
            if down { details["repeat"] = isRepeat }
        case "text":
            guard heldKeys.isEmpty, heldButtons.isEmpty else {
                throw error("Text commit requires no owned key or mouse button held")
            }
            guard let text = request["text"] as? String, !text.isEmpty, text.utf16.count <= 64 else {
                throw error("text must contain 1...64 UTF-16 units")
            }
            let utf16 = Array(text.utf16)
            for down in [true, false] {
                let event = try keyboardEvent(key: 0, down: down, flags: [])
                event.keyboardSetUnicodeString(stringLength: utf16.count, unicodeString: utf16)
                events.append(event)
            }
            details.merge(["utf16_length": utf16.count, "semantics": "committed_text_not_composition"]) { _, value in value }
        case "pointer":
            let button = try integer(request, "button", range: 0...2)
            guard let action = request["action"] as? String, ["move", "down", "up"].contains(action) else {
                throw error("pointer requires move/down/up")
            }
            guard let point = globalPoint ?? (action == "up" ? lastPoint : nil) else {
                throw error("pointer requires a global point; owned up may reuse its last point")
            }
            var number = heldButtons[button] ?? 0
            var mouseAction = action
            if action == "down" {
                guard heldButtons[button] == nil else { throw error("Duplicate mouse button down") }
                guard mouseEventNumber < Int64.max else { throw error("Mouse event number exhausted") }
                number = mouseEventNumber + 1
            } else if action == "up" {
                guard heldButtons[button] != nil else { throw error("Mouse up has no matching owned down") }
            } else if !heldButtons.isEmpty {
                guard heldButtons[button] != nil else { throw error("Drag move must name a held button") }
                mouseAction = "drag"
            }
            events = [try mouseEvent(action: mouseAction, button: button, point: point, number: number)]
            if action == "down" { mouseEventNumber = number; heldButtons[button] = number }
            if action == "up" { heldButtons.removeValue(forKey: button) }
            lastPoint = point
            details.merge(["action": action, "event_action": mouseAction, "button": button,
                           "global_point": ["x": point.x, "y": point.y], "mouse_event_number": number]) { _, value in value }
        case "scroll":
            guard let dx = request["dx"] as? NSNumber, CFGetTypeID(dx) != CFBooleanGetTypeID(),
                  let dy = request["dy"] as? NSNumber, CFGetTypeID(dy) != CFBooleanGetTypeID(),
                  dx.doubleValue.isFinite, dy.doubleValue.isFinite,
                  abs(dx.doubleValue) <= 32767, abs(dy.doubleValue) <= 32767,
                  let point = globalPoint ?? lastPoint else {
                throw error("scroll requires finite pixel dx/dy within +/-32767 and a current/previous pointer point")
            }
            guard let source = source,
                  let event = CGEvent(scrollWheelEvent2Source: source, units: .pixel, wheelCount: 2,
                                      wheel1: Int32(dy.doubleValue.rounded()), wheel2: Int32(dx.doubleValue.rounded()), wheel3: 0) else {
                throw error("Cannot create scroll event", code: 4)
            }
            event.location = point
            event.flags = flags(for: heldKeys)
            event.setDoubleValueField(.scrollWheelEventFixedPtDeltaAxis1, value: dy.doubleValue)
            event.setDoubleValueField(.scrollWheelEventFixedPtDeltaAxis2, value: dx.doubleValue)
            event.setIntegerValueField(.scrollWheelEventPointDeltaAxis1, value: Int64(dy.doubleValue.rounded()))
            event.setIntegerValueField(.scrollWheelEventPointDeltaAxis2, value: Int64(dx.doubleValue.rounded()))
            event.setIntegerValueField(.scrollWheelEventIsContinuous, value: 1)
            let trackingMove = try mouseEvent(action: "move", button: 0, point: point, number: 0)
            events = [trackingMove, event]
            lastPoint = point
            details.merge(["dx": dx.doubleValue, "dy": dy.doubleValue, "units": "pixels",
                           "global_point": ["x": point.x, "y": point.y], "tracking_move_posted": true]) { _, value in value }
        default:
            throw error("Unknown input op: \(op)")
        }

        for event in events { post(event, to: target.processIdentifier) }
        details["op"] = op
        details["epoch"] = ownedEpoch
        details["target_pid"] = target.processIdentifier
        details["posted"] = true
        details["posted_count"] = events.count
        details["deliveryAck"] = false
        details["routing"] = routing.rawValue
        details["modifier_flags"] = flags(for: heldKeys).rawValue
        log("input_posted", details)
        return details
    }

    func snapshot() -> [String: Any] {
        precondition(Thread.isMainThread)
        var state: [String: Any] = [
            "epoch": epoch.map { $0 as Any } ?? NSNull(), "owned": epoch != nil,
            "target_pid": application?.processIdentifier ?? 0,
            "target_bundle_id": application?.bundleIdentifier ?? "",
            "window_id": windowID.map { $0 as Any } ?? NSNull(),
            "target_live": (try? liveApplication()) != nil,
            "held_keys": heldKeys.sorted().map { Int($0) }, "held_buttons": heldButtons.keys.sorted(),
            "modifier_flags": flags(for: heldKeys).rawValue,
            "frontmost_pid": NSWorkspace.shared.frontmostApplication?.processIdentifier ?? 0,
            "session_resign_observed": sawSessionResign,
            "cleanup_pending": cleanupPending, "cleanup_epoch": cleanupEpoch.map { $0 as Any } ?? NSNull(),
            "accessibility": AXIsProcessTrusted(), "post_event_access": CGPreflightPostEventAccess(),
            "routing": routing.rawValue, "deliveryAck": false
        ]
        if let session = CGSessionCopyCurrentDictionary() as? [String: Any] {
            state["on_console"] = session[kCGSessionOnConsoleKey as String]
            state["login_done"] = session[kCGSessionLoginDoneKey as String]
        }
        return state
    }

    func axSnapshot() -> [String: Any] {
        precondition(Thread.isMainThread)
        guard AXIsProcessTrusted() else { return ["error": "accessibility_permission_absent"] }
        do {
            let target = try liveApplication()
            return InputAXSnapshot(pid: target.processIdentifier).read()
        } catch {
            return ["error": error.localizedDescription]
        }
    }
}

// A diagnostic read with per-message and whole-traversal bounds; it never writes AX attributes.
private final class InputAXSnapshot {
    private let pid: pid_t
    private let deadline = ProcessInfo.processInfo.systemUptime + 0.3
    private var seen: [AXUIElement] = []
    private var truncation = Set<String>()
    private let maxNodes = 48
    private let maxDepth = 6
    private let maxChildren = 8

    init(pid: pid_t) { self.pid = pid }

    private func available() -> Bool {
        if ProcessInfo.processInfo.systemUptime >= deadline { truncation.insert("time_budget"); return false }
        return true
    }

    private func attribute(_ element: AXUIElement, _ name: String, errors: inout [String: Int32]) -> CFTypeRef? {
        guard available() else { return nil }
        var value: CFTypeRef?
        let status = AXUIElementCopyAttributeValue(element, name as CFString, &value)
        if status != .success { errors[name] = status.rawValue; return nil }
        return value
    }

    private func elements(_ element: AXUIElement, _ name: String, errors: inout [String: Int32]) -> [AXUIElement] {
        guard available() else { return [] }
        var count: CFIndex = 0
        var status = AXUIElementGetAttributeValueCount(element, name as CFString, &count)
        guard status == .success else { errors[name] = status.rawValue; return [] }
        if count > maxChildren { truncation.insert("children_limit") }
        guard count > 0, available() else { return [] }
        var value: CFArray?
        status = AXUIElementCopyAttributeValues(element, name as CFString, 0, min(count, maxChildren), &value)
        guard status == .success else { errors[name] = status.rawValue; return [] }
        return value as? [AXUIElement] ?? []
    }

    private func scalar(_ value: CFTypeRef) -> Any? {
        if let string = value as? String {
            if string.count > 1024 { truncation.insert("text_limit") }
            return String(string.prefix(1024))
        }
        if let number = value as? NSNumber { return number }
        guard CFGetTypeID(value) == AXValueGetTypeID() else { return nil }
        let ax = value as! AXValue
        switch AXValueGetType(ax) {
        case .cgPoint:
            var point = CGPoint.zero
            return AXValueGetValue(ax, .cgPoint, &point) ? ["x": point.x, "y": point.y] : nil
        case .cgSize:
            var size = CGSize.zero
            return AXValueGetValue(ax, .cgSize, &size) ? ["width": size.width, "height": size.height] : nil
        case .cfRange:
            var range = CFRange(location: 0, length: 0)
            return AXValueGetValue(ax, .cfRange, &range) ? ["location": range.location, "length": range.length] : nil
        default: return nil
        }
    }

    private func node(_ element: AXUIElement, depth: Int) -> [String: Any] {
        guard available() else { return ["truncated": "time_budget"] }
        var owner: pid_t = 0
        let ownerStatus = AXUIElementGetPid(element, &owner)
        guard ownerStatus == .success, owner == pid else {
            return ["skipped_element_pid": owner, "owner_query_error": ownerStatus.rawValue]
        }
        if seen.contains(where: { CFEqual($0, element) }) { return ["already_visited": true] }
        guard seen.count < maxNodes else { truncation.insert("node_limit"); return ["truncated": "node_limit"] }
        seen.append(element)
        AXUIElementSetMessagingTimeout(element, 0.04)
        var result: [String: Any] = [:]
        var errors: [String: Int32] = [:]
        for name in [kAXRoleAttribute, kAXSubroleAttribute, kAXTitleAttribute,
                     kAXPositionAttribute, kAXSizeAttribute, kAXFocusedAttribute] {
            if let value = attribute(element, name, errors: &errors), let output = scalar(value) { result[name] = output }
        }
        if result[kAXSubroleAttribute] as? String != "AXSecureTextField" {
            for name in [kAXValueAttribute, kAXSelectedTextAttribute, kAXSelectedTextRangeAttribute] {
                if let value = attribute(element, name, errors: &errors), let output = scalar(value) { result[name] = output }
            }
        } else { result["secure_text_omitted"] = true }
        if depth < maxDepth {
            result["children"] = elements(element, kAXChildrenAttribute, errors: &errors).map { node($0, depth: depth + 1) }
        } else { truncation.insert("depth_limit") }
        if !errors.isEmpty { result["attribute_errors"] = errors }
        return result
    }

    func read() -> [String: Any] {
        let app = AXUIElementCreateApplication(pid)
        AXUIElementSetMessagingTimeout(app, 0.04)
        var errors: [String: Int32] = [:]
        var result: [String: Any] = ["target_pid": pid, "message_timeout_seconds": 0.04,
                                    "traversal_budget_seconds": 0.3, "max_nodes": maxNodes,
                                    "max_depth": maxDepth, "max_children": maxChildren]
        if let focused = attribute(app, kAXFocusedUIElementAttribute, errors: &errors),
           CFGetTypeID(focused) == AXUIElementGetTypeID() {
            result["focused"] = node(focused as! AXUIElement, depth: 0)
        }
        result["windows"] = elements(app, kAXWindowsAttribute, errors: &errors).map { node($0, depth: 0) }
        result["attribute_errors"] = errors
        result["nodes_read"] = seen.count
        result["truncated"] = !truncation.isEmpty
        result["truncation_reasons"] = truncation.sorted()
        return result
    }
}
