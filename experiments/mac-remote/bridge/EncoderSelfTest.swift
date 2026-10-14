import Foundation
import CoreImage
import CoreMedia
import Darwin

// Runs before NSApplication is initialized. Only synthetic pixels are used;
// this mode does not request TCC, open sockets, or touch another application's UI.
func runEncoderSelfTest(directory: String, options: VideoOptions, frames: Int, width: Int, height: Int) throws {
    guard directory.hasPrefix("/"), options.codec == "h264", (2...600).contains(frames),
          (48...4096).contains(width), (48...4096).contains(height) else {
        throw bridgeError("Self-test requires an absolute NEW directory, h264, 2..600 frames, and dimensions 48..4096")
    }
    guard !FileManager.default.fileExists(atPath: directory) else { throw bridgeError("Self-test output directory already exists") }
    try FileManager.default.createDirectory(atPath: directory, withIntermediateDirectories: false,
                                           attributes: [.posixPermissions: 0o700])
    let manifestURL = URL(fileURLWithPath: directory).appendingPathComponent("manifest.jsonl")
    let logURL = URL(fileURLWithPath: directory).appendingPathComponent("encoder.jsonl")
    guard FileManager.default.createFile(atPath: manifestURL.path, contents: nil, attributes: [.posixPermissions: 0o600]),
          FileManager.default.createFile(atPath: logURL.path, contents: nil, attributes: [.posixPermissions: 0o600]) else {
        throw bridgeError("Unable to create self-test metadata files")
    }
    let manifest = try FileHandle(forWritingTo: manifestURL), events = try FileHandle(forWritingTo: logURL)
    defer { try? manifest.close(); try? events.close() }
    let state = NSLock()
    var failure: Error?, received = 0, dropped = 0, idrSequences: [UInt64] = [], lastTransportSequence: UInt64 = 0
    var idrRequests: [UInt64] = [], recoveryRequest: UInt64 = 0
    var hardwareVerified = true
    var hardwareEvidence: [String: Any] = [:]
    let done = DispatchSemaphore(value: 0)
    func writeLine(_ fields: [String: Any], to file: FileHandle) throws {
        var data = try JSONSerialization.data(withJSONObject: fields, options: [.sortedKeys])
        data.append(10); try file.write(contentsOf: data)
    }
    let samplePoints = [[width / 4, height / 4], [3 * width / 4, height / 4],
                        [width / 4, 3 * height / 4], [3 * width / 4, 3 * height / 4]]
    let expectedBGRA = [[0, 0, 255, 255], [0, 255, 0, 255], [255, 0, 0, 255], [255, 255, 255, 255]]
    let encoder = VideoEncoder(options: options, log: { event, fields in
        state.lock(); defer { state.unlock() }
        var fields = fields; fields["event"] = event; fields["time_ns"] = VideoClock.now()
        do { try writeLine(fields, to: events) } catch { failure = error }
        if event == "video_frame_dropped" { dropped += 1; done.signal() }
        if event == "video_encoding_failed" || event == "video_output_failed" {
            failure = bridgeError("Self-test encoder failure: \(fields)"); done.signal()
        }
    }, output: { frame in
        state.lock(); defer { state.unlock(); done.signal() }
        do {
            guard let sequence = frame.metadata["seq"] as? UInt64, sequence > lastTransportSequence else {
                throw bridgeError("Transport seq did not increase, including static recovery")
            }
            lastTransportSequence = sequence
            guard frame.metadata["codec_sequence"] as? UInt64 == UInt64(received + 1) else {
                throw bridgeError("Output codec_sequence is not contiguous across legal source drops")
            }
            hardwareVerified = hardwareVerified && frame.metadata["hardware_verified"] as? Bool == true
            for key in ["encoder_id", "hardware_evidence", "verification_unavailable_reason"] { hardwareEvidence[key] = frame.metadata[key] }
            received += 1
            let name = String(format: "frame-%04d.h264", received)
            try frame.payload.write(to: URL(fileURLWithPath: directory).appendingPathComponent(name), options: .withoutOverwriting)
            var metadata = frame.metadata; metadata["file"] = name
            metadata["sample_points"] = samplePoints; metadata["expected_bgra"] = expectedBGRA
            metadata["sample_tolerance"] = 40
            try writeLine(metadata, to: manifest)
            if metadata["is_keyframe"] as? Bool == true {
                idrSequences.append(metadata["codec_sequence"] as! UInt64)
                idrRequests.append(metadata["keyframe_request"] as! UInt64)
            }
            return true
        } catch { failure = error; return false }
    })
    // CI uses bottom-left coordinates. Manifest expectations use visible top-left.
    let colors = [CIColor(red: 1, green: 0, blue: 0), CIColor(red: 0, green: 1, blue: 0),
                  CIColor(red: 0, green: 0, blue: 1), CIColor(red: 1, green: 1, blue: 1)]
    var image = CIImage(color: .black).cropped(to: CGRect(x: 0, y: 0, width: width, height: height))
    for index in 0..<4 {
        let left = index % 2 == 0 ? 0 : width / 2
        let top = index < 2 ? 0 : height / 2
        let right = index % 2 == 0 ? width / 2 : width
        let bottom = index < 2 ? height / 2 : height
        let rect = CGRect(x: left, y: height - bottom, width: right - left, height: bottom - top)
        image = CIImage(color: colors[index]).cropped(to: rect).composited(over: image)
    }
    for index in 0..<frames {
        if index == frames / 2 {
            // Exercise a recovery request with no fresh source frame. It must
            // produce an actual NAL type 5 from the one retained latest image.
            recoveryRequest = encoder.requestKeyframe(reason: "synthetic_static_recovery")["request"] as! UInt64
        } else {
            let now = VideoClock.now()
            let metadata: [String: Any] = ["type": "frame", "capture_seq": index + 1, "generation": UInt64(1),
                "mapping_id": UInt64(1), "width": width, "height": height, "synthetic": true,
                "source_rect": [0, 0, width, height], "image_coordinate_space": "visible_image_pixels_top_left",
                "timings_clock": "mac_mach_absolute_time_ns", "capture_pts_source": "synthetic_host_clock",
                "timings": ["capture_pts_ns": now, "capture_callback_ns": now]]
            encoder.submit(VideoImage(image: image, metadata: metadata, presentationTime: CMTime(value: now, timescale: 1_000_000_000)))
        }
        guard done.wait(timeout: .now() + 10) == .success else { throw bridgeError("Self-test frame callback exceeded 10 seconds") }
        state.lock(); let failed = failure; state.unlock()
        if let failed { throw failed }
    }
    encoder.clear()
    state.lock()
    let count = received, dropCount = dropped, keyframes = idrSequences, observedRequests = idrRequests
    state.unlock()
    guard count + dropCount == frames, keyframes.contains(1), observedRequests.contains(recoveryRequest) else {
        throw bridgeError("Self-test output/drop accounting or first/recovery IDR failed: outputs=\(count), drops=\(dropCount), submissions=\(frames), IDRs=\(keyframes)")
    }
    try manifest.synchronize(); try events.synchronize()
    var report: [String: Any] = ["event": "synthetic_encoder_pass",
        "frames": count, "submissions": frames, "outputs": count, "drops": dropCount, "idr_sequences": keyframes,
        "manifest": manifestURL.path, "hardware_required": true, "hardware_verified": hardwareVerified,
        "windows_decode_verified": false, "width": width, "height": height,
        "coded_width": max(48, (width + 15) & ~15), "coded_height": max(48, (height + 15) & ~15)]
    report.merge(hardwareEvidence) { _, new in new }
    let data = try JSONSerialization.data(withJSONObject: report, options: [.sortedKeys])
    print(String(decoding: data, as: UTF8.self))
}
