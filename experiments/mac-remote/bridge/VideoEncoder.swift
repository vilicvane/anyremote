import Foundation
import CoreImage
import ImageIO
import VideoToolbox

struct VideoOptions {
    let codec: String
    let fps: Int
    let bitrate: Int
    let h264Mode: String

    init(codec: String, fps: Int, bitrate: Int, h264Mode: String = "high-low-latency") throws {
        guard ["jpeg", "h264"].contains(codec), (1...60).contains(fps),
              (100_000...200_000_000).contains(bitrate),
              ["constrained-baseline", "high", "high-low-latency"].contains(h264Mode) else {
            throw bridgeError("Expected --codec jpeg|h264 --fps 1..60 --bitrate 100000..200000000 (bits/s)")
        }
        self.codec = codec; self.fps = fps; self.bitrate = bitrate
        self.h264Mode = h264Mode
    }
}

// All video timing uses the host clock (mach_absolute_time), which excludes sleep.
// SCK displayTime is explicitly documented in this same domain.
enum VideoClock {
    static func nanoseconds(_ time: CMTime) -> Int64 {
        CMTimeConvertScale(time, timescale: 1_000_000_000, method: .default).value
    }
    static func now() -> Int64 { nanoseconds(CMClockGetTime(CMClockGetHostTimeClock())) }
    static func systemUnits(_ ticks: UInt64) -> Int64 {
        nanoseconds(CMClockMakeHostTimeFromSystemUnits(ticks))
    }
}

struct VideoImage {
    let image: CIImage
    let metadata: [String: Any]
    let presentationTime: CMTime
}

// One encode in flight, one replaceable unencoded image, and one retained latest
// source (usually the same image) for event-driven recovery on a static screen.
// Replacing an unencoded image cannot break H.264 reference dependencies.
final class VideoEncoder {
    private struct Job {
        let value: VideoImage
        let sourceSerial: UInt64
        let replay: Bool
    }
    private let options: VideoOptions
    private let output: (BridgeFrame) -> Bool
    private let log: (String, [String: Any]) -> Void
    private let queue = DispatchQueue(label: "dev.anyremote.video.encode", qos: .userInitiated)
    private let context = CIContext()
    private let colorSpace = CGColorSpace(name: CGColorSpace.sRGB)!
    private let lock = NSLock()
    private var pending: Job?
    private var latest: Job?
    private var working = false
    private var sourceSerial: UInt64 = 0
    private var requestedIDR: UInt64 = 1
    private var satisfiedIDR: UInt64 = 0
    private var delivery: VideoDeliveryGate
    // The following state is owned only by queue.
    private var session: VTCompressionSession?
    private var sessionKey = ""
    private var codecGeneration: UInt64 = 0
    private var codecSequence: UInt64 = 0
    private var transportSequence: UInt64 = 0
    private var activeToken: UInt64 = 0
    private var tokenSerial: UInt64 = 0
    private var lastPTS = CMTime.invalid
    private var hardwareVerified = false
    private var encoderID = "unavailable"
    private var verificationUnavailableReason = ""
    private var hardwareEvidence = "unavailable"

    init(options: VideoOptions, deliveryCredit: Bool = false, log: @escaping (String, [String: Any]) -> Void,
         output: @escaping (BridgeFrame) -> Bool) {
        self.options = options; self.log = log; self.output = output
        delivery = VideoDeliveryGate(enabled: deliveryCredit && options.codec == "h264")
    }

    deinit { if let session { VTCompressionSessionInvalidate(session) } }

    func submit(_ image: VideoImage) {
        lock.lock()
        guard !delivery.enabled || delivery.session != nil else { lock.unlock(); return }
        let job = Job(value: image, sourceSerial: sourceSerial, replay: false)
        pending = job; latest = job
        delivery.sourceArrived()
        let start = !working && delivery.mayEncode
        if start { working = true }
        lock.unlock()
        if start { queue.async { self.next() } }
    }

    func clear() {
        lock.lock()
        sourceSerial &+= 1; pending = nil; latest = nil; requestedIDR &+= 1
        let waiting = delivery.waiting
        delivery.clearSource()
        lock.unlock()
        if let waiting { log("video_credit_draining", ["seq": waiting.ticket.seq, "reason": "source_cleared"]) }
    }

