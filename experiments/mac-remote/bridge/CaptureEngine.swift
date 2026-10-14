import AppKit
import ApplicationServices
import CoreImage
import ImageIO
import ScreenCaptureKit

struct BridgeFrame {
    let metadata: [String: Any]
    let payload: Data
    // Local-only identity, never serialized into the network protocol.
    let deliverySession: UUID?

    init(metadata: [String: Any], payload: Data, deliverySession: UUID? = nil) {
        self.metadata = metadata; self.payload = payload; self.deliverySession = deliverySession
    }
}

// Experimental video bridge. Public methods run on the main actor; frame/log
// callbacks may run on the serial capture queue and must not block on the UI.
final class CaptureEngine: NSObject, SCStreamOutput, SCStreamDelegate {
    private struct Target {
        let pid: Int32
        let windowID: UInt32?
        let displayID: UInt32?
        let mode: String
    }

    private struct Plan {
        let filter: SCContentFilter
        let configuration: SCStreamConfiguration
        let sourceRect: CGRect
        let filterRect: CGRect
        let scale: Double
        let displayID: UInt32
        let displayPixels: CGSize
    }

    private struct Mapping {
        let id: UInt64
        let sourceRect: CGRect
        let pixelCrop: CGRect
        let width: Int
        let height: Int
        let scaleFactor: Double
        let contentScale: Double
    }

    private let log: (String, [String: Any]) -> Void
    private let deliver: (BridgeFrame) -> Bool
    private let videoOptions: VideoOptions
    private lazy var encoder = VideoEncoder(options: videoOptions, deliveryCredit: true, log: log) { [weak self] frame in
        guard let self else { return false }
        self.lock.lock()
        let valid = self.acceptingFrames && (frame.metadata["generation"] as? UInt64) == self.revision
        self.lock.unlock()
        return valid && self.deliver(frame)
    }
    private let mappingChanged: () -> Void
    private let queue = DispatchQueue(label: "dev.anyremote.research.bridge.capture", qos: .userInitiated)
    private let lock = NSLock()
    private var stream: SCStream?
    private var target: Target?
    private var plan: Plan?
    private var mapping: Mapping?
    private var revision: UInt64 = 0
    private var mappingSerial: UInt64 = 0
    private var sequence: UInt64 = 0
    private var acceptingFrames = false
    private var callbackPending = false
    private var lastRejectedRevision: UInt64?
    private var lastStatus: Int?

    // Main-actor lifecycle and observer state; never touched by the frame queue.
    private var operation: UInt64 = 0
    private var refreshPending = false
    private var refreshTask: Task<Void, Never>?
    private var displayObserver: NSObjectProtocol?
    private var axObserver: AXObserver?
    private var axElements: [AXUIElement] = []
    private let allowedBundles: Set<String> = [
        "com.apple.TextEdit", "com.apple.Safari", "dev.anyremote.research.MacFixture"
    ]

    init(videoOptions: VideoOptions, log: @escaping (String, [String: Any]) -> Void,
         frame: @escaping (BridgeFrame) -> Bool,
         mappingChanged: @escaping () -> Void) {
        self.log = log
        self.deliver = frame
        self.videoOptions = videoOptions
        self.mappingChanged = mappingChanged
        super.init()
        // Initialize on the creator thread before capture/IPC callbacks race.
        _ = encoder
    }

    func requestKeyframe() -> [String: Any] { encoder.requestKeyframe(reason: "receiver_request") }
    func noteOutputLoss() { encoder.noteOutputLoss(reason: "ipc_latest_frame_replaced") }
    func setDeliverySession(_ session: UUID?) { encoder.setDeliverySession(session) }
    func receivedDelivery(_ receipt: VideoDeliveryReceipt, session: UUID) { encoder.receivedDelivery(receipt, session: session) }
    func deliverySnapshot() -> [String: Any] { encoder.deliverySnapshot() }

    private static func error(_ message: String) -> NSError {
        NSError(domain: "AnyRemoteCaptureBridge", code: 1,
                userInfo: [NSLocalizedDescriptionKey: message])
    }

