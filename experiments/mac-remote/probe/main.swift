import AppKit
import ApplicationServices
import CoreImage
import ScreenCaptureKit

// A bounded native API experiment, not a product backend.
let arguments = CommandLine.arguments
func argument(_ name: String, default fallback: String = "") -> String {
    guard let index = arguments.firstIndex(of: name), index + 1 < arguments.count else { return fallback }
    return arguments[index + 1]
}
let mode = argument("--mode", default: "permissions")
let outputDirectory = URL(fileURLWithPath: argument("--output-dir", default: NSTemporaryDirectory() + "anyremote-mac-probe"))
try FileManager.default.createDirectory(at: outputDirectory, withIntermediateDirectories: true)
let preferredLogURL = outputDirectory.appendingPathComponent("probe.jsonl")
let logURL = FileManager.default.fileExists(atPath: preferredLogURL.path)
    ? outputDirectory.appendingPathComponent("probe-\(UUID().uuidString).jsonl") : preferredLogURL
FileManager.default.createFile(atPath: logURL.path, contents: nil)
let logFile = try FileHandle(forWritingTo: logURL)
let logLock = NSLock()
func record(_ event: String, _ fields: [String: Any] = [:]) {
    var value = fields
    value["event"] = event
    value["uptime"] = ProcessInfo.processInfo.systemUptime
    value["pid"] = ProcessInfo.processInfo.processIdentifier
    guard let data = try? JSONSerialization.data(withJSONObject: value, options: [.sortedKeys]) else { return }
    logLock.lock()
    defer { logLock.unlock() }
    logFile.write(data)
    logFile.write(Data([10]))
}
func permissions() -> [String: Any] {
    return ["screenCapture": CGPreflightScreenCaptureAccess(), "accessibility": AXIsProcessTrusted(),
            "postEvent": CGPreflightPostEventAccess()]
}
func sessionState() -> [String: Any] {
    let session = CGSessionCopyCurrentDictionary() as? [String: Any] ?? [:]
    var result: [String: Any] = ["permissions": permissions()]
    for key in [kCGSessionOnConsoleKey as String, kCGSessionLoginDoneKey as String, kCGSessionUserIDKey as String] {
        if let value = session[key] { result[key] = value }
    }
    result["screens"] = NSScreen.screens.map { screen in
        ["width": screen.frame.width, "height": screen.frame.height, "scale": screen.backingScaleFactor]
    }
    return result
}
func finish(_ code: Int32 = 0) {
    record("exit", ["code": code])
    try? logFile.synchronize()
    exit(code)
}
func fixtureApplication() throws -> NSRunningApplication {
    guard let pid = Int32(argument("--target-pid")),
          let application = NSRunningApplication(processIdentifier: pid),
          application.bundleIdentifier == "dev.anyremote.research.MacFixture" else {
        throw NSError(domain: "AnyRemoteProbe", code: 1, userInfo: [NSLocalizedDescriptionKey: "Target must be the live AnyRemote fixture PID"])
    }
    return application
}
func fixtureCommand(_ action: String, application: NSRunningApplication) {
    DistributedNotificationCenter.default().postNotificationName(
        NSNotification.Name("dev.anyremote.research.MacFixture.command"),
        object: String(application.processIdentifier), userInfo: ["action": action], deliverImmediately: true)
    record("fixture_command", ["action": action, "targetPid": application.processIdentifier])
}

final class Capture: NSObject, SCStreamOutput, SCStreamDelegate {
    let queue = DispatchQueue(label: "dev.anyremote.research.capture")
    var stream: SCStream?
    var completeFrames = 0
    var statuses: [String: Int] = [:]
    var lastHash: UInt64?
    var changedFrames = 0
    var firstTime: Double?
    var lastTime: Double?
    var firstPTS: Double?
    var lastPTS: Double?
    var streamError: String?

    func stream(_ stream: SCStream, didStopWithError error: Error) {
        record("stream_error", ["error": String(describing: error)])
        queue.async { self.streamError = String(describing: error) }
    }