    func setDeliverySession(_ session: UUID?) {
        lock.lock()
        guard delivery.session != session else { lock.unlock(); return }
        sourceSerial &+= 1; pending = nil; latest = nil; requestedIDR &+= 1
        let retired = delivery.waiting
        delivery.setSession(session)
        lock.unlock()
        log("video_delivery_session", ["connected": session != nil,
            "retired_seq": retired.map { $0.ticket.seq as Any } ?? NSNull()])
    }

    func deliverySnapshot() -> [String: Any] {
        lock.lock(); defer { lock.unlock() }
        return ["enabled": delivery.enabled, "connected": delivery.session != nil,
            "waiting_seq": delivery.waiting.map { $0.ticket.seq as Any } ?? NSNull(),
            "pending_raw": pending != nil, "encoding": working]
    }

    func receivedDelivery(_ receipt: VideoDeliveryReceipt, session: UUID) {
        lock.lock()
        guard let waiting = delivery.receive(receipt.ticket, session: session) else {
            lock.unlock()
            log("video_delivery_ignored", ["seq": receipt.ticket.seq, "reason": "stale_or_wrong_credit"])
            return
        }
        if !receipt.delivered {
            requestedIDR &+= 1
            if pending == nil, let latest, delivery.takeReplayAllowance() {
                pending = Job(value: latest.value, sourceSerial: latest.sourceSerial, replay: true)
            }
        }
        let start = !working && pending != nil && delivery.mayEncode
        if start { working = true }
        lock.unlock()
        log("video_delivery", ["seq": receipt.ticket.seq,
            "codec_generation": receipt.ticket.codecGeneration, "codec_sequence": receipt.ticket.codecSequence,
            "delivered": receipt.delivered, "reason": receipt.reason,
            "credit_wait_ns": VideoClock.now() - waiting.startedNS,
            "meaning": "host_transport_receipt_not_decode_or_present"])
        if start { queue.async { self.next() } }
    }

    func noteOutputLoss(reason: String) {
        guard options.codec == "h264" else { return }
        lock.lock(); requestedIDR &+= 1; lock.unlock()
        // Do not spin reencoding into a blocked/missing frame peer. The next
        // capture or explicit receiver recovery request will encode an IDR.
        log("video_dependency_lost", ["reason": reason])
    }

    @discardableResult
    func requestKeyframe(reason: String) -> [String: Any] {
        guard options.codec == "h264" else { return ["requested": false, "codec": options.codec] }
        lock.lock()
        requestedIDR &+= 1
        let request = requestedIDR
        if pending == nil, let latest {
            // Keep original capture timing; only the new AU PTS advances.
            pending = Job(value: latest.value, sourceSerial: latest.sourceSerial, replay: true)
        }
        let start = !working && pending != nil && delivery.mayEncode
        if start { working = true }
        let hasImage = latest != nil
        lock.unlock()
        log("keyframe_requested", ["reason": reason, "request": request, "latest_image": hasImage])
        if start { queue.async { self.next() } }
        return ["requested": true, "request": request, "latest_image": hasImage,
                "recovery_confirmed": false, "codec": options.codec]
    }

    private func next() {
        lock.lock()
        guard delivery.mayEncode, let job = pending else { working = false; lock.unlock(); return }
        pending = nil
        lock.unlock()
        autoreleasepool {
            do { try encode(job) }
            catch {
                log("video_encoding_failed", ["error": error.localizedDescription])
                discardSession()
                // Retry only a newly captured or explicitly requested source.
                lock.lock(); requestedIDR &+= 1; lock.unlock()
                queue.async { self.next() }
            }
        }
    }

    // A processing failure leaves the codec state unproven. Delivery failure is
    // different: it keeps this session and requests an IDR in the same generation.
    private func discardSession() {
        if let session { VTCompressionSessionInvalidate(session) }
        session = nil; sessionKey = ""; activeToken = 0; lastPTS = .invalid
    }

