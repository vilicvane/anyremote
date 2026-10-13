import AppKit
import CoreGraphics
import Foundation

struct Options {
    var outputDirectory: URL?
    var selfTestDuration: TimeInterval?
    var animationDuration: TimeInterval?

    init(arguments: [String]) throws {
        var index = 0

        while index < arguments.count {
            let option = arguments[index]

            if option == "--help" {
                print("""
                MacFixture [--output-dir PATH] [--self-test-duration SECONDS] [--animate-for SECONDS]
                JSONL events always go to stdout and optionally to a unique file in PATH.
                --self-test-duration terminates only this fixture after the given duration.
                --animate-for explicitly starts a bounded visual stimulus (maximum 60 seconds).
                """)
                exit(0)
            }

            guard index + 1 < arguments.count else {
                throw FixtureError.message("Missing value for \(option)")
            }

            let value = arguments[index + 1]

            switch option {
            case "--output-dir":
                outputDirectory = URL(fileURLWithPath: value, isDirectory: true)
            case "--self-test-duration", "--animate-for":
                guard let duration = Double(value), duration.isFinite, duration > 0 else {
                    throw FixtureError.message("\(option) requires a positive, finite number")
                }

                if option == "--self-test-duration" {
                    selfTestDuration = duration
                } else {
                    guard duration <= 60 else {
                        throw FixtureError.message("--animate-for must be at most 60 seconds")
                    }

                    animationDuration = duration
                }
            default:
                throw FixtureError.message("Unknown option: \(option)")
            }

            index += 2
        }
    }
}

enum FixtureError: Error {
    case message(String)
}

func reportError(_ error: Error) {
    FileHandle.standardError.write(Data("MacFixture: \(error)\n".utf8))
}

func rangeFields(_ range: NSRange) -> [String: Int] {
    ["location": range.location == NSNotFound ? -1 : range.location, "length": range.length]
}

final class EventLog {
    private var sequence = 0
    private let dateFormatter = ISO8601DateFormatter()
    private let output: FileHandle?
    let outputPath: String?

    init(outputDirectory: URL?) throws {
        dateFormatter.formatOptions = [.withInternetDateTime, .withFractionalSeconds]

        if let directory = outputDirectory {
            try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
            let file = directory.appendingPathComponent("fixture-events-\(UUID().uuidString).jsonl")

            guard FileManager.default.createFile(atPath: file.path, contents: nil) else {
                throw FixtureError.message("Cannot create event log: \(file.path)")
            }

            output = try FileHandle(forWritingTo: file)
            outputPath = file.path
        } else {
            output = nil
            outputPath = nil
        }
    }

    func emit(_ event: String, window: NSWindow? = nil, fields: [String: Any] = [:]) {
        sequence += 1
        var record = fields
        record["event"] = event
        record["sequence"] = sequence
        record["pid"] = ProcessInfo.processInfo.processIdentifier
        record["timestamp"] = dateFormatter.string(from: Date())
        record["uptime_seconds"] = ProcessInfo.processInfo.systemUptime

        if let window = window {
            let frame = window.frame
            record["window_number"] = window.windowNumber
            record["window_title"] = window.title
            record["frame"] = ["x": frame.origin.x, "y": frame.origin.y,
                               "width": frame.width, "height": frame.height]
            record["coordinate_system"] = "cocoa_screen_points_bottom_left"
            record["backing_scale_factor"] = window.backingScaleFactor
            record["is_key_window"] = window.isKeyWindow
            record["is_visible"] = window.isVisible
            record["is_miniaturized"] = window.isMiniaturized
        }

        do {
            var data = try JSONSerialization.data(withJSONObject: record, options: [.sortedKeys])
            data.append(0x0a)
            try FileHandle.standardOutput.write(contentsOf: data)
            try output?.write(contentsOf: data)
        } catch {
            reportError(error)
            exit(1)
        }
    }
}

final class FixtureTextView: NSTextView {
    let eventLog: EventLog
    private let ownedTextStorage: NSTextStorage

    init(eventLog: EventLog) {
        self.eventLog = eventLog
        let storage = NSTextStorage()
        let layout = NSLayoutManager()
        let container = NSTextContainer(size: NSSize(width: 650, height: CGFloat.greatestFiniteMagnitude))
        layout.addTextContainer(container)
        storage.addLayoutManager(layout)
        ownedTextStorage = storage
        // This designated initializer expects an existing text system. Passing nil
        // creates a view without storage/layout and does not make an editable fixture.
        super.init(frame: NSRect(x: 0, y: 0, width: 650, height: 300), textContainer: container)
    }

    required init?(coder: NSCoder) {
        fatalError("FixtureTextView is constructed programmatically")
    }

    private func plainText(_ value: Any) -> String {
        if let attributed = value as? NSAttributedString {
            return attributed.string
        }

        return value as? String ?? String(describing: value)
    }