    // Keep locking in a synchronous scope; no lock is held across suspension.
    private func withState<T>(_ body: () -> T) -> T {
        lock.lock()
        defer { lock.unlock() }
        return body()
    }

    private static func array(_ rect: CGRect) -> [Double] {
        [Double(rect.minX), Double(rect.minY), Double(rect.width), Double(rect.height)]
    }

    private static func sameRect(_ left: CGRect, _ right: CGRect, tolerance: CGFloat = 0.25) -> Bool {
        abs(left.minX - right.minX) <= tolerance && abs(left.minY - right.minY) <= tolerance &&
        abs(left.width - right.width) <= tolerance && abs(left.height - right.height) <= tolerance
    }

    private static func finiteRect(_ rect: CGRect) -> Bool {
        rect.minX.isFinite && rect.minY.isFinite && rect.width.isFinite && rect.height.isFinite &&
        rect.width > 0 && rect.height > 0
    }

    private static func attachmentRect(_ value: Any?) -> CGRect? {
        guard let dictionary = value as? [String: Any] else { return nil }
        return CGRect(dictionaryRepresentation: dictionary as CFDictionary)
    }

    @MainActor
    @discardableResult
    private func validate(_ pid: Int32) throws -> NSRunningApplication {
        guard let application = NSRunningApplication(processIdentifier: pid),
              !application.isTerminated,
              let bundle = application.bundleIdentifier, allowedBundles.contains(bundle) else {
            throw Self.error("Target PID must belong to TextEdit, Safari, or MacFixture")
        }
        return application
    }

    @MainActor
    func inventory() async -> [[String: Any]] {
        do {
            let content = try await SCShareableContent.excludingDesktopWindows(true, onScreenWindowsOnly: false)
            return content.windows.compactMap { window in
                guard let owner = window.owningApplication,
                      allowedBundles.contains(owner.bundleIdentifier) else { return nil }
                return ["id": window.windowID, "pid": owner.processID, "title": window.title ?? "",
                        "rect": Self.array(window.frame), "on_screen": window.isOnScreen,
                        "bundle_id": owner.bundleIdentifier, "layer": window.windowLayer]
            }
        } catch {
            log("inventory_error", ["error": String(describing: error)])
            return []
        }
    }