    private func requireStatus(_ status: OSStatus, _ operation: String) throws {
        guard status == noErr else { throw bridgeError("\(operation): OSStatus \(status)") }
    }

    private func configure(width: Int, height: Int, key: String) throws {
        if sessionKey == key, session != nil { return }
        if let session { VTCompressionSessionInvalidate(session) }
        session = nil; sessionKey = ""; hardwareVerified = false; lastPTS = .invalid
        encoderID = "unavailable"; verificationUnavailableReason = ""
        hardwareEvidence = "unavailable"
        var created: VTCompressionSession?
        var specification: [CFString: Any] = [kVTVideoEncoderSpecification_RequireHardwareAcceleratedVideoEncoder: true]
        if options.h264Mode == "high-low-latency" {
            specification[kVTVideoEncoderSpecification_EnableLowLatencyRateControl] = true
        }
        let attributes = [kCVPixelBufferPixelFormatTypeKey: kCVPixelFormatType_32BGRA,
                          kCVPixelBufferWidthKey: width, kCVPixelBufferHeightKey: height,
                          kCVPixelBufferIOSurfacePropertiesKey: [:]] as CFDictionary
        try requireStatus(VTCompressionSessionCreate(allocator: kCFAllocatorDefault, width: Int32(width), height: Int32(height),
            codecType: kCMVideoCodecType_H264, encoderSpecification: specification as CFDictionary, imageBufferAttributes: attributes,
            compressedDataAllocator: nil, outputCallback: nil, refcon: nil, compressionSessionOut: &created), "VTCompressionSessionCreate")
        guard let created else { throw bridgeError("VideoToolbox returned no session") }
        var complete = false
        defer { if !complete { VTCompressionSessionInvalidate(created) } }
        func diagnostic(_ phase: String) {
            var values: [String: Any] = ["phase": phase, "h264_mode": options.h264Mode]
            for (key, name) in [(kVTCompressionPropertyKey_UsingHardwareAcceleratedVideoEncoder, "hardware"),
                                (kVTCompressionPropertyKey_EncoderID, "encoder_id")] {
                var property: Unmanaged<CFTypeRef>?
                let status = VTSessionCopyProperty(created, key: key, allocator: nil, valueOut: &property)
                values[name + "_status"] = status
                if let property { values[name] = property.takeRetainedValue() }
            }
            var supported: CFDictionary?
            let status = VTSessionCopySupportedPropertyDictionary(created, supportedPropertyDictionaryOut: &supported)
            values["supported_properties_status"] = status
            if let supported = supported as? [String: Any] {
                values["hardware_property_listed"] = supported[kVTCompressionPropertyKey_UsingHardwareAcceleratedVideoEncoder as String] != nil
            }
            log("video_encoder_selection_diagnostic", values)
        }
        diagnostic("created")
        func set(_ name: CFString, _ value: CFTypeRef) throws {
            try requireStatus(VTSessionSetProperty(created, key: name, value: value), name as String)
        }
        try set(kVTCompressionPropertyKey_RealTime, kCFBooleanTrue)
        try set(kVTCompressionPropertyKey_AllowFrameReordering, kCFBooleanFalse)
        // Baseline cannot contain B slices; High also explicitly forbids reorder.
        // The tested M1 encoder does not
        // support MaxFrameDelayCount; explicitly complete our sole submission.
        let profile = options.h264Mode == "constrained-baseline" ?
            kVTProfileLevel_H264_ConstrainedBaseline_AutoLevel : kVTProfileLevel_H264_High_AutoLevel
        try set(kVTCompressionPropertyKey_ProfileLevel, profile)
        try set(kVTCompressionPropertyKey_ExpectedFrameRate, options.fps as CFNumber)
        try set(kVTCompressionPropertyKey_AverageBitRate, options.bitrate as CFNumber)
        // Match the formal Windows encoder's frame-count GOP, independent of fps.
        try set(kVTCompressionPropertyKey_MaxKeyFrameInterval, 120 as CFNumber)
        try set(kVTCompressionPropertyKey_ColorPrimaries, kCVImageBufferColorPrimaries_ITU_R_709_2)
        try set(kVTCompressionPropertyKey_TransferFunction, kCVImageBufferTransferFunction_ITU_R_709_2)
        try set(kVTCompressionPropertyKey_YCbCrMatrix, kCVImageBufferYCbCrMatrix_ITU_R_709_2)
        diagnostic("configured")
        try requireStatus(VTCompressionSessionPrepareToEncodeFrames(created), "VTCompressionSessionPrepareToEncodeFrames")
        diagnostic("prepared")
        var hardware: Unmanaged<CFTypeRef>?
        let hardwareStatus = VTSessionCopyProperty(created, key: kVTCompressionPropertyKey_UsingHardwareAcceleratedVideoEncoder,
                                                  allocator: nil, valueOut: &hardware)
        let hardwareValue = hardware?.takeRetainedValue() as? Bool
        hardwareVerified = hardwareStatus == noErr && hardwareValue == true
        var identifier: Unmanaged<CFTypeRef>?
        let identifierStatus = VTSessionCopyProperty(created, key: kVTCompressionPropertyKey_EncoderID,
                                                     allocator: nil, valueOut: &identifier)
        encoderID = identifier?.takeRetainedValue() as? String ?? "unavailable"
        var encoderList: CFArray?
        let listStatus = VTCopyVideoEncoderList(nil, &encoderList)
        var listEvidence: [String: Any] = ["encoder_id": encoderID, "encoder_id_status": identifierStatus,
            "list_status": listStatus, "matched": false]
        if let entries = encoderList as? [[String: Any]],
           let entry = entries.first(where: { $0[kVTVideoEncoderList_EncoderID as String] as? String == encoderID }) {
            listEvidence["matched"] = true
            listEvidence["hardware_property_present"] = entry[kVTVideoEncoderList_IsHardwareAccelerated as String] != nil
            listEvidence["hardware"] = entry[kVTVideoEncoderList_IsHardwareAccelerated as String]
            listEvidence["name"] = entry[kVTVideoEncoderList_EncoderName as String]
        }
        log("video_encoder_list_diagnostic", listEvidence)
        if !hardwareVerified {
            // Apple documents this mode as hardware-only. This RTVC encoder
            // does not expose the optional hardware property. Keep that evidence
            // distinct from a successful Boolean readback; never accept false.
            guard options.h264Mode == "high-low-latency",
                  hardwareStatus == kVTPropertyNotSupportedErr,
                  hardwareValue == nil, identifierStatus == noErr,
                  encoderID == "com.apple.videotoolbox.videoencoder.h264.rtvc" else {
                throw bridgeError("Hardware encoder readback was not true: OSStatus \(hardwareStatus)")
            }
            verificationUnavailableReason = "UsingHardwareAcceleratedVideoEncoder unsupported by selected rtvc encoder"
            hardwareEvidence = "apple_low_latency_contract_and_rtvc_encoder_id"
        } else {
            hardwareEvidence = "using_hardware_property_readback"
        }
        var profileReadback: Unmanaged<CFTypeRef>?
        try requireStatus(VTSessionCopyProperty(created, key: kVTCompressionPropertyKey_ProfileLevel,
            allocator: nil, valueOut: &profileReadback), "Read profile property")
        let actualProfile = profileReadback?.takeRetainedValue() as? String ?? "unavailable"
        session = created; sessionKey = key
        codecGeneration &+= 1; codecSequence = 0
        lock.lock(); requestedIDR &+= 1; lock.unlock()
        log("video_encoder_created", ["codec_generation": codecGeneration, "coded_width": width, "coded_height": height,
            "hardware_required": true, "hardware_verified": hardwareVerified,
            "encoder_id": encoderID, "verification_unavailable_reason": verificationUnavailableReason,
            "hardware_evidence": hardwareEvidence,
            "realtime": true, "allow_reordering": false,
            "profile": profile as String, "profile_readback": actualProfile, "h264_mode": options.h264Mode,
            "low_latency_rate_control": options.h264Mode == "high-low-latency", "max_in_flight_submissions": 1,
            "complete_each_submission": true, "fps": options.fps, "bitrate": options.bitrate])
        complete = true
    }

