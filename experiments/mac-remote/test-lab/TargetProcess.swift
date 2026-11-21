import AppKit
import ApplicationServices
import Darwin

// NSRunningApplication may report -1 even for a running application. Accept only
// one process with the bundle's actual executable and Launch Services identity.
func menuLabPID(_ app: NSRunningApplication) -> pid_t? {
    guard !app.isTerminated, let exe = app.executableURL else { return nil }
    let executable = exe.resolvingSymlinksInPath().standardizedFileURL.path
    func matches(_ pid: pid_t) -> Bool {
        guard pid > 0 else { return false }
        var bytes = [CChar](repeating: 0, count: 4096)
        guard proc_pidpath(pid, &bytes, UInt32(bytes.count)) > 0 else { return false }
        let actual = URL(fileURLWithPath: String(cString: bytes)).resolvingSymlinksInPath().standardizedFileURL
        return actual.path == executable && NSRunningApplication(processIdentifier: pid)?.isEqual(app) == true
    }
    if matches(app.processIdentifier) { return app.processIdentifier }
    let count = proc_listallpids(nil, 0)
    guard count > 0 else { return nil }
    var pids = [pid_t](repeating: 0, count: Int(count) + 256)
    let n = pids.withUnsafeMutableBytes { proc_listallpids($0.baseAddress, Int32($0.count)) }
    guard n > 0, n < pids.count else { return nil }
    let candidates = pids.prefix(Int(n)).filter(matches)
    return candidates.count == 1 ? candidates[0] : nil
}

func menuLabFrontmost(_ app: NSRunningApplication, _ pid: pid_t) -> Bool {
    guard pid > 0, NSWorkspace.shared.frontmostApplication?.isEqual(app) == true else { return false }
    var current: CFTypeRef?
    guard AXUIElementCopyAttributeValue(AXUIElementCreateSystemWide(), kAXFocusedApplicationAttribute as CFString, &current) == .success,
          let current, CFGetTypeID(current) == AXUIElementGetTypeID() else { return false }
    var focused: pid_t = -1
    return AXUIElementGetPid(unsafeBitCast(current, to: AXUIElement.self), &focused) == .success && focused == pid
}