    func logState(_ reason: String, firstResponderSucceeded: Bool? = nil) {
        var fields: [String: Any] = [
            "reason": reason,
            "view_frame": ["x": frame.minX, "y": frame.minY, "width": frame.width, "height": frame.height],
            "has_text_container": textContainer != nil,
            "has_layout_manager": layoutManager != nil,
            "has_text_storage": textStorage != nil,
            "storage_matches_owned_storage": textStorage === ownedTextStorage,
            "text_storage_utf16_length": textStorage?.length ?? -1,
            "is_editable": isEditable,
            "is_selectable": isSelectable,
            "accepts_first_responder": acceptsFirstResponder,
            "is_first_responder": window?.firstResponder === self,
            "first_responder_type": (window?.firstResponder).map { String(describing: type(of: $0)) } ?? "nil"
        ]

        if let succeeded = firstResponderSucceeded {
            fields["make_first_responder_succeeded"] = succeeded
        }

        if let scroll = enclosingScrollView {
            fields["scroll_content_size"] = ["width": scroll.contentSize.width, "height": scroll.contentSize.height]
        }

        eventLog.emit("text_view_state", window: window, fields: fields)
    }

    override func keyDown(with event: NSEvent) {
        logState("key_down")
        super.keyDown(with: event)
    }

    override func insertText(_ insertString: Any, replacementRange: NSRange) {
        super.insertText(insertString, replacementRange: replacementRange)
        eventLog.emit("insert_text", window: window, fields: [
            "text": plainText(insertString),
            "replacement_range": rangeFields(replacementRange),
            "selected_range": rangeFields(selectedRange())
        ])
    }

    override func setMarkedText(_ string: Any, selectedRange: NSRange, replacementRange: NSRange) {
        super.setMarkedText(string, selectedRange: selectedRange, replacementRange: replacementRange)
        eventLog.emit("set_marked_text", window: window, fields: [
            "text": plainText(string),
            "selected_range": rangeFields(selectedRange),
            "replacement_range": rangeFields(replacementRange),
            "marked_range": rangeFields(markedRange())
        ])
    }

    override func unmarkText() {
        super.unmarkText()
        eventLog.emit("unmark_text", window: window)
    }
}

final class ColorCanvas: NSView {
    var frameNumber = 0
    var stimulusIsRunning = false

    override var isOpaque: Bool { true }

    override func draw(_ dirtyRect: NSRect) {
        let hue = CGFloat(frameNumber % 180) / 180
        NSColor(calibratedHue: hue, saturation: 0.65, brightness: 0.70, alpha: 1).setFill()
        bounds.fill()

        let inset = bounds.insetBy(dx: 24, dy: 24)
        NSColor.white.setStroke()
        let border = NSBezierPath(rect: inset)
        border.lineWidth = 3
        border.stroke()

        let markerX = inset.minX + CGFloat(frameNumber % 100) / 100 * max(0, inset.width - 32)
        NSColor.black.setFill()
        NSRect(x: markerX, y: inset.midY - 16, width: 32, height: 32).fill()

        let status = stimulusIsRunning ? "RUNNING" : "STOPPED"
        let text = "AnyRemote capture fixture\nFrame \(frameNumber) · \(status)\nWindow \(window?.windowNumber ?? -1)"
        let paragraph = NSMutableParagraphStyle()
        paragraph.alignment = .center
        (text as NSString).draw(in: NSRect(x: 32, y: bounds.maxY - 132, width: bounds.width - 64, height: 100),
                               withAttributes: [.font: NSFont.monospacedSystemFont(ofSize: 20, weight: .medium),
                                                .foregroundColor: NSColor.white,
                                                .paragraphStyle: paragraph])
    }
}

final class FixtureDelegate: NSObject, NSApplicationDelegate, NSWindowDelegate, NSTextViewDelegate {
    private static let commandNotification = Notification.Name("dev.anyremote.research.MacFixture.command")
    private let options: Options
    private let eventLog: EventLog
    private var windows: [NSWindow] = []
    private var textViews: [Int: FixtureTextView] = [:]
    private var canvas: ColorCanvas?
    private var eventMonitor: Any?
    private var animationTimer: Timer?
    private var exitTimer: Timer?
    private var animationDeadline: TimeInterval = 0
    private var nextTextWindow = 1
    private var coverState: (textWindow: NSWindow, canvasWindow: NSWindow, previousFrame: NSRect)?
    private var displayMoveState: (window: NSWindow, previousFrame: NSRect,
                                   previousDisplayID: CGDirectDisplayID, targetDisplayID: CGDirectDisplayID)?
    private var displayRestoreTimer: Timer?

    init(options: Options, eventLog: EventLog) {
        self.options = options
        self.eventLog = eventLog
    }