    func stream(_ stream: SCStream, didOutputSampleBuffer sampleBuffer: CMSampleBuffer, of type: SCStreamOutputType) {
        guard type == .screen else { return }
        let attachments = CMSampleBufferGetSampleAttachmentsArray(sampleBuffer, createIfNecessary: false) as? [[SCStreamFrameInfo: Any]]
        let status = attachments?.first?[.status] as? Int ?? -1
        statuses[String(status), default: 0] += 1
        if status != SCFrameStatus.complete.rawValue {
            record("frame_status", ["status": status])
        }
        guard status == SCFrameStatus.complete.rawValue, let pixels = sampleBuffer.imageBuffer else { return }
        completeFrames += 1
        let now = ProcessInfo.processInfo.systemUptime
        if firstTime == nil { firstTime = now }
        lastTime = now
        if firstPTS == nil { firstPTS = sampleBuffer.presentationTimeStamp.seconds }
        lastPTS = sampleBuffer.presentationTimeStamp.seconds
        CVPixelBufferLockBaseAddress(pixels, .readOnly)
        defer { CVPixelBufferUnlockBaseAddress(pixels, .readOnly) }
        let width = CVPixelBufferGetWidth(pixels)
        let height = CVPixelBufferGetHeight(pixels)
        let strideBytes = CVPixelBufferGetBytesPerRow(pixels)
        var hash: UInt64 = 14695981039346656037
        if let base = CVPixelBufferGetBaseAddress(pixels)?.assumingMemoryBound(to: UInt8.self) {
            // Sample a regular grid of BGRA pixels; no other application's pixels are saved.
            for y in stride(from: 0, to: height, by: 8) {
                for x in stride(from: 0, to: width * 4, by: 32) {
                    for channel in 0..<4 { hash = (hash ^ UInt64(base[y * strideBytes + x + channel])) &* 1099511628211 }
                }
            }
        }
        if let previous = lastHash, previous != hash { changedFrames += 1 }
        lastHash = hash
        record("frame", ["number": completeFrames, "width": width, "height": height,
                         "hash": String(hash), "presentationTime": sampleBuffer.presentationTimeStamp.seconds])
        if completeFrames == 1 && argument("--save-frame") == "yes" {
            let image = CIImage(cvPixelBuffer: pixels)
            do {
                try CIContext().writePNGRepresentation(of: image, to: outputDirectory.appendingPathComponent("first-frame-\(ProcessInfo.processInfo.processIdentifier).png"),
                    format: .RGBA8, colorSpace: CGColorSpaceCreateDeviceRGB())
            } catch { record("png_error", ["error": String(describing: error)]) }
        }
    }

    func snapshot(_ phase: String) -> Int32 {
        return queue.sync {
            let outcome = streamError != nil ? "stream_error" : completeFrames == 0 ? "no_complete_frames" : "frames_received"
            record("capture_summary", ["phase": phase, "completeFrames": completeFrames, "changedFrames": changedFrames,
                "statuses": statuses, "firstTime": firstTime ?? -1, "lastTime": lastTime ?? -1,
                "firstPTS": firstPTS ?? -1, "lastPTS": lastPTS ?? -1, "outcome": outcome,
                "streamError": streamError ?? ""])
            return streamError != nil ? 1 : completeFrames == 0 ? 3 : 0
        }
    }

    func run() async throws {
        let application = try fixtureApplication()
        let content = try await SCShareableContent.excludingDesktopWindows(true, onScreenWindowsOnly: false)
        let windows = content.windows.filter { $0.owningApplication?.processID == application.processIdentifier }
        record("fixture_windows", ["windows": windows.map { ["id": $0.windowID, "title": $0.title ?? "", "onScreen": $0.isOnScreen,
            "width": $0.frame.width, "height": $0.frame.height] as [String: Any] }])
        if mode == "inventory" { finish(); return }
        guard let requestedID = UInt32(argument("--window-id")), let window = windows.first(where: { $0.windowID == requestedID }) else {
            throw NSError(domain: "AnyRemoteProbe", code: 2, userInfo: [NSLocalizedDescriptionKey: "Fixture window not found"])
        }
        let configuration = SCStreamConfiguration()
        configuration.width = max(1, Int(window.frame.width * 2))
        configuration.height = max(1, Int(window.frame.height * 2))
        configuration.pixelFormat = kCVPixelFormatType_32BGRA
        configuration.queueDepth = 3
        configuration.minimumFrameInterval = CMTime(value: 1, timescale: 30)
        configuration.showsCursor = false
        let captureStream = SCStream(filter: SCContentFilter(desktopIndependentWindow: window), configuration: configuration, delegate: self)
        stream = captureStream
        try captureStream.addStreamOutput(self, type: .screen, sampleHandlerQueue: queue)
        record("capture_start", ["windowId": window.windowID, "targetPid": application.processIdentifier, "session": sessionState(),
                                 "configuredWidth": configuration.width, "configuredHeight": configuration.height])
        try await captureStream.startCapture()
        let duration = min(60, max(1, Double(argument("--duration", default: "5")) ?? 5))
        // A fixed measurement interval is the experiment's end condition, not a product polling loop.
        try await Task.sleep(nanoseconds: UInt64(duration * 1_000_000_000))
        try await captureStream.stopCapture()
        let result = snapshot("stopped")
        stream = nil
        finish(result)
    }
}

final class Delegate: NSObject, NSApplicationDelegate {
    var window: NSWindow?
    var capture: Capture?
    var statusLabel: NSTextField?
    var sessionObservers: [NSObjectProtocol] = []

