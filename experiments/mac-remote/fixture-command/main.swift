import AppKit
import Foundation

enum CommandError: Error, CustomStringConvertible {
    case message(String)

    var description: String {
        switch self { case .message(let message): return message }
    }
}

struct Options {
    let targetPID: pid_t
    let displayID: UInt32
    let duration: TimeInterval
    let outputDirectory: URL

    init(arguments: [String]) throws {
        if arguments == ["--help"] {
            print("FixtureMoveCommand --target-pid PID --display-id ID --duration SECONDS --output-dir PATH")
            exit(0)
        }

        let allowed = Set(["--target-pid", "--display-id", "--duration", "--output-dir"])
        var values: [String: String] = [:]
        var index = 0

        while index < arguments.count {
            let name = arguments[index]
            guard allowed.contains(name), values[name] == nil, index + 1 < arguments.count else {
                throw CommandError.message("Unknown, repeated, or incomplete argument: \(name)")
            }

            values[name] = arguments[index + 1]
            index += 2
        }

        guard let pid = Int32(values["--target-pid"] ?? ""), pid > 0 else {
            throw CommandError.message("--target-pid requires a positive Int32 PID")
        }

        guard let display = UInt32(values["--display-id"] ?? ""), display > 0 else {
            throw CommandError.message("--display-id requires a positive UInt32 CGDirectDisplayID")
        }

        guard let seconds = Double(values["--duration"] ?? ""), seconds.isFinite,
              seconds > 0, seconds <= 60 else {
            throw CommandError.message("--duration must be in (0, 60] seconds")
        }

        guard let path = values["--output-dir"], !path.isEmpty else {
            throw CommandError.message("--output-dir is required for evidence")
        }

        targetPID = pid
        displayID = display
        duration = seconds
        outputDirectory = URL(fileURLWithPath: path, isDirectory: true)
    }
}

final class EventLog {
    private let file: FileHandle
    let path: String

    init(directory: URL) throws {
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
        let url = directory.appendingPathComponent("fixture-command-\(UUID().uuidString).jsonl")
        guard FileManager.default.createFile(atPath: url.path, contents: nil) else {
            throw CommandError.message("Cannot create log: \(url.path)")
        }

        file = try FileHandle(forWritingTo: url)
        path = url.path
    }

    func emit(_ event: String, _ fields: [String: Any] = [:]) {
        var record = fields
        record["event"] = event
        record["pid"] = ProcessInfo.processInfo.processIdentifier
        record["uptime_seconds"] = ProcessInfo.processInfo.systemUptime
        record["deliveryAck"] = false

        do {
            var data = try JSONSerialization.data(withJSONObject: record, options: [.sortedKeys])
            data.append(0x0a)
            try file.write(contentsOf: data)
        } catch {
            failToStandardError(error)
        }
    }

    func finish(_ code: Int32) -> Never {
        emit("exit", ["code": code])

        do {
            try file.synchronize()
        } catch {
            failToStandardError(error)
        }

        exit(code)
    }
}

func failToStandardError(_ error: Error) -> Never {
    try? FileHandle.standardError.write(contentsOf: Data("FixtureMoveCommand: \(error)\n".utf8))
    exit(1)
}

final class CommandDelegate: NSObject, NSApplicationDelegate {
    private let options: Options
    private let log: EventLog

    init(options: Options, log: EventLog) {
        self.options = options
        self.log = log
    }

    func applicationDidFinishLaunching(_ notification: Notification) {
        NSApp.setActivationPolicy(.prohibited)
        log.emit("sender_ready", ["log_path": log.path,
                                  "frontmost_pid": NSWorkspace.shared.frontmostApplication?.processIdentifier ?? 0])

        guard let fixture = NSRunningApplication(processIdentifier: options.targetPID),
              !fixture.isTerminated,
              fixture.bundleIdentifier == "dev.anyremote.research.MacFixture" else {
            log.emit("error", ["target_pid": options.targetPID, "message": "Target PID is not the live fixture"])
            log.finish(1)
        }

        DistributedNotificationCenter.default().postNotificationName(
            Notification.Name("dev.anyremote.research.MacFixture.command"),
            object: String(fixture.processIdentifier),
            userInfo: ["action": "move-to-display", "display_id": NSNumber(value: options.displayID),
                       "duration": NSNumber(value: options.duration)],
            deliverImmediately: true)
        log.emit("command_posted", ["action": "move-to-display", "target_pid": fixture.processIdentifier,
                                    "target_bundle_identifier": fixture.bundleIdentifier ?? "",
                                    "display_id": options.displayID, "duration": options.duration,
                                    "sender_exit_delay_ms": 250])

        // This keeps the short-lived sender's run loop alive; it is not an acknowledgement or an input delay.
        DispatchQueue.main.asyncAfter(deadline: .now() + .milliseconds(250)) { [self] in
            log.finish(0)
        }
    }
}

do {
    let options = try Options(arguments: Array(CommandLine.arguments.dropFirst()))
    let log = try EventLog(directory: options.outputDirectory)
    let delegate = CommandDelegate(options: options, log: log)
    let application = NSApplication.shared
    application.delegate = delegate
    application.run()
} catch {
    failToStandardError(error)
}