    @MainActor
    private func prepare(_ selection: Target) async throws -> Plan {
        let identity = try validate(selection.pid)
        guard let expectedBundle = identity.bundleIdentifier, let expectedLaunchDate = identity.launchDate else {
            throw Self.error("Target application launch identity is unavailable")
        }
        let content = try await SCShareableContent.excludingDesktopWindows(true, onScreenWindowsOnly: false)
        let current = try validate(selection.pid)
        guard !identity.isTerminated, current.bundleIdentifier == expectedBundle,
              current.launchDate == expectedLaunchDate else {
            throw Self.error("Target application identity changed during capture enumeration")
        }
        guard let application = content.applications.first(where: {
            $0.processID == selection.pid && $0.bundleIdentifier == expectedBundle
        }) else {
            throw Self.error("Target application identity is absent from SCShareableContent")
        }
        let window = content.windows.first {
            $0.windowID == selection.windowID && $0.owningApplication?.processID == selection.pid
        }
        if selection.windowID != nil && window == nil { throw Self.error("Target window ID/PID no longer exists") }

        let display: SCDisplay
        if let identifier = selection.displayID {
            guard let selected = content.displays.first(where: { $0.displayID == identifier }) else {
                throw Self.error("Requested display no longer exists")
            }
            display = selected
        } else if let window = window,
                  let selected = content.displays.max(by: {
                      let a = $0.frame.intersection(window.frame)
                      let b = $1.frame.intersection(window.frame)
                      return (a.isNull ? 0 : a.width * a.height) < (b.isNull ? 0 : b.width * b.height)
                  }) {
            display = selected
        } else if let selected = content.displays.first(where: { $0.displayID == CGMainDisplayID() }) {
            display = selected
        } else {
            throw Self.error("No display is available")
        }

        let filter: SCContentFilter
        let sourceRect: CGRect
        switch selection.mode {
        case "window":
            guard let window = window else { throw Self.error("Window mode requires windowID") }
            filter = SCContentFilter(desktopIndependentWindow: window)
            sourceRect = window.frame
        case "app":
            filter = SCContentFilter(display: display, including: [application], exceptingWindows: [])
            if #available(macOS 14.2, *) { filter.includeMenuBar = true }
            sourceRect = display.frame
        case "desktop":
            // Reached only after an explicit attach(mode: "desktop") request.
            filter = SCContentFilter(display: display, excludingWindows: [])
            sourceRect = display.frame
        default:
            throw Self.error("Mode must be window, app, or desktop")
        }

        let filterRect = filter.contentRect
        let scale = Double(filter.pointPixelScale)
        guard Self.finiteRect(sourceRect), Self.finiteRect(filterRect), scale.isFinite, scale > 0 else {
            throw Self.error("ScreenCaptureKit returned invalid source geometry")
        }
        let configuration = SCStreamConfiguration()
        configuration.width = max(1, Int(ceil(filterRect.width * scale)))
        configuration.height = max(1, Int(ceil(filterRect.height * scale)))
        configuration.pixelFormat = kCVPixelFormatType_32BGRA
        configuration.queueDepth = 3
        configuration.minimumFrameInterval = CMTime(value: 1, timescale: Int32(videoOptions.fps))
        configuration.showsCursor = false
        configuration.preservesAspectRatio = true
        configuration.scalesToFit = false
        configuration.captureResolution = .best
        configuration.ignoreShadowsSingleWindow = true
        configuration.ignoreGlobalClipSingleWindow = true
        if #available(macOS 14.2, *) { configuration.includeChildWindows = false }
        let displayMode = CGDisplayCopyDisplayMode(display.displayID)
        return Plan(filter: filter, configuration: configuration, sourceRect: sourceRect,
                    filterRect: filterRect, scale: scale, displayID: display.displayID,
                    displayPixels: CGSize(width: displayMode?.pixelWidth ?? 0, height: displayMode?.pixelHeight ?? 0))
    }

    @MainActor
    func attach(pid: Int32, windowID: UInt32?, displayID: UInt32?, mode: String) async throws -> [String: Any] {
        try validate(pid)
        guard ["window", "app", "desktop"].contains(mode) else { throw Self.error("Unknown capture mode") }
        await detach()
        operation &+= 1
        let currentOperation = operation
        let selection = Target(pid: pid, windowID: windowID, displayID: displayID, mode: mode)
        let prepared = try await prepare(selection)
        guard currentOperation == operation else { throw CancellationError() }
        let created = SCStream(filter: prepared.filter, configuration: prepared.configuration, delegate: self)
        try created.addStreamOutput(self, type: .screen, sampleHandlerQueue: queue)
        withState {
            stream = created
            target = selection
            plan = prepared
            revision &+= 1
        }
        do {
            try await created.startCapture()
            guard currentOperation == operation else { throw CancellationError() }
            withState { acceptingFrames = true }
            installObservers(pid: pid)
            log("capture_attached", snapshot())
            return snapshot()
        } catch {
            if currentOperation == operation { await detach() }
            throw error
        }
    }

    @MainActor
    func detach() async {
        encoder.clear()
        operation &+= 1
        refreshTask?.cancel()
        refreshTask = nil
        refreshPending = false
        removeObservers()
        let previous = withState { () -> SCStream? in
            let previous = stream
            stream = nil
            target = nil
            plan = nil
            acceptingFrames = false
            mapping = nil
            revision &+= 1
            return previous
        }
        notifyMappingChanged()
        if let previous = previous {
            do { try await previous.stopCapture() }
            catch { log("capture_stop_error", ["error": String(describing: error)]) }
            log("capture_detached", [:])
        }
    }

