import AppKit
import ApplicationServices
import Foundation

let app = NSApplication.shared
app.setActivationPolicy(.accessory)
let fm = FileManager.default
let args = CommandLine.arguments
let mode = args.dropFirst().first ?? "permissions"
let base = args.count == 3 ? URL(fileURLWithPath: args[2], isDirectory: true) :
    fm.homeDirectoryForCurrentUser.appendingPathComponent("Library/Logs/AnyRemote Test Lab", isDirectory: true)
try fm.createDirectory(at: base, withIntermediateDirectories: true, attributes: [.posixPermissions: 0o700])

func save(_ name: String, _ object: Any) {
    guard JSONSerialization.isValidJSONObject(object) else {
        try? "invalid JSON".write(to: base.appendingPathComponent("serialization-error"), atomically: true, encoding: .utf8)
        return
    }
    do {
        let bytes = try JSONSerialization.data(withJSONObject: object, options: [.prettyPrinted, .sortedKeys])
        try bytes.write(to: base.appendingPathComponent(name), options: .atomic)
    } catch { NSLog("menu lab write failed: %@", String(describing: error)) }
}

DispatchQueue.main.async {
    let trusted = AXIsProcessTrusted()
    let before = NSWorkspace.shared.frontmostApplication
    save("status.json", ["trusted": trusted, "mode": mode, "pid": ProcessInfo.processInfo.processIdentifier, "frontBundle": before?.bundleIdentifier ?? "", "at": ISO8601DateFormatter().string(from: Date())])
    if !trusted {
        let options = [kAXTrustedCheckOptionPrompt.takeUnretainedValue() as String: true] as CFDictionary
        _ = AXIsProcessTrustedWithOptions(options)
        app.terminate(nil)
        return
    }
    guard mode == "safari" || mode == "textedit" else { app.terminate(nil); return }
    let rows = mode == "textedit" ? runTextEditProbe() : runSafariProbe()
    // Restore only when the test app is still frontmost, so the operator can switch away.
    let testID = mode == "textedit" ? "com.apple.TextEdit" : "com.apple.Safari"
    if NSWorkspace.shared.frontmostApplication?.bundleIdentifier == testID,
       let prior = before, !prior.isTerminated, prior.bundleIdentifier != testID {
        _ = prior.activate(options: [])
    }
    save(mode + ".json", rows)
    app.terminate(nil)
}
app.run()
