import AppKit
import ApplicationServices
import ScreenCaptureKit
import Darwin

func bridgeError(_ text: String) -> NSError {
    NSError(domain: "AnyRemoteBridge", code: 1, userInfo: [NSLocalizedDescriptionKey: text])
}

func option(_ name: String) -> String? {
    guard let index = CommandLine.arguments.firstIndex(of: name), index + 1 < CommandLine.arguments.count else { return nil }
    return CommandLine.arguments[index + 1]
}

let videoOptions: VideoOptions
do {
    let codec = option("--codec") ?? "jpeg"
    guard let fps = Int(option("--fps") ?? (codec == "h264" ? "30" : "15")), let bitrate = Int(option("--bitrate") ?? "8000000") else {
        throw bridgeError("Invalid fps/bitrate")
    }
    videoOptions = try VideoOptions(codec: codec, fps: fps, bitrate: bitrate,
                                   h264Mode: option("--h264-mode") ?? "high-low-latency")
} catch { fputs("\(error.localizedDescription)\n", stderr); exit(64) }

if CommandLine.arguments.contains("--delivery-self-test") {
    do { try runVideoDeliverySelfTest(options: videoOptions); exit(0) }
    catch { fputs("Delivery self-test failed: \(error.localizedDescription)\n", stderr); exit(1) }
}

if let directory = option("--encoder-self-test") {
    do {
        try runEncoderSelfTest(directory: directory, options: videoOptions,
            frames: Int(option("--test-frames") ?? "60") ?? 0,
            width: Int(option("--test-width") ?? "641") ?? 0,
            height: Int(option("--test-height") ?? "359") ?? 0)
        exit(0)
    } catch { fputs("Encoder self-test failed: \(error.localizedDescription)\n", stderr); exit(1) }
}

guard let socketBase = option("--socket-base"), socketBase.hasPrefix("/"),
      let logPath = option("--log"), logPath.hasPrefix("/"),
      let duration = Double(option("--duration") ?? "3600"), duration >= 0, duration <= 7200 else {
    fputs("NativeBridge --socket-base ABSOLUTE_BASE --log NEW_JSONL [--duration 0..7200; 0=no expiry] [--codec jpeg|h264 --fps 1..60 --bitrate BITS_PER_SECOND]\n", stderr)
    exit(64)
}
umask(0o077)
let logFD = open(logPath, O_WRONLY | O_CREAT | O_EXCL, 0o600)
guard logFD >= 0 else { perror("log"); exit(73) }
let logFile = FileHandle(fileDescriptor: logFD, closeOnDealloc: true)
let logLock = NSLock()
func log(_ event: String, _ fields: [String: Any] = [:]) {
    var value = fields
    value["event"] = event
    value["uptime"] = ProcessInfo.processInfo.systemUptime
    value["pid"] = ProcessInfo.processInfo.processIdentifier
    guard var data = try? JSONSerialization.data(withJSONObject: value, options: [.sortedKeys]) else { return }
    data.append(10)
    logLock.lock(); defer { logLock.unlock() }
    do { try logFile.write(contentsOf: data) } catch { fputs("bridge log write failed\n", stderr) }
}

final class BridgeDelegate: NSObject, NSApplicationDelegate {
    let socketBase: String
    let duration: Double
    let ipc = BridgeIPC()
    var input: InputSession!
    var capture: CaptureEngine!
    var window: NSWindow?
    var label: NSTextField?
    var pending: [(BridgePeer, [String: Any])] = []
    var processing = false
    var disconnected = false
    var expiry: Timer?
    var signalSources: [DispatchSourceSignal] = []
    var boundPID: Int32?
    var boundWindow: UInt32?
    var controllerReady = false
    var controlGeneration: UInt64 = 1
    var stopping = false

    init(socketBase: String, duration: Double) {
        self.socketBase = socketBase
        self.duration = duration
        super.init()
    }