    func applicationDidFinishLaunching(_ notification: Notification) {
        record("start", ["mode": mode, "session": sessionState(), "bundleId": Bundle.main.bundleIdentifier ?? "", "logPath": logURL.path])
        for name in [NSWorkspace.sessionDidBecomeActiveNotification, NSWorkspace.sessionDidResignActiveNotification] {
            sessionObservers.append(NSWorkspace.shared.notificationCenter.addObserver(forName: name, object: nil, queue: .main) { notification in
                record("session_notification", ["name": notification.name.rawValue, "session": sessionState()])
            })
        }
        switch mode {
        case "permissions": showPermissions()
        case "status": finish()
        case "inventory", "capture":
            let capture = Capture()
            self.capture = capture
            Task { @MainActor in
                do { try await capture.run() }
                catch { record("error", ["error": String(describing: error)]); finish(1) }
            }
            // Bound failures in system callbacks so an experiment cannot stay alive indefinitely.
            DispatchQueue.main.asyncAfter(deadline: .now() + 75) { record("deadline"); finish(2) }
        case "fixture-command":
            do { fixtureCommand(argument("--action"), application: try fixtureApplication()); finish() }
            catch { record("error", ["error": String(describing: error)]); finish(1) }
        case "input":
            do { try input() }
            catch { record("error", ["error": String(describing: error)]); finish(1) }
        case "ax":
            do { try accessibility(); finish() }
            catch { record("error", ["error": String(describing: error)]); finish(1) }
        default: record("error", ["error": "Unknown mode"]); finish(1)
        }
    }

