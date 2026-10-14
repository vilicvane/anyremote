import Foundation
import CoreFoundation

// Owned by VideoEncoder's lock. A receipt belongs to both one control socket
// lifetime and one AU; neither an old attachment nor a duplicate can grant credit.
struct VideoDeliveryGate {
    struct Ticket: Equatable {
        let seq: UInt64
        let codecGeneration: UInt64
        let codecSequence: UInt64
    }

    struct Waiting {
        let session: UUID
        let ticket: Ticket
        let startedNS: Int64
    }

    let enabled: Bool
    private(set) var session: UUID?
    private(set) var waiting: Waiting?
    private var replayAvailable = false

    init(enabled: Bool) { self.enabled = enabled }

    var mayEncode: Bool { !enabled || (session != nil && waiting == nil) }

    mutating func setSession(_ value: UUID?) {
        session = value
        retire()
    }

    mutating func retire() {
        waiting = nil
        replayAvailable = false
    }

    // Same-peer source changes invalidate pixels, not the already submitted
    // transport reservation. Its receipt must drain before another AU is encoded.
    mutating func clearSource() { replayAvailable = false }

    mutating func sourceArrived() { replayAvailable = true }

    mutating func reserve(_ ticket: Ticket, now: Int64) -> Bool {
        guard enabled, mayEncode, let session else { return false }
        waiting = Waiting(session: session, ticket: ticket, startedNS: now)
        return true
    }

    mutating func receive(_ ticket: Ticket, session: UUID) -> Waiting? {
        guard let value = waiting, value.session == session, value.ticket == ticket else { return nil }
        waiting = nil
        return value
    }

    // Local output rejected this exact AU, so no host receipt can arrive. Clear
    // may already have changed the source; never cancel a different AU's credit.
    mutating func withdraw(_ ticket: Ticket) -> Waiting? {
        guard let value = waiting, value.ticket == ticket else { return nil }
        waiting = nil
        return value
    }

    mutating func takeReplayAllowance() -> Bool {
        guard replayAvailable else { return false }
        replayAvailable = false
        return true
    }
}

struct VideoDeliveryReceipt {
    let ticket: VideoDeliveryGate.Ticket
    let delivered: Bool
    let reason: String

    init(_ request: [String: Any]) throws {
        func positive(_ key: String) throws -> UInt64 {
            guard let number = request[key] as? NSNumber,
                  CFGetTypeID(number) != CFBooleanGetTypeID(),
                  let value = UInt64(number.stringValue), value > 0 else {
                throw bridgeError("video_delivery requires positive integer \(key)")
            }
            return value
        }
        guard request["type"] as? String == "video_delivery",
              let result = request["delivered"] as? NSNumber,
              CFGetTypeID(result) == CFBooleanGetTypeID(),
              let reason = request["reason"] as? String, reason.utf8.count <= 4096 else {
            throw bridgeError("Malformed video_delivery receipt")
        }
        ticket = try VideoDeliveryGate.Ticket(seq: positive("seq"),
            codecGeneration: positive("codec_generation"), codecSequence: positive("codec_sequence"))
        delivered = result.boolValue
        self.reason = reason
    }
}