    func applicationWillFinishLaunching(_ notification: Notification) {
        input = InputSession(log: log, notify: { [weak self] event in
            guard let self else { return }
            var event = event
            if event["event"] as? String == "input_released",
               let reason = event["reason"] as? String,
               ["session_return", "workspace_sleep", "target_terminated", "local_release_button", "post_event_permission_lost"].contains(reason) {
                self.invalidateControl(reason: reason)
            }
            event["control_generation"] = self.controlGeneration
            self.ipc.reply(event)
        })
    }

    func invalidateControl(reason: String) {
        precondition(Thread.isMainThread)
        precondition(controlGeneration < UInt64.max)
        controlGeneration += 1
        log("control_invalidated", ["reason": reason, "control_generation": controlGeneration])
        ipc.reply(["event": "control_invalidated", "reason": reason, "control_generation": controlGeneration])
    }

    func applicationDidFinishLaunching(_ notification: Notification) {
        capture = CaptureEngine(videoOptions: videoOptions, log: { [weak self] event, fields in
            log(event, fields)
            if event == "capture_error" {
                DispatchQueue.main.async {
                    self?.controllerReady = false
                    self?.invalidateControl(reason: "capture_failed")
                    _ = self?.input.release(reason: "capture_failed")
                }
            }
        }, frame: { [weak self] frame in self?.ipc.frame(frame) ?? false }, mappingChanged: { [weak self] in
            self?.ipc.reply(["event": "mapping_changed"])
        })
        ipc.onFrameDropped = { [weak self] in self?.capture.noteOutputLoss() }
        ipc.onRequest = { [weak self] peer, request in
            guard let self, self.ipc.isCurrent(peer) else { return }
            // Host-only transport receipts bypass the asynchronous APP command
            // queue. They have no request id and never produce an APP reply.
            if request["type"] as? String == "video_delivery" {
                do { self.capture.receivedDelivery(try VideoDeliveryReceipt(request), session: peer.identity) }
                catch { log("video_delivery_invalid", ["error": error.localizedDescription]); peer.stop() }
                return
            }
            self.enqueue(peer, request)
        }
        ipc.onDisconnect = { [weak self] in
            guard let self else { return }
            self.capture.setDeliverySession(nil)
            self.invalidateControl(reason: "transport_disconnected")
            _ = self.input.release(reason: "transport_disconnected")
            self.controllerReady = false
            self.boundPID = nil
            self.boundWindow = nil
            self.pending.removeAll()
            self.disconnected = true
            if !self.processing { self.processing = true; Task { @MainActor in await self.drain() } }
            log("transport_disconnected")
        }
        do { try ipc.start(base: socketBase) } catch { log("startup_error", ["error": error.localizedDescription]); exit(1) }
        buildWindow()
        if duration > 0 {
            expiry = Timer.scheduledTimer(withTimeInterval: duration, repeats: false) { [weak self] _ in self?.finish(force: true) }
        }
        for code in [SIGTERM, SIGINT] {
            signal(code, SIG_IGN)
            let source = DispatchSource.makeSignalSource(signal: code, queue: .main)
            source.setEventHandler { [weak self] in self?.finish(force: true) }
            source.resume()
            signalSources.append(source)
        }
        log("bridge_ready", ["socket_base": socketBase, "permissions": permissions(), "duration": duration,
                             "codec": videoOptions.codec, "fps": videoOptions.fps, "bitrate": videoOptions.bitrate])
    }

    func permissions() -> [String: Bool] {
        ["screenCapture": CGPreflightScreenCaptureAccess(), "accessibility": AXIsProcessTrusted(), "postEvent": CGPreflightPostEventAccess()]
    }