    private func encode(_ job: Job) throws {
        let value = job.value
        let width = value.metadata["width"] as! Int, height = value.metadata["height"] as! Int
        var metadata = value.metadata
        var timings = metadata["timings"] as? [String: Any] ?? [:]
        let start = VideoClock.now()
        timings["encode_start_ns"] = start
        var pts = job.replay ? CMTime(value: start, timescale: 1_000_000_000) : value.presentationTime
        if lastPTS.isValid, CMTimeCompare(pts, lastPTS) <= 0 { pts = CMTimeAdd(lastPTS, CMTime(value: 1, timescale: 10_000_000)) }
        metadata["codec"] = options.codec
        metadata["frame_rate"] = [options.fps, 1]
        metadata["pts_100ns"] = CMTimeConvertScale(pts, timescale: 10_000_000, method: .default).value
        metadata["duration_100ns"] = 10_000_000 / options.fps
        metadata["reencoded_latest_image"] = job.replay
        if options.codec == "jpeg" {
            let quality = CIImageRepresentationOption(rawValue: kCGImageDestinationLossyCompressionQuality as String)
            guard let data = context.jpegRepresentation(of: value.image, colorSpace: colorSpace, options: [quality: 0.8]) else {
                throw bridgeError("JPEG encoding failed")
            }
            timings["encode_end_ns"] = VideoClock.now(); metadata["timings"] = timings
            metadata["encoding"] = "experimental_full_frame_jpeg_quality_0.8"
            transportSequence &+= 1; metadata["seq"] = transportSequence
            lock.lock()
            let current = sourceSerial == job.sourceSerial, destination = delivery.session
            lock.unlock()
            if current { _ = output(BridgeFrame(metadata: metadata, payload: data, deliverySession: destination)) }
            queue.async { self.next() }
            return
        }
        let codedWidth = max(48, (width + 15) & ~15), codedHeight = max(48, (height + 15) & ~15)
        let key = "\(job.sourceSerial):\(metadata["generation"] ?? 0):\(width)x\(height)"
        try configure(width: codedWidth, height: codedHeight, key: key)
        timings["pixel_prepare_start_ns"] = VideoClock.now()
        guard let session, let pool = VTCompressionSessionGetPixelBufferPool(session) else { throw bridgeError("Missing encoder pixel buffer pool") }
        var buffer: CVPixelBuffer?
        try requireStatus(CVPixelBufferPoolCreatePixelBuffer(kCFAllocatorDefault, pool, &buffer), "Create encoder pixel buffer")
        guard let buffer else { throw bridgeError("Missing encoder pixel buffer") }
        // The coded dimensions follow the public Windows decoder contract. Visible
        // pixels occupy its top-left; only the right/bottom padding is black.
        let bounds = CGRect(x: 0, y: 0, width: codedWidth, height: codedHeight)
        let image = value.image.transformed(by: CGAffineTransform(translationX: 0, y: CGFloat(codedHeight - height)))
            .composited(over: CIImage(color: .black).cropped(to: bounds))
        context.render(image, to: buffer, bounds: bounds, colorSpace: colorSpace)
        timings["pixel_prepare_end_ns"] = VideoClock.now()
        lock.lock(); let request = requestedIDR; let forceIDR = request > satisfiedIDR; lock.unlock()
        tokenSerial &+= 1; activeToken = tokenSerial
        let token = activeToken, generation = codecGeneration
        lastPTS = pts
        metadata["coded_width"] = codedWidth; metadata["coded_height"] = codedHeight
        metadata["codec_generation"] = generation; metadata["encoder_submission_id"] = token
        metadata["encoding"] = "videotoolbox_h264_annexb"
        metadata["hardware_verified"] = hardwareVerified
        metadata["hardware_required"] = true
        metadata["encoder_id"] = encoderID
        metadata["verification_unavailable_reason"] = verificationUnavailableReason
        metadata["hardware_evidence"] = hardwareEvidence
        metadata["keyframe_requested"] = forceIDR
        metadata["keyframe_request"] = request
        let properties = forceIDR ? [kVTEncodeFrameOptionKey_ForceKeyFrame: true] as CFDictionary : nil
        var flags = VTEncodeInfoFlags()
        timings["vt_submit_ns"] = VideoClock.now()
        let submittedMetadata = metadata, submittedTimings = timings
        let status = VTCompressionSessionEncodeFrame(session, imageBuffer: buffer, presentationTimeStamp: pts,
            duration: CMTime(value: 1, timescale: Int32(options.fps)), frameProperties: properties, infoFlagsOut: &flags) {
                status, flags, sample in
                let end = VideoClock.now()
                self.queue.async {
                    self.completed(token: token, job: job, request: request, status: status, flags: flags,
                        sample: sample, metadata: submittedMetadata, timings: submittedTimings, end: end)
                }
            }
        if status != noErr || flags.contains(.frameDropped) {
            queue.async { self.completed(token: token, job: job, request: request, status: status,
                flags: flags, sample: nil, metadata: submittedMetadata, timings: submittedTimings, end: VideoClock.now()) }
        } else {
            // Force this one frame out now, never wait for another capture to
            // fill the VT window. This runs only on the private encode queue.
            let completed = VTCompressionSessionCompleteFrames(session, untilPresentationTimeStamp: pts)
            if completed != noErr {
                queue.async { self.completed(token: token, job: job, request: request, status: completed,
                    flags: [], sample: nil, metadata: submittedMetadata, timings: submittedTimings, end: VideoClock.now()) }
            }
        }
    }