    func applicationDidFinishLaunching(_ notification: Notification) {
        NSApp.setActivationPolicy(.regular)
        installMenu()
        installEventMonitor()
        DistributedNotificationCenter.default().addObserver(
            self, selector: #selector(handleCommand(_:)), name: Self.commandNotification,
            object: String(ProcessInfo.processInfo.processIdentifier), suspensionBehavior: .deliverImmediately)
        NotificationCenter.default.addObserver(
            self, selector: #selector(screenParametersChanged(_:)),
            name: NSApplication.didChangeScreenParametersNotification, object: nil)
        let textWindow = makeTextWindow()
        makeCanvasWindow()
        textWindow.makeKeyAndOrderFront(nil)
        NSApp.activate(ignoringOtherApps: true)
        eventLog.emit("fixture_ready", fields: [
            "bundle_identifier": Bundle.main.bundleIdentifier ?? "",
            "event_log_path": eventLog.outputPath ?? "stdout",
            "command_notification": Self.commandNotification.rawValue,
            "window_numbers": windows.map { $0.windowNumber }
        ])

        if let duration = options.animationDuration {
            startAnimation(duration: duration)
        }

        if let duration = options.selfTestDuration {
            // This one-shot deadline bounds the experiment and only terminates this app.
            exitTimer = Timer(timeInterval: duration, repeats: false) { [weak self] _ in
                self?.eventLog.emit("self_test_deadline")
                NSApp.terminate(nil)
            }
            RunLoop.main.add(exitTimer!, forMode: .common)
        }
    }

    func applicationDidBecomeActive(_ notification: Notification) {
        eventLog.emit("application_active")
    }

    func applicationDidResignActive(_ notification: Notification) {
        eventLog.emit("application_inactive")
    }

    func applicationDidHide(_ notification: Notification) {
        eventLog.emit("application_hidden")
    }

    func applicationDidUnhide(_ notification: Notification) {
        eventLog.emit("application_unhidden")
    }

    func applicationShouldTerminateAfterLastWindowClosed(_ sender: NSApplication) -> Bool { true }

    func applicationWillTerminate(_ notification: Notification) {
        restoreCanvasFrame(reason: "application_terminating")
        stopAnimation()
        exitTimer?.invalidate()
        DistributedNotificationCenter.default().removeObserver(self)
        NotificationCenter.default.removeObserver(self)

        if let monitor = eventMonitor {
            NSEvent.removeMonitor(monitor)
        }

        eventLog.emit("fixture_exit")
    }

    private func addMenuItem(_ menu: NSMenu, title: String, action: Selector, key: String = "") {
        let item = NSMenuItem(title: title, action: action, keyEquivalent: key)
        item.target = self
        menu.addItem(item)
    }