    func snapshot() -> [String: Any] {
        lock.lock()
        defer { lock.unlock() }
        var value: [String: Any] = ["attached": stream != nil, "mapping_ready": mapping != nil,
                                    "generation": revision, "frames": sequence, "accepting_frames": acceptingFrames,
                                    "codec": videoOptions.codec, "fps": videoOptions.fps, "bitrate": videoOptions.bitrate]
        if let selected = target {
            value["pid"] = selected.pid
            value["mode"] = selected.mode
            if let identifier = selected.windowID { value["window_id"] = identifier }
        }
        if let prepared = plan {
            value["source_rect"] = Self.array(prepared.sourceRect)
            value["filter_content_rect"] = Self.array(prepared.filterRect)
            value["point_pixel_scale"] = prepared.scale
            value["display_id"] = prepared.displayID
            value["configured_width"] = prepared.configuration.width
            value["configured_height"] = prepared.configuration.height
        }
        if let current = mapping {
            value["mapping_id"] = current.id
            value["width"] = current.width
            value["height"] = current.height
            value["source_rect"] = Self.array(current.sourceRect)
        }
        return value
    }

    @MainActor
    func mapPoint(mappingID: UInt64, x: Double, y: Double) throws -> CGPoint {
        lock.lock()
        let current = mapping
        let selected = target
        let prepared = plan
        let valid = acceptingFrames
        lock.unlock()
        guard valid, let current = current, let selected = selected, let prepared = prepared,
              current.id == mappingID else { throw Self.error("Stale or unavailable mapping_id") }
        try validate(selected.pid)
        guard x.isFinite, y.isFinite, x >= 0, y >= 0,
              x < Double(current.width), y < Double(current.height) else {
            throw Self.error("Point must be inside the visible image in image pixels")
        }

        if selected.mode == "window", let identifier = selected.windowID {
            guard let geometry = Self.windowGeometry(identifier), geometry.0 == selected.pid,
                  Self.sameRect(geometry.1, prepared.sourceRect) else {
                requestRefresh("input_geometry_changed")
                throw Self.error("Window moved, resized, or disappeared; wait for a new mapping_id")
            }
        } else {
            let displayMode = CGDisplayCopyDisplayMode(prepared.displayID)
            guard CGDisplayIsActive(prepared.displayID) != 0,
                  Self.sameRect(CGDisplayBounds(prepared.displayID), prepared.sourceRect),
                  displayMode?.pixelWidth == Int(prepared.displayPixels.width),
                  displayMode?.pixelHeight == Int(prepared.displayPixels.height) else {
                requestRefresh("input_display_changed")
                throw Self.error("Display geometry changed; wait for a new mapping_id")
            }
        }
        lock.lock()
        let stillValid = acceptingFrames && mapping?.id == mappingID
        lock.unlock()
        guard stillValid else { throw Self.error("Mapping changed during input validation") }
        return CGPoint(x: current.sourceRect.minX + CGFloat(x) / CGFloat(current.width) * current.sourceRect.width,
                       y: current.sourceRect.minY + CGFloat(y) / CGFloat(current.height) * current.sourceRect.height)
    }

    private static func windowGeometry(_ identifier: UInt32) -> (Int32, CGRect)? {
        guard let windows = CGWindowListCopyWindowInfo(.optionIncludingWindow, identifier) as? [[String: Any]],
              let value = windows.first(where: { ($0[kCGWindowNumber as String] as? NSNumber)?.uint32Value == identifier }),
              let pid = value[kCGWindowOwnerPID as String] as? NSNumber,
              let bounds = value[kCGWindowBounds as String] as? [String: Any],
              let rectangle = CGRect(dictionaryRepresentation: bounds as CFDictionary) else { return nil }
        return (pid.int32Value, rectangle)
    }

    private func notifyMappingChanged() {
        lock.lock()
        guard !callbackPending else { lock.unlock(); return }
        callbackPending = true
        lock.unlock()
        DispatchQueue.main.async { [weak self] in
            guard let self = self else { return }
            self.lock.lock()
            self.callbackPending = false
            self.lock.unlock()
            self.mappingChanged()
        }
    }