    private func completed(token: UInt64, job: Job, request: UInt64, status: OSStatus, flags: VTEncodeInfoFlags,
                           sample: CMSampleBuffer?, metadata original: [String: Any], timings originalTimings: [String: Any], end: Int64) {
        guard activeToken == token else { return }
        activeToken = 0
        defer { next() }
        do {
            try requireStatus(status, "VT output callback")
            // A successful callback may deliberately drop the source frame and
            // return no sample. This is not a lost compressed reference or an
            // encoder failure: keep the session and pending IDR demand intact.
            if flags.contains(.frameDropped) {
                log("video_frame_dropped", ["encoder_submission_id": original["encoder_submission_id"] ?? 0,
                    "codec_generation": original["codec_generation"] ?? 0, "status": status,
                    "flags": flags.rawValue, "sample_present": sample != nil,
                    "keyframe_requested": original["keyframe_requested"] ?? false,
                    "keyframe_request": original["keyframe_request"] ?? 0,
                    "pts_100ns": original["pts_100ns"] ?? 0])
                return
            }
            guard let sample, CMSampleBufferDataIsReady(sample) else {
                throw bridgeError("Successful VT callback lacks a ready sample without frameDropped")
            }
            let (data, idr) = try Self.annexB(sample)
            if codecSequence == 0, let session {
                var hardware: Unmanaged<CFTypeRef>?
                let status = VTSessionCopyProperty(session, key: kVTCompressionPropertyKey_UsingHardwareAcceleratedVideoEncoder,
                                                  allocator: nil, valueOut: &hardware)
                var fields: [String: Any] = ["phase": "after_first_output", "hardware_status": status,
                                            "encoder_id": encoderID, "hardware_verified": hardwareVerified]
                if let hardware { fields["hardware"] = hardware.takeRetainedValue() }
                log("video_encoder_selection_diagnostic", fields)
            }
            var metadata = original, timings = originalTimings
            // Only actual Annex B AUs participate in the dependency sequence.
            // Submitted raw images, including legal drops, use their own ID.
            codecSequence &+= 1; metadata["codec_sequence"] = codecSequence
            timings["encode_end_ns"] = end; metadata["timings"] = timings
            metadata["is_keyframe"] = idr
            transportSequence &+= 1; metadata["seq"] = transportSequence
            lock.lock()
            let current = sourceSerial == job.sourceSerial
            if current && idr { satisfiedIDR = max(satisfiedIDR, request) }
            let ticket = VideoDeliveryGate.Ticket(seq: transportSequence,
                codecGeneration: codecGeneration, codecSequence: codecSequence)
            let credit = current && delivery.reserve(ticket, now: VideoClock.now())
            let destination = delivery.session
            metadata["delivery_credit"] = delivery.enabled
            lock.unlock()
            guard current else { return }
            if credit { log("video_credit_wait", ["seq": ticket.seq,
                "codec_generation": ticket.codecGeneration, "codec_sequence": ticket.codecSequence]) }
            if !output(BridgeFrame(metadata: metadata, payload: data, deliverySession: destination)) {
                lock.lock()
                // Source clear can race between reserve and the output callback.
                // This AU never reached the host: drain only its exact credit,
                // even when the source changed, or the next attachment deadlocks.
                _ = delivery.withdraw(ticket)
                if sourceSerial == job.sourceSerial {
                    pending = nil
                    requestedIDR &+= 1
                }
                lock.unlock()
                log("video_dependency_lost", ["seq": ticket.seq, "reason": "encoded_output_rejected",
                    "automatic_replay": false])
            }
        } catch {
            log("video_output_failed", ["error": error.localizedDescription,
                "encoder_submission_id": original["encoder_submission_id"] ?? 0,
                "codec_generation": original["codec_generation"] ?? 0, "status": status,
                "flags": flags.rawValue, "sample_present": sample != nil,
                "sample_ready": sample.map { CMSampleBufferDataIsReady($0) } ?? false])
            discardSession()
            lock.lock(); requestedIDR &+= 1; lock.unlock()
        }
    }