    private func installMenu() {
        let menuBar = NSMenu()
        let appMenu = NSMenu(title: "MacFixture")
        let appRoot = NSMenuItem()
        appRoot.submenu = appMenu
        menuBar.addItem(appRoot)
        addMenuItem(appMenu, title: "Hide MacFixture", action: #selector(hideApplication(_:)), key: "h")
        addMenuItem(appMenu, title: "Quit MacFixture", action: #selector(quit(_:)), key: "q")

        let testMenu = NSMenu(title: "Fixture")
        let testRoot = NSMenuItem(title: "Fixture", action: nil, keyEquivalent: "")
        testRoot.submenu = testMenu
        menuBar.addItem(testRoot)
        addMenuItem(testMenu, title: "New Text Window", action: #selector(newWindow(_:)), key: "n")
        addMenuItem(testMenu, title: "Show Modal Sheet", action: #selector(showSheet(_:)))
        addMenuItem(testMenu, title: "Animate for 5 Seconds", action: #selector(animate(_:)))
        addMenuItem(testMenu, title: "Stop Animation", action: #selector(stopAnimationAction(_:)))

        let editMenu = NSMenu(title: "Edit")
        let editRoot = NSMenuItem(title: "Edit", action: nil, keyEquivalent: "")
        editRoot.submenu = editMenu
        menuBar.addItem(editRoot)

        for (title, selector, key) in [("Cut", "cut:", "x"), ("Copy", "copy:", "c"),
                                       ("Paste", "paste:", "v"), ("Select All", "selectAll:", "a")] {
            editMenu.addItem(withTitle: title, action: Selector(selector), keyEquivalent: key)
        }

        NSApp.mainMenu = menuBar
    }

    private func installEventMonitor() {
        let eventMask: NSEvent.EventTypeMask = [.keyDown, .keyUp, .flagsChanged, .leftMouseDown,
            .leftMouseUp, .rightMouseDown, .rightMouseUp, .otherMouseDown, .otherMouseUp,
            .mouseMoved, .leftMouseDragged, .rightMouseDragged, .otherMouseDragged, .scrollWheel]

        // A local monitor observes events dispatched to this app only; no global input hook.
        eventMonitor = NSEvent.addLocalMonitorForEvents(matching: eventMask) { [weak self] event in
            var fields: [String: Any] = [
                "event_type": event.type.rawValue,
                "event_timestamp": event.timestamp,
                "modifier_flags": event.modifierFlags.rawValue,
                "location_in_window": ["x": event.locationInWindow.x, "y": event.locationInWindow.y]
            ]

            switch event.type {
            case .keyDown, .keyUp:
                fields["key_code"] = event.keyCode
                fields["characters"] = event.characters ?? ""
                fields["characters_ignoring_modifiers"] = event.charactersIgnoringModifiers ?? ""
                fields["is_repeat"] = event.isARepeat
            case .flagsChanged:
                fields["key_code"] = event.keyCode
            case .scrollWheel:
                fields["scrolling_delta_x"] = event.scrollingDeltaX
                fields["scrolling_delta_y"] = event.scrollingDeltaY
                fields["has_precise_scrolling_deltas"] = event.hasPreciseScrollingDeltas
                fields["phase"] = event.phase.rawValue
                fields["momentum_phase"] = event.momentumPhase.rawValue
            case .leftMouseDown, .leftMouseUp, .rightMouseDown, .rightMouseUp, .otherMouseDown, .otherMouseUp:
                fields["button_number"] = event.buttonNumber
                fields["click_count"] = event.clickCount
                fields["pressure"] = event.pressure
            default:
                fields["delta_x"] = event.deltaX
                fields["delta_y"] = event.deltaY
            }

            self?.eventLog.emit("input_event", window: event.window, fields: fields)
            return event
        }
    }

    private func makeWindow(title: String, offset: CGFloat) -> NSWindow {
        let screen = NSScreen.main?.visibleFrame ?? NSRect(x: 0, y: 0, width: 1440, height: 900)
        let width: CGFloat = 700
        let height: CGFloat = 480
        let frame = NSRect(x: screen.minX + min(40 + offset, max(0, screen.width - width)),
                           y: screen.minY + max(0, screen.height - height - 40 - offset / 4),
                           width: width, height: height)
        let window = NSWindow(contentRect: frame, styleMask: [.titled, .closable, .miniaturizable, .resizable],
                              backing: .buffered, defer: false)
        window.title = title
        window.identifier = NSUserInterfaceItemIdentifier(title)
        window.isReleasedWhenClosed = false
        window.acceptsMouseMovedEvents = true
        window.minSize = NSSize(width: 620, height: 320)
        window.delegate = self
        windows.append(window)
        return window
    }

    private func mount(content: NSView, in window: NSWindow, caption: String, includeAnimation: Bool) {
        let root = NSView()
        window.contentView = root
        let label = NSTextField(wrappingLabelWithString: caption)
        label.font = .systemFont(ofSize: 13)

        var actions: [(String, Selector)] = [
            ("Popup", #selector(showPopup(_:))), ("Sheet", #selector(showSheet(_:))),
            ("Minimize", #selector(minimizeWindow(_:))), ("Hide App", #selector(hideApplication(_:))),
            ("New Window", #selector(newWindow(_:)))
        ]

        if includeAnimation {
            actions.append(("Animate 5s", #selector(animate(_:))))
        }

        let buttons = actions.map { NSButton(title: $0.0, target: self, action: $0.1) }
        let toolbar = NSStackView(views: buttons)
        toolbar.orientation = .horizontal
        toolbar.spacing = 8

        let mountedViews: [NSView] = [label, toolbar, content]

        for view in mountedViews {
            view.translatesAutoresizingMaskIntoConstraints = false
            root.addSubview(view)
        }

        NSLayoutConstraint.activate([
            label.topAnchor.constraint(equalTo: root.topAnchor, constant: 12),
            label.leadingAnchor.constraint(equalTo: root.leadingAnchor, constant: 12),
            label.trailingAnchor.constraint(equalTo: root.trailingAnchor, constant: -12),
            toolbar.topAnchor.constraint(equalTo: label.bottomAnchor, constant: 10),
            toolbar.leadingAnchor.constraint(equalTo: root.leadingAnchor, constant: 12),
            toolbar.trailingAnchor.constraint(lessThanOrEqualTo: root.trailingAnchor, constant: -12),
            content.topAnchor.constraint(equalTo: toolbar.bottomAnchor, constant: 12),
            content.leadingAnchor.constraint(equalTo: root.leadingAnchor, constant: 12),
            content.trailingAnchor.constraint(equalTo: root.trailingAnchor, constant: -12),
            content.bottomAnchor.constraint(equalTo: root.bottomAnchor, constant: -12)
        ])
    }

    @discardableResult
    private func makeTextWindow() -> NSWindow {
        let number = nextTextWindow
        nextTextWindow += 1
        let window = makeWindow(title: "AnyRemote Fixture — Text \(number)", offset: CGFloat(number - 1) * 40)
        let textView = FixtureTextView(eventLog: eventLog)
        textView.isEditable = true
        textView.isSelectable = true
        textView.isRichText = false
        textView.font = .monospacedSystemFont(ofSize: 16, weight: .regular)
        textView.isVerticallyResizable = true
        textView.isHorizontallyResizable = false
        textView.maxSize = NSSize(width: CGFloat.greatestFiniteMagnitude, height: CGFloat.greatestFiniteMagnitude)
        textView.autoresizingMask = [.width]
        textView.textContainer?.widthTracksTextView = true
        textView.textContainerInset = NSSize(width: 8, height: 8)
        textView.delegate = self
        textView.setAccessibilityIdentifier("fixture-text-input-\(number)")

        let scroll = NSScrollView()
        scroll.borderType = .bezelBorder
        scroll.hasVerticalScroller = true
        scroll.documentView = textView
        mount(content: scroll, in: window,
              caption: "Native NSTextView. Type here to log this fixture's key, text and IME events. Do not type secrets.",
              includeAnimation: false)
        window.contentView?.layoutSubtreeIfNeeded()
        scroll.tile()
        textView.minSize = NSSize(width: 0, height: scroll.contentSize.height)
        textView.setFrameSize(scroll.contentSize)
        textViews[window.windowNumber] = textView
        window.makeKeyAndOrderFront(nil)
        let focused = window.makeFirstResponder(textView)
        textView.logState("window_created", firstResponderSucceeded: focused)
        eventLog.emit("window_created", window: window, fields: ["role": "text"])
        return window
    }

    private func makeCanvasWindow() {
        let window = makeWindow(title: "AnyRemote Fixture — Canvas", offset: 520)
        let view = ColorCanvas()
        view.setAccessibilityIdentifier("fixture-color-canvas")
        canvas = view
        mount(content: view, in: window,
              caption: "Capture target. Animation is an explicit, bounded test stimulus; it is not a product polling loop.",
              includeAnimation: true)
        window.orderFront(nil)
        eventLog.emit("window_created", window: window, fields: ["role": "canvas"])
    }

    private func targetWindow(_ sender: Any?) -> NSWindow? {
        (sender as? NSView)?.window ?? NSApp.keyWindow ?? windows.first
    }

    @objc private func newWindow(_ sender: Any?) { makeTextWindow() }
    @objc private func quit(_ sender: Any?) { NSApp.terminate(sender) }
    @objc private func hideApplication(_ sender: Any?) { NSApp.hide(sender) }
    @objc private func minimizeWindow(_ sender: Any?) { targetWindow(sender)?.miniaturize(sender) }
    @objc private func animate(_ sender: Any?) { startAnimation(duration: 5) }
    @objc private func stopAnimationAction(_ sender: Any?) { stopAnimation() }

    @objc private func handleCommand(_ notification: Notification) {
        guard let action = notification.userInfo?["action"] as? String else {
            eventLog.emit("command_rejected", fields: ["reason": "missing action"])
            return
        }

        let requestedNumber = (notification.userInfo?["window_number"] as? NSNumber)?.intValue
        let target: NSWindow?

        if let number = requestedNumber {
            target = windows.first { $0.windowNumber == number }

            guard target != nil else {
                eventLog.emit("command_rejected", fields: ["action": action, "reason": "unknown fixture window"])
                return
            }
        } else {
            target = action == "focus-text"
                ? windows.first { $0 !== canvas?.window }
                : canvas?.window ?? windows.first
        }

        eventLog.emit("command_received", window: target, fields: ["action": action])

        switch action {
        case "animate":
            let duration = (notification.userInfo?["duration"] as? NSNumber)?.doubleValue ?? 30

            guard duration.isFinite, duration > 0, duration <= 60 else {
                eventLog.emit("command_rejected", fields: ["action": action, "reason": "duration must be in (0, 60]"])
                return
            }

            startAnimation(duration: duration)
        case "stop-animation":
            stopAnimation()
        case "minimize":
            target?.miniaturize(nil)
        case "restore":
            target?.deminiaturize(nil)
            target?.orderFront(nil)
        case "hide":
            NSApp.hide(nil)
        case "show":
            NSApp.unhide(nil)
            target?.makeKeyAndOrderFront(nil)
            NSApp.activate(ignoringOtherApps: true)
        case "focus", "focus-text", "focus-canvas":
            let focusWindow: NSWindow?

            if action == "focus-text" {
                focusWindow = windows.first { $0 !== canvas?.window }
            } else if action == "focus-canvas" {
                focusWindow = canvas?.window
            } else {
                focusWindow = target
            }

            guard let window = focusWindow else {
                eventLog.emit("command_rejected", fields: ["action": action, "reason": "focus window unavailable"])
                return
            }

            NSApp.unhide(nil)
            window.deminiaturize(nil)
            window.makeKeyAndOrderFront(nil)
            NSApp.activate(ignoringOtherApps: true)

            if let textView = textViews[window.windowNumber] {
                let focused = window.makeFirstResponder(textView)
                textView.logState("focus_command", firstResponderSucceeded: focused)
            }
        case "sheet":
            showSheet(target?.contentView)
        case "close-sheet":
            if let target = target, let sheet = target.attachedSheet {
                target.endSheet(sheet, returnCode: .cancel)
                sheet.orderOut(nil)
            }
        case "cover":
            coverCanvas()
        case "uncover":
            uncoverCanvas()
        case "move-to-display":
            moveCanvasToDisplay(notification.userInfo ?? [:], target: target)
        case "restore-frame":
            guard let window = canvas?.window, target === window, displayMoveState != nil else {
                eventLog.emit("command_rejected", fields: ["action": action, "reason": "no active canvas display move"])
                return
            }

            restoreCanvasFrame(reason: "restore_frame_command")
        case "open-window":
            makeTextWindow()
        case "quit":
            NSApp.terminate(nil)
        default:
            eventLog.emit("command_rejected", fields: ["action": action, "reason": "unknown action"])
        }
    }

    private func coverCanvas() {
        guard displayMoveState == nil else {
            eventLog.emit("command_rejected", fields: ["action": "cover", "reason": "canvas display move active"])
            return
        }

        guard coverState == nil else {
            eventLog.emit("command_rejected", fields: ["action": "cover", "reason": "cover already active"])
            return
        }

        guard let canvasWindow = canvas?.window,
              let textWindow = windows.first(where: { $0 !== canvasWindow }) else {
            eventLog.emit("command_rejected", fields: ["action": "cover", "reason": "canvas and text windows required"])
            return
        }

        let previousFrame = textWindow.frame
        coverState = (textWindow, canvasWindow, previousFrame)
        NSApp.unhide(nil)
        canvasWindow.deminiaturize(nil)
        canvasWindow.orderFront(nil)
        textWindow.deminiaturize(nil)
        textWindow.setFrame(canvasWindow.frame, display: true, animate: false)
        textWindow.makeKeyAndOrderFront(nil)
        NSApp.activate(ignoringOtherApps: true)
        eventLog.emit("canvas_covered", window: textWindow, fields: [
            "text_window_number": textWindow.windowNumber,
            "canvas_window_number": canvasWindow.windowNumber,
            "text_previous_frame": ["x": previousFrame.minX, "y": previousFrame.minY,
                                    "width": previousFrame.width, "height": previousFrame.height],
            "text_frame_contains_canvas_frame": textWindow.frame.contains(canvasWindow.frame)
        ])
    }

    private func uncoverCanvas() {
        guard let state = coverState else {
            eventLog.emit("command_rejected", fields: ["action": "uncover", "reason": "cover not active"])
            return
        }

        coverState = nil
        state.textWindow.setFrame(state.previousFrame, display: true, animate: false)
        eventLog.emit("canvas_uncovered", window: state.textWindow, fields: [
            "text_window_number": state.textWindow.windowNumber,
            "canvas_window_number": state.canvasWindow.windowNumber,
            "text_frame_restored": state.textWindow.frame == state.previousFrame
        ])
    }

    private func displayID(for screen: NSScreen?) -> CGDirectDisplayID? {
        (screen?.deviceDescription[NSDeviceDescriptionKey("NSScreenNumber")] as? NSNumber)?.uint32Value
    }

    private func frameFields(_ frame: NSRect) -> [String: CGFloat] {
        ["x": frame.minX, "y": frame.minY, "width": frame.width, "height": frame.height]
    }

    private func moveCanvasToDisplay(_ userInfo: [AnyHashable: Any], target: NSWindow?) {
        func reject(_ reason: String) {
            eventLog.emit("command_rejected", window: target,
                          fields: ["action": "move-to-display", "reason": reason])
        }

        guard let window = canvas?.window, target === window else {
            reject("only the fixture canvas can move to a display")
            return
        }

        guard displayMoveState == nil, coverState == nil else {
            reject("a canvas display move or cover is already active")
            return
        }

        guard window.isVisible, !window.isMiniaturized, !NSApp.isHidden, window.attachedSheet == nil else {
            reject("canvas must be visible, restored, and without a sheet")
            return
        }

        guard let number = userInfo["display_id"] as? NSNumber else {
            reject("display_id must be an explicit numeric CGDirectDisplayID")
            return
        }

        let numericID = number.doubleValue
        guard numericID.isFinite, numericID > 0, numericID <= Double(UInt32.max),
              numericID.rounded(.towardZero) == numericID else {
            reject("display_id must be a positive UInt32 integer")
            return
        }

        let targetID = CGDirectDisplayID(numericID)
        guard targetID != CGMainDisplayID(), CGDisplayIsOnline(targetID) != 0,
              CGDisplayIsActive(targetID) != 0,
              let targetScreen = NSScreen.screens.first(where: { displayID(for: $0) == targetID }) else {
            reject("target display must be online, active, non-main, and present in NSScreen")
            return
        }

        guard let previousID = displayID(for: window.screen), previousID != targetID else {
            reject("canvas must currently belong to a different known display")
            return
        }

        if let value = userInfo["duration"], !(value is NSNumber) {
            reject("duration must be numeric")
            return
        }

        let duration = (userInfo["duration"] as? NSNumber)?.doubleValue ?? 30
        guard duration.isFinite, duration > 0, duration <= 60 else {
            reject("duration must be in (0, 60]")
            return
        }

        let previousFrame = window.frame
        let bounds = targetScreen.visibleFrame
        guard previousFrame.width <= bounds.width, previousFrame.height <= bounds.height else {
            reject("target visible frame cannot contain the unchanged canvas size")
            return
        }

        let requestedFrame = NSRect(x: bounds.midX - previousFrame.width / 2,
                                    y: bounds.midY - previousFrame.height / 2,
                                    width: previousFrame.width, height: previousFrame.height)
        displayMoveState = (window, previousFrame, previousID, targetID)
        let restoreDeadline = ProcessInfo.processInfo.systemUptime + duration
        // The deadline only restores this experiment's window; it does not drive product input or capture.
        displayRestoreTimer = Timer(timeInterval: duration, repeats: false) { [weak self] _ in
            self?.restoreCanvasFrame(reason: "display_move_deadline")
        }
        RunLoop.main.add(displayRestoreTimer!, forMode: .common)
        window.setFrame(requestedFrame, display: true, animate: false)
        guard displayMoveState != nil else {
            reject("display layout changed during the move; canvas restoration was triggered")
            return
        }

        let actualID = displayID(for: window.screen)
        let moved = actualID == targetID && bounds.contains(window.frame) && window.frame.size == previousFrame.size
        eventLog.emit("canvas_moved_to_display", window: window, fields: [
            "previous_display_id": previousID, "target_display_id": targetID,
            "actual_display_id": actualID ?? 0, "main_display_id": CGMainDisplayID(),
            "previous_frame": frameFields(previousFrame), "requested_frame": frameFields(requestedFrame),
            "target_visible_frame": frameFields(bounds), "duration": duration,
            "restore_deadline_uptime": restoreDeadline,
            "requested_frame_matched": window.frame == requestedFrame, "move_verified": moved
        ])

        if !moved {
            restoreCanvasFrame(reason: "move_verification_failed")
        }
    }

    private func restoreCanvasFrame(reason: String) {
        guard let state = displayMoveState else { return }
        displayMoveState = nil
        displayRestoreTimer?.invalidate()
        displayRestoreTimer = nil
        let screens = NSScreen.screens
        let sourceScreen = screens.first { displayID(for: $0) == state.previousDisplayID }
        let restoreScreen = sourceScreen ?? screens.first { displayID(for: $0) == CGMainDisplayID() } ?? screens.first
        // Preserve the exact old frame when possible; constrain it if the original display's layout changed.
        let restoreFrame = restoreScreen.map {
            $0.visibleFrame.contains(state.previousFrame)
                ? state.previousFrame : state.window.constrainFrameRect(state.previousFrame, to: $0)
        } ?? state.previousFrame
        state.window.setFrame(restoreFrame, display: true, animate: false)
        eventLog.emit("canvas_frame_restored", window: state.window, fields: [
            "reason": reason, "previous_display_id": state.previousDisplayID,
            "target_display_id": state.targetDisplayID,
            "actual_display_id": displayID(for: state.window.screen) ?? 0,
            "source_display_present": sourceScreen != nil,
            "previous_frame": frameFields(state.previousFrame), "requested_frame": frameFields(restoreFrame),
            "exact_previous_frame_restored": state.window.frame == state.previousFrame,
            "requested_frame_restored": state.window.frame == restoreFrame
        ])
    }

    @objc private func screenParametersChanged(_ notification: Notification) {
        guard let state = displayMoveState else { return }
        eventLog.emit("display_layout_changed", window: state.window, fields: [
            "target_display_id": state.targetDisplayID,
            "target_display_online": CGDisplayIsOnline(state.targetDisplayID) != 0,
            "display_ids": NSScreen.screens.compactMap { displayID(for: $0) }
        ])
        restoreCanvasFrame(reason: "screen_parameters_changed")
    }

    @objc private func showPopup(_ sender: NSButton) {
        let menu = NSMenu(title: "Fixture popup")
        addMenuItem(menu, title: "Choice A", action: #selector(popupChoice(_:)))
        addMenuItem(menu, title: "Choice B", action: #selector(popupChoice(_:)))
        eventLog.emit("popup_opened", window: sender.window)
        menu.popUp(positioning: nil, at: NSPoint(x: 0, y: sender.bounds.maxY), in: sender)
        eventLog.emit("popup_closed", window: sender.window)
    }

    @objc private func popupChoice(_ sender: NSMenuItem) {
        eventLog.emit("popup_choice", window: NSApp.keyWindow, fields: ["choice": sender.title])
    }

    @objc private func showSheet(_ sender: Any?) {
        guard let window = targetWindow(sender), window.attachedSheet == nil else { return }
        let alert = NSAlert()
        alert.messageText = "AnyRemote fixture modal sheet"
        alert.informativeText = "This sheet belongs only to the fixture. Choose either button to return to its parent window."
        alert.addButton(withTitle: "Accept")
        alert.addButton(withTitle: "Cancel")
        eventLog.emit("sheet_opened", window: window)
        alert.beginSheetModal(for: window) { [weak self] response in
            self?.eventLog.emit("sheet_closed", window: window, fields: ["response": response.rawValue])
        }
        eventLog.emit("sheet_window", window: alert.window, fields: ["parent_window_number": window.windowNumber])
    }

    private func startAnimation(duration: TimeInterval) {
        guard let canvas = canvas, let window = canvas.window else { return }
        stopAnimation()
        canvas.stimulusIsRunning = true
        animationDeadline = ProcessInfo.processInfo.systemUptime + duration
        eventLog.emit("stimulus_started", window: window, fields: ["duration_seconds": duration, "target_hz": 30])

        // The timer deliberately generates changing pixels for a bounded capture experiment.
        // It does not observe remote state, batch input, or implement a transport polling loop.
        animationTimer = Timer(timeInterval: 1.0 / 30.0, repeats: true) { [weak self] _ in
            guard let self = self, let canvas = self.canvas else { return }

            if ProcessInfo.processInfo.systemUptime >= self.animationDeadline {
                self.stopAnimation()
                return
            }

            canvas.frameNumber += 1
            canvas.needsDisplay = true
            self.eventLog.emit("stimulus_frame", window: canvas.window, fields: ["frame_number": canvas.frameNumber])
        }
        RunLoop.main.add(animationTimer!, forMode: .common)
    }

    private func stopAnimation() {
        guard let timer = animationTimer else { return }
        timer.invalidate()
        animationTimer = nil
        canvas?.stimulusIsRunning = false
        canvas?.needsDisplay = true
        eventLog.emit("stimulus_stopped", window: canvas?.window, fields: ["frame_number": canvas?.frameNumber ?? 0])
    }

    func textDidChange(_ notification: Notification) {
        guard let view = notification.object as? NSTextView else { return }
        eventLog.emit("text_changed", window: view.window, fields: ["utf16_length": view.string.utf16.count])
    }

    private func logWindow(_ event: String, _ notification: Notification) {
        eventLog.emit(event, window: notification.object as? NSWindow)
    }

    func windowDidBecomeKey(_ notification: Notification) { logWindow("window_became_key", notification) }
    func windowDidResignKey(_ notification: Notification) { logWindow("window_resigned_key", notification) }
    func windowDidMove(_ notification: Notification) { logWindow("window_moved", notification) }
    func windowDidResize(_ notification: Notification) { logWindow("window_resized", notification) }
    func windowDidMiniaturize(_ notification: Notification) { logWindow("window_minimized", notification) }
    func windowDidDeminiaturize(_ notification: Notification) { logWindow("window_restored", notification) }
    func windowDidChangeBackingProperties(_ notification: Notification) { logWindow("window_backing_changed", notification) }
    func windowDidChangeScreen(_ notification: Notification) {
        let window = notification.object as? NSWindow
        eventLog.emit("window_screen_changed", window: window,
                      fields: ["display_id": displayID(for: window?.screen) ?? 0])
    }

    func windowWillClose(_ notification: Notification) {
        logWindow("window_closed", notification)
        guard let window = notification.object as? NSWindow else { return }

        if let state = coverState, window === state.textWindow || window === state.canvasWindow {
            uncoverCanvas()
        }

        if canvas?.window === window {
            restoreCanvasFrame(reason: "canvas_closing")
            stopAnimation()
            canvas = nil
        }

        windows.removeAll { $0 === window }
        textViews.removeValue(forKey: window.windowNumber)
    }
}

do {
    let options = try Options(arguments: Array(CommandLine.arguments.dropFirst()))
    let eventLog = try EventLog(outputDirectory: options.outputDirectory)
    let delegate = FixtureDelegate(options: options, eventLog: eventLog)
    let app = NSApplication.shared
    app.delegate = delegate
    app.run()
} catch {
    reportError(error)
    exit(1)
}
