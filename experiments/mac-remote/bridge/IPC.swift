import Foundation
import Darwin

// Only same-user local IPC. Authentication and network ownership live in the Rust host.
final class BridgePeer {
    let identity = UUID()
    let fd: Int32
    let frames: Bool
    private let lock = NSLock()
    private var pending: [Data] = []
    private var writing = false
    private var closed = false
    private let writer = DispatchQueue(label: "dev.anyremote.bridge.writer")
    var onClose: (() -> Void)?
    var onFrameDropped: (() -> Void)?

    init(fd: Int32, frames: Bool) {
        self.fd = fd
        self.frames = frames
        var enabled: Int32 = 1
        setsockopt(fd, SOL_SOCKET, SO_NOSIGPIPE, &enabled, socklen_t(MemoryLayout.size(ofValue: enabled)))
        var timeout = timeval(tv_sec: 2, tv_usec: 0)
        setsockopt(fd, SOL_SOCKET, SO_SNDTIMEO, &timeout, socklen_t(MemoryLayout.size(ofValue: timeout)))
    }

    func stop() {
        lock.lock()
        if closed { lock.unlock(); return }
        closed = true
        pending.removeAll()
        lock.unlock()
        shutdown(fd, SHUT_RDWR)
        onClose?()
    }

    // Reader and writer closures retain the peer until both leave their system calls.
    // shutdown wakes them; final close waits for those references to disappear.
    deinit { Darwin.close(fd) }
    func finishReading() { stop() }

    @discardableResult
    func send(_ data: Data, replacePending: Bool = false) -> Bool {
        lock.lock()
        if closed { lock.unlock(); return false }
        let dropped = frames && replacePending && !pending.isEmpty
        if frames && replacePending { pending.removeAll(keepingCapacity: true) }
        // H.264 uses one encode/delivery credit. An old attachment can still
        // occupy the writer, but at most one next AU may wait behind it.
        if frames && !replacePending && !pending.isEmpty { lock.unlock(); stop(); return false }
        if pending.count >= 128 { lock.unlock(); stop(); return false }
        pending.append(data)
        let start = !writing
        writing = true
        lock.unlock()
        if dropped { onFrameDropped?() }
        if start { writer.async { self.drain() } }
        return true
    }

    private func drain() {
        while true {
            lock.lock()
            if closed || pending.isEmpty { writing = false; lock.unlock(); return }
            let data = pending.removeFirst()
            lock.unlock()
            let success = data.withUnsafeBytes { bytes -> Bool in
                var offset = 0
                while offset < bytes.count {
                    lock.lock()
                    let active = !closed
                    lock.unlock()
                    if !active { return false }
                    let count = Darwin.send(fd, bytes.baseAddress!.advanced(by: offset), bytes.count - offset, 0)
                    if count < 0 && errno == EINTR { continue }
                    if count <= 0 { return false }
                    offset += count
                }
                return true
            }
            if !success { stop(); return }
        }
    }
}

final class BridgeIPC {
    private let lock = NSLock()
    private var control: BridgePeer?
    private var frames: BridgePeer?
    private var listeners: [Int32] = []
    private var paths: [String] = []
    private var resetting = false
    private var stopping = false
    var onRequest: ((BridgePeer, [String: Any]) -> Void)?
    var onDisconnect: (() -> Void)?
    var onFrameDropped: (() -> Void)?

    func isCurrent(_ peer: BridgePeer) -> Bool {
        lock.lock(); defer { lock.unlock() }
        return control === peer
    }

    func start(base: String) throws {
        var complete = false
        defer { if !complete { stop() } }
        for isFrames in [false, true] {
            let path = base + (isFrames ? ".frames.sock" : ".control.sock")
            guard !FileManager.default.fileExists(atPath: path) else {
                throw bridgeError("IPC path already exists: \(path)")
            }
            var address = sockaddr_un()
            address.sun_family = sa_family_t(AF_UNIX)
            let bytes = Array(path.utf8) + [UInt8(0)]
            guard bytes.count <= MemoryLayout.size(ofValue: address.sun_path) else {
                throw bridgeError("IPC path is too long")
            }
            withUnsafeMutableBytes(of: &address.sun_path) { buffer in
                buffer.copyBytes(from: bytes)
            }
            address.sun_len = UInt8(MemoryLayout<sockaddr_un>.size)
            let fd = socket(AF_UNIX, SOCK_STREAM, 0)
            guard fd >= 0 else { throw bridgeError("socket failed: \(errno)") }
            let result = withUnsafePointer(to: &address) { pointer in
                pointer.withMemoryRebound(to: sockaddr.self, capacity: 1) {
                    Darwin.bind(fd, $0, socklen_t(MemoryLayout<sockaddr_un>.size))
                }
            }
            guard result == 0 else {
                Darwin.close(fd)
                throw bridgeError("IPC bind failed: \(errno)")
            }
            listeners.append(fd)
            paths.append(path)
            guard chmod(path, 0o600) == 0, listen(fd, 2) == 0 else {
                throw bridgeError("IPC chmod/listen failed: \(errno)")
            }
            DispatchQueue.global(qos: .userInitiated).async { self.acceptLoop(fd: fd, frames: isFrames) }
        }
        complete = true
    }