    func showPermissions() {
        NSApp.setActivationPolicy(.regular)
        let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 560, height: 250), styleMask: [.titled, .closable], backing: .buffered, defer: false)
        window.title = "AnyRemote Mac Research — Permissions"
        let content = NSStackView()
        content.orientation = .vertical
        content.alignment = .leading
        content.spacing = 14
        content.edgeInsets = NSEdgeInsets(top: 20, left: 20, bottom: 20, right: 20)
        content.addArrangedSubview(NSTextField(wrappingLabelWithString: "Native API research. Captures only the AnyRemote fixture. Input tests target only that fixture. Grant permissions in System Settings when prompted."))
        let status = NSTextField(wrappingLabelWithString: "")
        statusLabel = status
        content.addArrangedSubview(status)
        for (title, selector) in [("Request Screen Capture", #selector(requestScreen)), ("Request Accessibility / Input", #selector(requestAccessibility)), ("Refresh Status", #selector(refresh)), ("Quit", #selector(quit))] {
            content.addArrangedSubview(NSButton(title: title, target: self, action: selector))
        }
        window.contentView = content
        window.center()
        window.makeKeyAndOrderFront(nil)
        NSApp.activate(ignoringOtherApps: true)
        self.window = window
        refresh()
    }
    @objc func requestScreen() { record("screen_request", ["result": CGRequestScreenCaptureAccess()]); refresh() }
    @objc func requestAccessibility() {
        let options = [kAXTrustedCheckOptionPrompt.takeUnretainedValue() as String: true] as CFDictionary
        record("accessibility_request", ["result": AXIsProcessTrustedWithOptions(options)])
        refresh()
    }
    @objc func refresh() {
        let state = permissions()
        statusLabel?.stringValue = "Screen capture: \(state["screenCapture"]!)   Accessibility: \(state["accessibility"]!)   Post events: \(state["postEvent"]!)"
        record("permissions", state)
    }
    @objc func quit() { finish() }

    func input() throws {
        let application = try fixtureApplication()
        guard CGPreflightPostEventAccess() else {
            throw NSError(domain: "AnyRemoteProbe", code: 3, userInfo: [NSLocalizedDescriptionKey: "Post-event permission is absent"])
        }

        let path = argument("--input-path", default: "pid")
        let clearFlags = argument("--input-clear-flags", default: "no")
        let chunking = argument("--input-chunking", default: "whole")
        guard let exitDelayMilliseconds = Int(argument("--input-exit-delay-ms", default: "0")),
              (0...1000).contains(exitDelayMilliseconds),
              ["pid", "session"].contains(path), ["yes", "no"].contains(clearFlags),
              ["whole", "grapheme"].contains(chunking) else {
            throw NSError(domain: "AnyRemoteProbe", code: 7, userInfo: [NSLocalizedDescriptionKey:
                "Input options require delay 0...1000 ms, path pid/session, clear-flags yes/no, and chunking whole/grapheme"])
        }

        let text = argument("--text", default: "anyremote-test")
        guard text.utf16.count <= 64 else {
            throw NSError(domain: "AnyRemoteProbe", code: 4, userInfo: [NSLocalizedDescriptionKey: "Invalid bounded test text"])
        }

        let chunks = chunking == "grapheme" ? text.map { String($0) } : [text]
        var events: [CGEvent] = []
        for chunk in chunks {
            let utf16 = Array(chunk.utf16)
            guard let down = CGEvent(keyboardEventSource: nil, virtualKey: 0, keyDown: true),
                  let up = CGEvent(keyboardEventSource: nil, virtualKey: 0, keyDown: false) else {
                throw NSError(domain: "AnyRemoteProbe", code: 4, userInfo: [NSLocalizedDescriptionKey: "Cannot create bounded input events"])
            }
            down.keyboardSetUnicodeString(stringLength: utf16.count, unicodeString: utf16)
            up.keyboardSetUnicodeString(stringLength: utf16.count, unicodeString: utf16)
            if clearFlags == "yes" {
                down.flags = []
                up.flags = []
            }
            events.append(contentsOf: [down, up])
        }

        let frontmostPid = NSWorkspace.shared.frontmostApplication?.processIdentifier
        guard path != "session" || frontmostPid == application.processIdentifier else {
            throw NSError(domain: "AnyRemoteProbe", code: 8, userInfo: [NSLocalizedDescriptionKey: "Session input requires the target fixture to be frontmost"])
        }
        for event in events {
            if path == "pid" {
                event.postToPid(application.processIdentifier)
            } else {
                event.post(tap: .cgSessionEventTap)
            }
        }
        record("input_posted", ["targetPid": application.processIdentifier, "frontmostPid": frontmostPid ?? -1,
            "text": text, "inputPath": path, "eventTap": path == "session" ? "cgSessionEventTap" : "pid",
            "inputClearFlags": clearFlags, "inputChunking": chunking, "inputExitDelayMs": exitDelayMilliseconds,
            "chunkCount": chunks.count, "eventCount": events.count, "deliveryAcknowledged": false])

        if exitDelayMilliseconds == 0 {
            finish()
        } else {
            // Keep the sender's main run loop alive for a bounded lifetime experiment.
            DispatchQueue.main.asyncAfter(deadline: .now() + .milliseconds(exitDelayMilliseconds)) { finish() }
        }
    }

    func accessibility() throws {
        let application = try fixtureApplication()
        let ax = AXUIElementCreateApplication(application.processIdentifier)
        AXUIElementSetMessagingTimeout(ax, 2)
        var value: CFTypeRef?
        let result = AXUIElementCopyAttributeValue(ax, kAXWindowsAttribute as CFString, &value)
        let windows = value as? [AXUIElement] ?? []
        record("ax_windows", ["result": result.rawValue, "count": windows.count])
        guard result == .success else { throw NSError(domain: "AXError", code: Int(result.rawValue)) }
        let requestedTitle = argument("--window-title")
        var matches: [AXUIElement] = []
        for window in windows {
            AXUIElementSetMessagingTimeout(window, 2)
            var title: CFTypeRef?
            if AXUIElementCopyAttributeValue(window, kAXTitleAttribute as CFString, &title) == .success,
               title as? String == requestedTitle { matches.append(window) }
        }
        guard !requestedTitle.isEmpty, matches.count == 1, let window = matches.first else {
            throw NSError(domain: "AnyRemoteProbe", code: 6, userInfo: [NSLocalizedDescriptionKey: "--window-title must identify exactly one fixture window"])
        }
        let action = argument("--action", default: "inspect")
        var actionResult = AXError.success
        switch action {
        case "raise": actionResult = AXUIElementPerformAction(window, kAXRaiseAction as CFString)
        case "minimize": actionResult = AXUIElementSetAttributeValue(window, kAXMinimizedAttribute as CFString, kCFBooleanTrue)
        case "restore": actionResult = AXUIElementSetAttributeValue(window, kAXMinimizedAttribute as CFString, kCFBooleanFalse)
        case "inspect": break
        default: throw NSError(domain: "AnyRemoteProbe", code: 5, userInfo: [NSLocalizedDescriptionKey: "Unknown AX action"])
        }
        var minimized: CFTypeRef?
        let readResult = AXUIElementCopyAttributeValue(window, kAXMinimizedAttribute as CFString, &minimized)
        record("ax_action", ["action": action, "result": actionResult.rawValue, "targetPid": application.processIdentifier,
                            "windowTitle": requestedTitle, "minimizedReadResult": readResult.rawValue, "minimized": minimized as? Bool ?? false])
        guard actionResult == .success else { throw NSError(domain: "AXError", code: Int(actionResult.rawValue)) }
    }
}

let app = NSApplication.shared
app.setActivationPolicy(.accessory)
let delegate = Delegate()
app.delegate = delegate
app.run()