    @MainActor
    private func requestRefresh(_ reason: String) {
        lock.lock()
        guard stream != nil else { lock.unlock(); return }
        acceptingFrames = false
        mapping = nil
        revision &+= 1
        lock.unlock()
        encoder.clear()
        notifyMappingChanged()
        refreshPending = true
        log("geometry_invalidated", ["reason": reason])
        guard refreshTask == nil else { return }
        let currentOperation = operation
        refreshTask = Task { @MainActor [weak self] in
            guard let self = self else { return }
            defer { if self.operation == currentOperation { self.refreshTask = nil } }
            while self.refreshPending && !Task.isCancelled && self.operation == currentOperation {
                self.refreshPending = false
                let (selected, activeStream) = self.withState { (self.target, self.stream) }
                guard let selected = selected, let activeStream = activeStream else { return }
                do {
                    let prepared = try await self.prepare(selected)
                    guard !Task.isCancelled, self.operation == currentOperation else { return }
                    try await activeStream.updateContentFilter(prepared.filter)
                    try await activeStream.updateConfiguration(prepared.configuration)
                    guard !Task.isCancelled, self.operation == currentOperation else { return }
                    self.withState {
                        self.plan = prepared
                        self.acceptingFrames = !self.refreshPending
                    }
                    self.installAXObserver(pid: selected.pid)
                    self.log("geometry_updated", self.snapshot())
                } catch {
                    self.log("geometry_update_error", ["error": String(describing: error)])
                    // Remain unmappable until another event or explicit attach.
                }
            }
        }
    }

    @MainActor
    private func installObservers(pid: Int32) {
        displayObserver = NotificationCenter.default.addObserver(
            forName: NSApplication.didChangeScreenParametersNotification, object: nil, queue: .main
        ) { [weak self] _ in
            MainActor.assumeIsolated { self?.requestRefresh("display_parameters_changed") }
        }
        installAXObserver(pid: pid)
    }

    @MainActor
    private func installAXObserver(pid: Int32) {
        if let observer = axObserver { CFRunLoopRemoveSource(CFRunLoopGetMain(), AXObserverGetRunLoopSource(observer), .commonModes) }
        axObserver = nil
        axElements = []
        var created: AXObserver?
        let result = AXObserverCreate(pid, { _, _, notification, refcon in
            guard let refcon = refcon else { return }
            let owner = Unmanaged<CaptureEngine>.fromOpaque(refcon).takeUnretainedValue()
            let reason = notification as String
            DispatchQueue.main.async { [weak owner] in owner?.requestRefresh("ax_" + reason) }
        }, &created)
        guard result == .success, let observer = created else {
            log("ax_observer_unavailable", ["status": result.rawValue, "pid": pid])
            return
        }
        let application = AXUIElementCreateApplication(pid)
        var value: CFTypeRef?
        AXUIElementCopyAttributeValue(application, kAXWindowsAttribute as CFString, &value)
        let windows = value as? [AXUIElement] ?? []
        axElements = [application] + windows
        var registration: [String: Int] = [:]
        let context = Unmanaged.passUnretained(self).toOpaque()
        for name in [kAXWindowCreatedNotification, kAXFocusedWindowChangedNotification] {
            registration[name] = Int(AXObserverAddNotification(observer, application, name as CFString, context).rawValue)
        }
        for window in windows {
            for name in [kAXMovedNotification, kAXResizedNotification, kAXUIElementDestroyedNotification,
                         kAXWindowMiniaturizedNotification, kAXWindowDeminiaturizedNotification] {
                let status = AXObserverAddNotification(observer, window, name as CFString, context)
                if status != .success { registration[name] = Int(status.rawValue) }
            }
        }
        axObserver = observer
        CFRunLoopAddSource(CFRunLoopGetMain(), AXObserverGetRunLoopSource(observer), .commonModes)
        log("ax_observer_installed", ["pid": pid, "windows": windows.count, "registration_status": registration])
    }

    @MainActor
    private func removeObservers() {
        if let observer = displayObserver { NotificationCenter.default.removeObserver(observer) }
        displayObserver = nil
        if let observer = axObserver { CFRunLoopRemoveSource(CFRunLoopGetMain(), AXObserverGetRunLoopSource(observer), .commonModes) }
        axObserver = nil
        axElements = []
    }