    private func acceptLoop(fd: Int32, frames isFrames: Bool) {
        while true {
            let accepted = accept(fd, nil, nil)
            if accepted < 0 {
                if errno == EINTR { continue }
                return
            }
            let peer = BridgePeer(fd: accepted, frames: isFrames)
            if isFrames { peer.onFrameDropped = { [weak self] in self?.onFrameDropped?() } }
            peer.onClose = { [weak self, weak peer] in
                guard let peer else { return }
                self?.peerClosed(peer)
            }
            lock.lock()
            let occupied = stopping || resetting || (isFrames ? frames != nil : control != nil)
            if !occupied {
                if isFrames { frames = peer } else { control = peer }
            }
            lock.unlock()
            if occupied { continue }
            DispatchQueue.global(qos: .userInitiated).async { self.read(peer) }
        }
    }

    private func peerClosed(_ peer: BridgePeer) {
        lock.lock()
        guard control === peer || frames === peer else { lock.unlock(); return }
        let oldControl = control
        let oldFrames = frames
        control = nil
        frames = nil
        resetting = true
        lock.unlock()
        oldControl?.stop()
        oldFrames?.stop()
        DispatchQueue.main.async { self.onDisconnect?() }
    }

    func allowReconnect() { lock.lock(); if !stopping { resetting = false }; lock.unlock() }

    private func read(_ peer: BridgePeer) {
        defer { peer.finishReading() }
        var accumulated = Data()
        var buffer = [UInt8](repeating: 0, count: 4096)
        while true {
            let count = recv(peer.fd, &buffer, buffer.count, 0)
            if count < 0 && errno == EINTR { continue }
            if count <= 0 || peer.frames { return }
            accumulated.append(contentsOf: buffer.prefix(count))
            if accumulated.count > 65536 { return }
            while let newline = accumulated.firstIndex(of: 10) {
                let line = Data(accumulated[..<newline])
                accumulated.removeSubrange(...newline)
                guard let request = try? JSONSerialization.jsonObject(with: line) as? [String: Any] else { return }
                DispatchQueue.main.sync {
                    guard self.isCurrent(peer) else { return }
                    self.onRequest?(peer, request)
                }
            }
        }
    }

    func reply(_ value: [String: Any], to peer: BridgePeer? = nil) {
        guard var data = try? JSONSerialization.data(withJSONObject: value, options: [.sortedKeys]) else { return }
        if data.count >= 65536 {
            data = try! JSONSerialization.data(withJSONObject: ["id": value["id"] ?? NSNull(), "ok": false, "error": "Response exceeds IPC limit"])
        }
        data.append(10)
        if let peer { if isCurrent(peer) { peer.send(data) }; return }
        lock.lock(); let current = control; lock.unlock()
        current?.send(data)
    }

    func frame(_ frame: BridgeFrame) -> Bool {
        guard let metadata = try? JSONSerialization.data(withJSONObject: frame.metadata), metadata.count <= 65536,
              frame.payload.count <= 16 * 1024 * 1024 else { return false }
        lock.lock()
        // Check and capture the pair atomically. A callback paused across a
        // disconnect must never publish its old AU into the next connection.
        let current = frame.deliverySession != nil && frame.deliverySession == control?.identity ? frames : nil
        lock.unlock()
        guard let current else { return false }
        var data = Data()
        var metaSize = UInt32(metadata.count).bigEndian
        var imageSize = UInt32(frame.payload.count).bigEndian
        withUnsafeBytes(of: &metaSize) { data.append(contentsOf: $0) }
        data.append(metadata)
        withUnsafeBytes(of: &imageSize) { data.append(contentsOf: $0) }
        data.append(frame.payload)
        return current.send(data, replacePending: frame.metadata["codec"] as? String != "h264")
    }

    func stop() {
        lock.lock(); stopping = true; let peer = control ?? frames; lock.unlock()
        peer?.stop()
        for fd in listeners { shutdown(fd, SHUT_RDWR); Darwin.close(fd) }
        for path in paths { unlink(path) }
        listeners.removeAll()
        paths.removeAll()
    }
}