    func buildWindow() {
        let panel = NSWindow(contentRect: NSRect(x: 140, y: 120, width: 590, height: 240), styleMask: [.titled, .closable], backing: .buffered, defer: false)
        panel.title = "\(Bundle.main.object(forInfoDictionaryKey: "CFBundleName") as? String ?? "AnyRemote Mac Bridge") — Research"
        panel.isReleasedWhenClosed = false
        let stack = NSStackView()
        stack.orientation = .vertical
        stack.spacing = 14
        stack.translatesAutoresizingMaskIntoConstraints = false
        let description = NSTextField(wrappingLabelWithString: "Mac remote research bridge. Allow Screen Capture and Accessibility for this app. Control is granted only through the connected test client.")
        stack.addArrangedSubview(description)
        let status = NSTextField(labelWithString: "")
        label = status
        stack.addArrangedSubview(status)
        for (title, action) in [("Request Screen Capture", #selector(requestScreen)), ("Request Accessibility / Input", #selector(requestInput)), ("Release Remote Control", #selector(releaseControl)), ("Quit Research Bridge", #selector(quit))] {
            stack.addArrangedSubview(NSButton(title: title, target: self, action: action))
        }
        panel.contentView!.addSubview(stack)
        NSLayoutConstraint.activate([stack.leadingAnchor.constraint(equalTo: panel.contentView!.leadingAnchor, constant: 18), stack.trailingAnchor.constraint(equalTo: panel.contentView!.trailingAnchor, constant: -18), stack.topAnchor.constraint(equalTo: panel.contentView!.topAnchor, constant: 18)])
        window = panel
        panel.center()
        panel.makeKeyAndOrderFront(nil)
        NSApp.activate(ignoringOtherApps: true)
        updateLabel()
    }

    func updateLabel() { label?.stringValue = "Permissions: \(permissions())" }
    @objc func requestScreen() { _ = CGRequestScreenCaptureAccess(); updateLabel() }
    @objc func requestInput() {
        _ = AXIsProcessTrustedWithOptions([kAXTrustedCheckOptionPrompt.takeUnretainedValue() as String: true] as CFDictionary)
        _ = CGRequestPostEventAccess()
        updateLabel()
    }
    @objc func releaseControl() { _ = input.release(reason: "local_release_button") }
    @objc func quit() { finish(force: false) }
    func finish(force: Bool) {
        stopping = true
        invalidateControl(reason: "bridge_exit")
        let receipt = input.release(reason: "bridge_exit")
        if receipt["cleanup_pending"] as? Bool == true {
            log("exit_cleanup_incomplete", receipt)
            if !force {
                label?.stringValue = "Input cleanup is pending. Restore Input permission, then click Quit again."
                return
            }
        }
        ipc.stop()
        Task { @MainActor in
            await capture.detach()
            log("bridge_exit")
            try? logFile.synchronize()
            NSApp.terminate(nil)
        }
    }

    func enqueue(_ peer: BridgePeer, _ request: [String: Any]) {
        guard pending.count < 64 else { peer.stop(); return }
        pending.append((peer, request))
        if !processing { processing = true; Task { @MainActor in await drain() } }
    }

    @MainActor func drain() async {
        defer { processing = false }
        while disconnected || !pending.isEmpty {
            if disconnected {
                await capture.detach()
                disconnected = false
                ipc.allowReconnect()
                continue
            }
            let (peer, request) = pending.removeFirst()
            guard ipc.isCurrent(peer) else { continue }
            let id = request["id"] ?? NSNull()
            do {
                if request["op"] as? String == "attach" { capture.setDeliverySession(peer.identity) }
                let result = try await handle(request)
                if ipc.isCurrent(peer) { ipc.reply(["id": id, "ok": true, "result": result], to: peer) }
                else { _ = input.release(reason: "request_finished_after_disconnect"); await capture.detach() }
            } catch {
                log("request_failed", ["op": request["op"] ?? "", "error": error.localizedDescription])
                ipc.reply(["id": id, "ok": false, "error": error.localizedDescription], to: peer)
            }
        }
    }

    @MainActor func handle(_ request: [String: Any]) async throws -> [String: Any] {
        guard let op = request["op"] as? String else { throw bridgeError("Missing op") }
        guard !stopping || ["status", "release"].contains(op) else { throw bridgeError("Bridge is stopping; input cleanup only") }
        if ["claim", "activate", "key", "text", "pointer", "scroll", "switch_out"].contains(op) {
            guard controllerReady, boundPID != nil, capture.snapshot()["attached"] as? Bool == true else {
                throw bridgeError("Input requires this connection's successful capture attachment")
            }
        }
        switch op {
        case "request_keyframe": return capture.requestKeyframe()
        case "status": return ["permissions": permissions(), "input": input.snapshot(), "capture": capture.snapshot(), "video_delivery": capture.deliverySnapshot(), "control_generation": controlGeneration]
        case "list": return ["windows": await capture.inventory()]
        case "attach":
            guard let rawPID = request["pid"] as? NSNumber, rawPID.int64Value > 0, rawPID.int64Value <= Int32.max else { throw bridgeError("Invalid PID") }
            let pid = rawPID.int32Value
            let windowID = (request["window_id"] as? NSNumber)?.uint32Value
            let displayID = (request["display_id"] as? NSNumber)?.uint32Value
            invalidateControl(reason: "target_changed")
            controllerReady = false
            boundPID = nil; boundWindow = nil
            _ = input.release(reason: "target_changed")
            try input.bind(pid: pid, windowID: windowID)
            var result = try await capture.attach(pid: pid, windowID: windowID, displayID: displayID, mode: request["mode"] as? String ?? "window")
            boundPID = pid; boundWindow = windowID
            controllerReady = true
            result["control_generation"] = controlGeneration
            return result
        case "detach":
            invalidateControl(reason: "detached")
            controllerReady = false
            boundPID = nil; boundWindow = nil
            _ = input.release(reason: "detached")
            await capture.detach()
            return ["control_generation": controlGeneration]
        case "claim":
            guard let requested = request["control_generation"] as? NSNumber,
                  CFGetTypeID(requested) != CFBooleanGetTypeID(),
                  requested.stringValue == String(controlGeneration) else {
                throw bridgeError("Claim requires the currently observed control_generation")
            }
            return ["epoch": try input.claim(route: request["input_route"] as? String ?? "pid"), "control_generation": controlGeneration]
        case "release": return input.release(reason: "client_release")
        case "ax": return input.axSnapshot()
        case "pointer", "scroll":
            // UP clears only our held button and must remain possible after geometry changes.
            if op == "pointer", request["action"] as? String == "up" { return try input.handle(request, globalPoint: nil) }
            guard let mapping = request["mapping_id"] as? NSNumber,
                  let x = request["x"] as? NSNumber, let y = request["y"] as? NSNumber else { throw bridgeError("Missing frame mapping/point") }
            let point = try capture.mapPoint(mappingID: mapping.uint64Value, x: x.doubleValue, y: y.doubleValue)
            return try input.handle(request, globalPoint: point)
        case "activate": return try await input.activate(request)
        case "key", "text": return try input.handle(request, globalPoint: nil)
        case "switch_out":
            guard let requested = request["epoch"] as? NSNumber,
                  CFGetTypeID(requested) != CFBooleanGetTypeID(),
                  let owned = input.snapshot()["epoch"] as? UInt64,
                  requested.stringValue == String(owned) else { throw bridgeError("Switch requires the current control epoch") }
            let state = CGSessionCopyCurrentDictionary() as? [String: Any] ?? [:]
            guard state[kCGSessionOnConsoleKey as String] as? Bool == true,
                  state[kCGSessionLoginDoneKey as String] as? Bool == true else { throw bridgeError("Switch requires active logged-in console") }
            guard let library = dlopen("/System/Library/PrivateFrameworks/login.framework/Versions/A/login", RTLD_NOW),
                  let symbol = dlsym(library, "SACSwitchToLoginWindow") else { throw bridgeError("Private login switch unavailable") }
            typealias Switch = @convention(c) () -> Int32
            let status = unsafeBitCast(symbol, to: Switch.self)()
            log("switch_out_called", ["os_status": status, "private_api": true])
            return ["os_status": status, "completionAcknowledged": false]
        default: throw bridgeError("Unsupported op: \(op)")
        }
    }
}

let app = NSApplication.shared
let delegate = BridgeDelegate(socketBase: socketBase, duration: duration)
app.delegate = delegate
app.setActivationPolicy(.regular)
app.run()