    private static func annexB(_ sample: CMSampleBuffer) throws -> (Data, Bool) {
        guard let format = CMSampleBufferGetFormatDescription(sample), let block = CMSampleBufferGetDataBuffer(sample) else {
            throw bridgeError("H264 output lacks format or data")
        }
        var parameterCount = 0, headerLength: Int32 = 0
        var parameter: UnsafePointer<UInt8>?, parameterSize = 0
        guard CMVideoFormatDescriptionGetH264ParameterSetAtIndex(format, parameterSetIndex: 0,
            parameterSetPointerOut: &parameter, parameterSetSizeOut: &parameterSize,
            parameterSetCountOut: &parameterCount, nalUnitHeaderLengthOut: &headerLength) == noErr,
            (1...4).contains(headerLength) else { throw bridgeError("Invalid H264 parameter sets/header length") }
        var bytes = [UInt8](repeating: 0, count: CMBlockBufferGetDataLength(block))
        guard CMBlockBufferCopyDataBytes(block, atOffset: 0, dataLength: bytes.count, destination: &bytes) == noErr else {
            throw bridgeError("Unable to read H264 block buffer")
        }
        var cursor = 0, nalUnits: [Data] = [], idr = false
        while cursor < bytes.count {
            guard bytes.count - cursor >= Int(headerLength) else { throw bridgeError("Truncated H264 NAL length") }
            var count = 0
            for _ in 0..<headerLength { count = (count << 8) | Int(bytes[cursor]); cursor += 1 }
            guard count > 0, count <= bytes.count - cursor else { throw bridgeError("Invalid H264 NAL bounds") }
            idr = idr || (bytes[cursor] & 31) == 5
            nalUnits.append(Data(bytes[cursor..<(cursor + count)])); cursor += count
        }
        guard !nalUnits.isEmpty else { throw bridgeError("Empty H264 access unit") }
        var result = Data()
        let startCode: [UInt8] = [0, 0, 0, 1]
        if idr {
            var sawSPS = false, sawPPS = false
            for index in 0..<parameterCount {
                guard CMVideoFormatDescriptionGetH264ParameterSetAtIndex(format, parameterSetIndex: index,
                    parameterSetPointerOut: &parameter, parameterSetSizeOut: &parameterSize,
                    parameterSetCountOut: nil, nalUnitHeaderLengthOut: nil) == noErr,
                    let pointer = parameter, parameterSize > 0 else { throw bridgeError("Missing IDR parameter set") }
                sawSPS = sawSPS || pointer[0] & 31 == 7; sawPPS = sawPPS || pointer[0] & 31 == 8
                result.append(contentsOf: startCode); result.append(pointer, count: parameterSize)
            }
            guard sawSPS && sawPPS else { throw bridgeError("IDR is missing SPS/PPS") }
        }
        for nal in nalUnits { result.append(contentsOf: startCode); result.append(nal) }
        return (result, idr)
    }
}