    private func rejectFrame(_ reason: String, revision rejectedRevision: UInt64, fields: [String: Any] = [:]) {
        lock.lock()
        let shouldLog = lastRejectedRevision != rejectedRevision
        lastRejectedRevision = rejectedRevision
        lock.unlock()
        if shouldLog {
            var data = fields
            data["reason"] = reason
            data["generation"] = rejectedRevision
            log("frame_geometry_rejected", data)
        }
    }

    func stream(_ stream: SCStream, didStopWithError error: Error) {
        lock.lock()
        let current = self.stream === stream
        if current { acceptingFrames = false; mapping = nil; revision &+= 1 }
        lock.unlock()
        if current {
            encoder.clear()
            log("capture_error", ["error": String(describing: error)])
            notifyMappingChanged()
        }
    }

    func stream(_ stream: SCStream, didOutputSampleBuffer sampleBuffer: CMSampleBuffer, of type: SCStreamOutputType) {
        let callbackNS = VideoClock.now()
        guard type == .screen, sampleBuffer.isValid,
              let attachments = CMSampleBufferGetSampleAttachmentsArray(sampleBuffer, createIfNecessary: false) as? [[SCStreamFrameInfo: Any]],
              let attachment = attachments.first else { return }
        let status = (attachment[.status] as? NSNumber)?.intValue ?? -1
        if lastStatus != status { lastStatus = status; log("capture_frame_status", ["status": status]) }
        guard status == SCFrameStatus.complete.rawValue, let pixels = sampleBuffer.imageBuffer else { return }
        lock.lock()
        let ready = acceptingFrames && self.stream === stream
        let selected = target
        let prepared = plan
        let frameRevision = revision
        lock.unlock()
        guard ready, let selected = selected, let prepared = prepared else { return }
        autoreleasepool {
            let bufferWidth = CVPixelBufferGetWidth(pixels)
            let bufferHeight = CVPixelBufferGetHeight(pixels)
            guard bufferWidth == prepared.configuration.width, bufferHeight == prepared.configuration.height else {
                rejectFrame("awaiting_configured_buffer_size", revision: frameRevision,
                            fields: ["buffer_width": bufferWidth, "buffer_height": bufferHeight])
                return
            }
            guard let contentRect = Self.attachmentRect(attachment[.contentRect]), Self.finiteRect(contentRect),
                  let scale = (attachment[.scaleFactor] as? NSNumber)?.doubleValue, scale.isFinite, scale > 0,
                  let contentScale = (attachment[.contentScale] as? NSNumber)?.doubleValue,
                  contentScale.isFinite, contentScale > 0 else {
                rejectFrame("missing_content_geometry", revision: frameRevision)
                return
            }
            // SCK's attachment rectangle is in scaled points. Chromium's SCK
            // parser multiplies all four components by scaleFactor for pixels.
            let rawPixels = CGRect(x: contentRect.minX * scale, y: contentRect.minY * scale,
                                   width: contentRect.width * scale, height: contentRect.height * scale)
            let surface = CGRect(x: 0, y: 0, width: bufferWidth, height: bufferHeight)
            let crop = rawPixels.integral.intersection(surface)
            guard Self.finiteRect(crop), Self.sameRect(rawPixels, crop, tolerance: 1.1) else {
                rejectFrame("content_crop_outside_surface", revision: frameRevision,
                            fields: ["content_rect": Self.array(contentRect), "scale_factor": scale])
                return
            }
            let sourceRect: CGRect
            if selected.mode == "window" {
                // With shadows and children excluded, logical content must
                // match this selected CG window. Never guess around a mismatch.
                guard abs(contentRect.width / contentScale - prepared.sourceRect.width) <= 2,
                      abs(contentRect.height / contentScale - prepared.sourceRect.height) <= 2 else {
                    rejectFrame("window_content_geometry_mismatch", revision: frameRevision,
                                fields: ["content_rect": Self.array(contentRect), "content_scale": contentScale,
                                         "source_rect": Self.array(prepared.sourceRect)])
                    return
                }
                sourceRect = prepared.sourceRect
            } else {
                // Display-filter image coordinates share the configured full
                // display surface, including any excluded application's area.
                sourceRect = CGRect(
                    x: prepared.sourceRect.minX + crop.minX / CGFloat(bufferWidth) * prepared.sourceRect.width,
                    y: prepared.sourceRect.minY + crop.minY / CGFloat(bufferHeight) * prepared.sourceRect.height,
                    width: crop.width / CGFloat(bufferWidth) * prepared.sourceRect.width,
                    height: crop.height / CGFloat(bufferHeight) * prepared.sourceRect.height)
            }
            let ciCrop = CGRect(x: crop.minX, y: CGFloat(bufferHeight) - crop.maxY, width: crop.width, height: crop.height)
            let image = CIImage(cvPixelBuffer: pixels).cropped(to: ciCrop)
                .transformed(by: CGAffineTransform(translationX: -ciCrop.minX, y: -ciCrop.minY))
            lock.lock()
            guard acceptingFrames, self.stream === stream, revision == frameRevision else { lock.unlock(); return }
            let oldMapping = mapping
            let changed = oldMapping == nil || !Self.sameRect(oldMapping!.sourceRect, sourceRect) ||
                !Self.sameRect(oldMapping!.pixelCrop, crop) || oldMapping!.scaleFactor != scale || oldMapping!.contentScale != contentScale
            if changed {
                mappingSerial &+= 1
                mapping = Mapping(id: mappingSerial, sourceRect: sourceRect, pixelCrop: crop,
                                  width: Int(crop.width), height: Int(crop.height), scaleFactor: scale, contentScale: contentScale)
            }
            let current = mapping!
            sequence &+= 1
            let seq = sequence
            lock.unlock()
            if changed { notifyMappingChanged() }
            var metadata: [String: Any] = [
                "type": "frame", "capture_seq": seq, "width": current.width, "height": current.height,
                "mapping_id": current.id, "generation": frameRevision, "mode": selected.mode, "pid": selected.pid,
                "source_rect": Self.array(sourceRect), "content_rect": Self.array(contentRect),
                "pixel_crop_rect": Self.array(crop), "scale_factor": scale, "content_scale": contentScale,
                "point_pixel_scale": prepared.scale, "filter_content_rect": Self.array(prepared.filterRect),
                "display_id": prepared.displayID, "buffer_width": bufferWidth, "buffer_height": bufferHeight,
                "uptime": ProcessInfo.processInfo.systemUptime, "pts": sampleBuffer.presentationTimeStamp.seconds,
                "coordinate_space": "quartz_global_points_top_left",
                "image_coordinate_space": videoOptions.codec == "jpeg" ? "cropped_jpeg_pixels_top_left" : "visible_image_pixels_top_left",
                "geometry_validation": "configuration_and_attachments_checked_input_rechecks_current_geometry",
                "timings_clock": "mac_mach_absolute_time_ns",
                "timings_clock_note": "host clock excludes sleep; not Rust host/client process-relative time"
            ]
            if let identifier = selected.windowID { metadata["window_id"] = identifier }
            if let rectangle = Self.attachmentRect(attachment[.screenRect]) { metadata["screen_rect_attachment"] = Self.array(rectangle) }
            if let rectangle = Self.attachmentRect(attachment[.boundingRect]) { metadata["bounding_rect_attachment"] = Self.array(rectangle) }
            // Use SCK's documented mach display time rather than assuming a
            // foreign sample timebase is identical to the local host clock.
            guard let displayTime = attachment[.displayTime] as? NSNumber else {
                log("capture_timing_missing", [:]); return
            }
            let ptsNS = VideoClock.systemUnits(displayTime.uint64Value)
            metadata["display_time"] = displayTime
            metadata["capture_pts_source"] = "SCStreamFrameInfo.displayTime"
            metadata["timings"] = ["capture_pts_ns": ptsNS, "capture_callback_ns": callbackNS]
            encoder.submit(VideoImage(image: image, metadata: metadata,
                                      presentationTime: CMTime(value: ptsNS, timescale: 1_000_000_000)))
        }
    }
}
