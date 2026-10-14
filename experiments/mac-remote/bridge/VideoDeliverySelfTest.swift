import Foundation
import CoreImage
import CoreMedia

// Synthetic pixels only. Runs before NSApplication, without sockets or TCC.
func runVideoDeliverySelfTest(options: VideoOptions) throws {
    func require(_ condition: @autoclosure () -> Bool, _ message: String) throws {
        if !condition() { throw bridgeError("Delivery self-test: \(message)") }
    }
    let firstSession = UUID(), secondSession = UUID()
    let firstTicket = VideoDeliveryGate.Ticket(seq: 1, codecGeneration: 1, codecSequence: 1)
    let secondTicket = VideoDeliveryGate.Ticket(seq: 2, codecGeneration: 1, codecSequence: 2)
    var gate = VideoDeliveryGate(enabled: true)
    try require(!gate.mayEncode, "disconnected gate admitted encoding")
    gate.setSession(firstSession)
    try require(gate.reserve(firstTicket, now: 10), "first reservation failed")
    try require(!gate.reserve(secondTicket, now: 11), "two AUs reserved")
    try require(gate.receive(secondTicket, session: firstSession) == nil, "wrong AU released credit")
    try require(gate.receive(firstTicket, session: secondSession) == nil, "wrong peer released credit")
    try require(gate.receive(firstTicket, session: firstSession) != nil, "matching receipt rejected")
    try require(gate.receive(firstTicket, session: firstSession) == nil, "duplicate receipt accepted")
    try require(gate.reserve(secondTicket, now: 12), "second reservation failed")
    gate.clearSource()
    try require(!gate.mayEncode, "source clear returned occupied transport credit")
    try require(gate.receive(secondTicket, session: firstSession) != nil, "old source reservation failed to drain")
    try require(gate.reserve(secondTicket, now: 13), "drained credit unavailable")
    gate.clearSource()
    try require(gate.withdraw(firstTicket) == nil, "rejected old AU withdrew new credit")
    try require(gate.withdraw(secondTicket) != nil && gate.mayEncode, "rejected output left occupied credit")
    try require(gate.reserve(secondTicket, now: 14), "withdrawn credit unavailable")
    gate.retire()
    try require(gate.receive(secondTicket, session: firstSession) == nil, "retired AU released credit")
    gate.setSession(secondSession)
    try require(gate.reserve(secondTicket, now: 13), "new peer could not reserve")
    try require(gate.receive(secondTicket, session: firstSession) == nil, "old peer released new credit")
    gate.sourceArrived()
    try require(gate.takeReplayAllowance() && !gate.takeReplayAllowance(), "static retry was not bounded")
    var direct = VideoDeliveryGate(enabled: false)
    try require(direct.mayEncode && !direct.reserve(firstTicket, now: 1), "offline direct mode requires receipt")
    for request in [
        ["type": "video_delivery", "seq": true, "codec_generation": 1, "codec_sequence": 1, "delivered": true, "reason": "bad"] as [String: Any],
        ["type": "video_delivery", "seq": 1, "codec_generation": 1, "codec_sequence": 1, "delivered": 1, "reason": "bad"] as [String: Any],
        ["type": "video_delivery", "seq": -1, "codec_generation": 1, "codec_sequence": 1, "delivered": true, "reason": "bad"] as [String: Any]
    ] {
        do { _ = try VideoDeliveryReceipt(request); throw bridgeError("Delivery self-test accepted malformed receipt") }
        catch let error as NSError where error.localizedDescription.hasPrefix("video_delivery") || error.localizedDescription == "Malformed video_delivery receipt" { }
    }

    guard options.codec == "h264" else { throw bridgeError("Delivery self-test requires --codec h264") }
    let lock = NSLock(), arrived = DispatchSemaphore(value: 0)
    var frames: [[String: Any]] = [], failure: String?
    var rejectOutput: (() -> Void)?
    let encoder = VideoEncoder(options: options, deliveryCredit: true, log: { event, fields in
        if event == "video_encoding_failed" || event == "video_output_failed" {
            lock.lock(); failure = "\(event): \(fields)"; lock.unlock(); arrived.signal()
        }
    }, output: { frame in
        lock.lock(); let reject = rejectOutput; rejectOutput = nil; lock.unlock()
        if let reject { reject(); return false }
        lock.lock(); frames.append(frame.metadata); lock.unlock()
        arrived.signal()
        return true
    })
    func submit(_ source: Int) {
        let now = VideoClock.now()
        let metadata: [String: Any] = ["width": 64, "height": 64, "generation": UInt64(1),
            "capture_seq": source, "timings": ["capture_pts_ns": now, "capture_callback_ns": now]]
        encoder.submit(VideoImage(image: CIImage(color: .red).cropped(to: CGRect(x: 0, y: 0, width: 64, height: 64)),
            metadata: metadata, presentationTime: CMTime(value: now, timescale: 1_000_000_000)))
    }
    func nextFrame() throws -> [String: Any] {
        guard arrived.wait(timeout: .now() + 10) == .success else { throw bridgeError("Delivery self-test output deadline") }
        lock.lock(); let error = failure, value = frames.last; lock.unlock()
        if let error { throw bridgeError(error) }
        return value!
    }
    func receipt(_ meta: [String: Any], delivered: Bool, session: UUID) throws {
        encoder.receivedDelivery(try VideoDeliveryReceipt(["type": "video_delivery", "seq": meta["seq"]!,
            "codec_generation": meta["codec_generation"]!, "codec_sequence": meta["codec_sequence"]!,
            "delivered": delivered, "reason": "synthetic"]), session: session)
    }
    encoder.setDeliverySession(firstSession)
    submit(1)
    let first = try nextFrame()
    submit(2); submit(3)
    try receipt(first, delivered: true, session: secondSession)
    try require(arrived.wait(timeout: .now() + 0.1) == .timedOut, "encoded ahead of receipt")
    try receipt(first, delivered: true, session: firstSession)
    let coalesced = try nextFrame()
    try require(coalesced["capture_seq"] as? Int == 3, "raw captures did not coalesce to newest")
    try receipt(coalesced, delivered: false, session: firstSession)
    let replay = try nextFrame()
    try require(replay["capture_seq"] as? Int == 3 && replay["is_keyframe"] as? Bool == true,
        "delivery failure did not replay static source as actual IDR")
    try require(replay["codec_generation"] as? UInt64 == coalesced["codec_generation"] as? UInt64,
        "delivery failure changed codec generation")
    try require((replay["seq"] as! UInt64) > (coalesced["seq"] as! UInt64), "static replay reused sequence")
    try receipt(replay, delivered: false, session: firstSession)
    try require(arrived.wait(timeout: .now() + 0.1) == .timedOut, "failed static recovery spun without input")
    _ = encoder.requestKeyframe(reason: "self_test_explicit_retry")
    let explicit = try nextFrame()
    for source in 4...12 { encoder.clear(); submit(source) }
    try require(arrived.wait(timeout: .now() + 0.1) == .timedOut, "repeated clear returned occupied credit")
    try receipt(explicit, delivered: true, session: firstSession)
    let resized = try nextFrame()
    try require(resized["capture_seq"] as? Int == 12 && resized["is_keyframe"] as? Bool == true,
        "draining old source failed to encode latest source as IDR")
    try require((resized["codec_generation"] as! UInt64) > (explicit["codec_generation"] as! UInt64),
        "source clear failed to rebuild codec generation")
    encoder.setDeliverySession(secondSession)
    submit(13)
    let reattached = try nextFrame()
    try receipt(resized, delivered: true, session: firstSession)
    try require(encoder.deliverySnapshot()["waiting_seq"] as? UInt64 == reattached["seq"] as? UInt64,
        "stale result released reattached credit")
    try require((reattached["codec_generation"] as! UInt64) > (explicit["codec_generation"] as! UInt64),
        "reattach failed to rebuild codec generation")
    try receipt(reattached, delivered: true, session: secondSession)
    encoder.setDeliverySession(nil)
    submit(14)
    try require(arrived.wait(timeout: .now() + 0.1) == .timedOut, "disconnected source encoded")
    encoder.setDeliverySession(secondSession)
    lock.lock(); rejectOutput = { encoder.clear(); submit(16) }; lock.unlock()
    submit(15)
    let afterRejected = try nextFrame()
    try require(afterRejected["capture_seq"] as? Int == 16 && afterRejected["is_keyframe"] as? Bool == true,
        "clear during rejected output stranded the next source")
    try receipt(afterRejected, delivered: true, session: secondSession)
    encoder.clear()
    let report: [String: Any] = ["event": "video_delivery_self_test_pass", "frames": frames.count,
        "checks": ["wrong_and_duplicate_receipt", "peer_scope", "retire", "delayed_ack_raw_coalescing",
            "static_failure_idr", "bounded_static_retry", "explicit_retry", "clear_drains_old_credit",
            "rejected_output_withdrawal", "reentrant_clear_rejected_output", "reattach", "disconnect", "receipt_types"]]
    print(String(decoding: try JSONSerialization.data(withJSONObject: report, options: [.sortedKeys]), as: UTF8.self))
}
