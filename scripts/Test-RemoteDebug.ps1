#requires -Version 7.0
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$BinaryDirectory,
    [Parameter(Mandatory)][string]$EvidenceDirectory,
    [switch]$WindowFamily,
    [switch]$ViewerFocus,
    [switch]$MediaIsolation
)

$ErrorActionPreference = 'Stop'
if ($ViewerFocus -and -not $WindowFamily) { throw '-ViewerFocus requires -WindowFamily.' }
if ($MediaIsolation -and ($WindowFamily -or $ViewerFocus)) { throw '-MediaIsolation is a separate acceptance scenario.' }
if ($env:COMPUTERNAME -cne 'ANYREMOTE-LAB') { throw 'Run only on the dedicated ANYREMOTE-LAB interactive desktop.' }
if ([Diagnostics.Process]::GetCurrentProcess().SessionId -eq 0) { throw 'An interactive desktop is required.' }
$BinaryDirectory = [IO.Path]::GetFullPath($BinaryDirectory)
$EvidenceDirectory = [IO.Path]::GetFullPath($EvidenceDirectory)
if (Test-Path -LiteralPath $EvidenceDirectory) { throw 'EvidenceDirectory must be new.' }
$null = New-Item -ItemType Directory -Path $EvidenceDirectory

# Drain both pipes concurrently, retain complete evidence on disk, and wake the
# test on new output. A bounded queue makes accidental log flooding a failure.
Add-Type -TypeDefinition @'
using System;
using System.Collections.Concurrent;
using System.Diagnostics;
using System.IO;
using System.Runtime.InteropServices;
using System.Text;
public sealed class RemoteDebugProcess : IDisposable {
    public sealed class Line { public string Name; public string Text; public long Timestamp; }
    public static BlockingCollection<Line> Lines = new BlockingCollection<Line>(4096);
    public static volatile bool Overflow;
    public readonly Process Process;
    readonly StreamWriter log;
    public RemoteDebugProcess(string name, string exe, string[] args, string logfile) {
        log = new StreamWriter(logfile, false) { AutoFlush = true };
        var start = new ProcessStartInfo(exe) { UseShellExecute = false, CreateNoWindow = true,
            RedirectStandardInput = true, RedirectStandardOutput = true, RedirectStandardError = true };
        foreach (var arg in args) start.ArgumentList.Add(arg);
        Process = new Process { StartInfo = start };
        DataReceivedEventHandler receive = (sender, e) => {
            if (e.Data == null) return;
            lock(log) log.WriteLine(e.Data);
            if (!Lines.TryAdd(new Line { Name = name, Text = e.Data, Timestamp = Stopwatch.GetTimestamp() })) Overflow = true;
        };
        Process.OutputDataReceived += receive; Process.ErrorDataReceived += receive;
        Process.Start(); Process.BeginOutputReadLine(); Process.BeginErrorReadLine();
    }
    public void Send(string line) { Process.StandardInput.WriteLine(line); Process.StandardInput.Flush(); }
    public void Dispose() {
        if (!Process.HasExited) { Process.Kill(true); Process.WaitForExit(5000); }
        Process.WaitForExit(); lock(log) log.Dispose(); Process.Dispose();
    }
    [DllImport("user32.dll")] static extern uint GetWindowThreadProcessId(IntPtr hwnd, out uint pid);
    [DllImport("user32.dll", SetLastError=true)] static extern bool PostMessageW(IntPtr hwnd, uint msg, UIntPtr w, IntPtr l);
    [StructLayout(LayoutKind.Sequential)] struct Rect { public int Left, Top, Right, Bottom; }
    [DllImport("user32.dll", SetLastError=true)] static extern bool GetClientRect(IntPtr hwnd, out Rect rectangle);
    [DllImport("user32.dll", CharSet=CharSet.Unicode)] static extern IntPtr FindWindowExW(IntPtr parent, IntPtr after, string className, string title);
    [DllImport("user32.dll")] static extern IntPtr GetDlgItem(IntPtr parent, int id);
    [DllImport("user32.dll")] static extern IntPtr GetParent(IntPtr hwnd);
    [DllImport("user32.dll", CharSet=CharSet.Unicode)] static extern int GetClassNameW(IntPtr hwnd, StringBuilder name, int capacity);
    [DllImport("user32.dll")] static extern IntPtr SetThreadDpiAwarenessContext(IntPtr context);
    [DllImport("user32.dll", EntryPoint="SendMessageTimeoutW", SetLastError=true)] static extern IntPtr SendValue(IntPtr hwnd, uint msg, UIntPtr w, IntPtr l, uint flags, uint timeout, out IntPtr result);
    [DllImport("user32.dll", EntryPoint="SendMessageTimeoutW", CharSet=CharSet.Unicode, SetLastError=true)] static extern IntPtr SendText(IntPtr hwnd, uint msg, UIntPtr w, StringBuilder l, uint flags, uint timeout, out IntPtr result);
    [DllImport("user32.dll", EntryPoint="SendMessageTimeoutW", SetLastError=true)] static extern IntPtr SendRect(IntPtr hwnd, uint msg, UIntPtr w, ref Rect l, uint flags, uint timeout, out IntPtr result);
    void CheckOwnedWindow(long hwnd) {
        if(Process.HasExited) throw new Exception("Owned process has exited");
        uint pid; GetWindowThreadProcessId(new IntPtr(hwnd), out pid);
        if(pid != (uint)Process.Id) throw new Exception("Window does not belong to this test-owned process");
    }
    public int[] ClientSize(long hwnd) {
        CheckOwnedWindow(hwnd);
        Rect rectangle;
        if(!GetClientRect(new IntPtr(hwnd), out rectangle)) throw new Exception("GetClientRect failed");
        return new [] { rectangle.Right - rectangle.Left, rectangle.Bottom - rectangle.Top };
    }
    // This exercises the application's real WndProc, focus/capture handling and
    // network input path. It deliberately does not claim system SendInput coverage.
    public void PostOwnedPointer(long hwnd, uint message, int x, int y, uint buttons) {
        CheckOwnedWindow(hwnd);
        if(message != 0x0200 && message != 0x0201 && message != 0x0202) throw new Exception("Unsupported test pointer message");
        if(x < short.MinValue || x > short.MaxValue || y < short.MinValue || y > short.MaxValue) throw new Exception("Pointer coordinate exceeds Win32 message range");
        int position = unchecked((int)((uint)(ushort)(short)x | ((uint)(ushort)(short)y << 16)));
        if(!PostMessageW(new IntPtr(hwnd), message, new UIntPtr(buttons), new IntPtr(position))) throw new Exception("Posting owned pointer message failed");
    }
    public void PostOwnedClick(long hwnd, int x, int y) {
        PostOwnedPointer(hwnd, 0x0201, x, y, 1);
        PostOwnedPointer(hwnd, 0x0202, x, y, 0);
    }
    void CheckClass(IntPtr hwnd, string expected) {
        CheckOwnedWindow(hwnd.ToInt64());
        var name = new StringBuilder(256);
        if(GetClassNameW(hwnd, name, name.Capacity) == 0 || !string.Equals(name.ToString(), expected, StringComparison.OrdinalIgnoreCase))
            throw new Exception("Unexpected owned window class: " + name);
    }
    IntPtr ConsoleControl(long top, int id, string className) {
        var parent = new IntPtr(top);
        CheckClass(parent, "AnyRemoteDebugViewer");
        var panel = FindWindowExW(parent, IntPtr.Zero, "AnyRemoteDebugConsole", null);
        CheckClass(panel, "AnyRemoteDebugConsole");
        if(GetParent(panel) != parent) throw new Exception("Console parent mismatch");
        var control = GetDlgItem(panel, id);
        CheckClass(control, className);
        if(GetParent(control) != panel) throw new Exception("Console control parent mismatch");
        return control;
    }
    static long ListValue(IntPtr list, uint message, uint index) {
        IntPtr result;
        if(SendValue(list, message, new UIntPtr(index), IntPtr.Zero, 2, 2000, out result) == IntPtr.Zero)
            throw new Exception("Owned listbox read timed out");
        return result.ToInt64();
    }
    // Click the actual LISTBOX row. Its default WndProc performs selection and
    // emits LBN_SELCHANGE; do not synthesize WM_COMMAND or change LB_SETCURSEL.
    public void PostOwnedWindowSelection(long top, ulong windowId) {
        var previousDpi = SetThreadDpiAwarenessContext(new IntPtr(-4));
        if(previousDpi == IntPtr.Zero) throw new Exception("Setting test thread DPI awareness failed");
        try {
            var list = ConsoleControl(top, 1100, "ListBox");
            var count = ListValue(list, 0x018B, 0); // LB_GETCOUNT
            if(count < 1 || count > 4096) throw new Exception("Unexpected owned listbox item count");
            var prefix = windowId.ToString(System.Globalization.CultureInfo.InvariantCulture) + "  ";
            for(uint index = 0; index < count; index++) {
                var length = ListValue(list, 0x018A, index); // LB_GETTEXTLEN
                if(length < 0 || length > 32767) throw new Exception("Unexpected listbox row length");
                var text = new StringBuilder((int)length + 1);
                IntPtr result;
                if(SendText(list, 0x0189, new UIntPtr(index), text, 2, 2000, out result) == IntPtr.Zero || result.ToInt64() != length)
                    throw new Exception("Reading owned listbox row failed");
                if(!text.ToString().StartsWith(prefix, StringComparison.Ordinal)) continue;
                var row = new Rect();
                if(SendRect(list, 0x0198, new UIntPtr(index), ref row, 2, 2000, out result) == IntPtr.Zero || result.ToInt64() == -1)
                    throw new Exception("Reading owned listbox row rectangle failed");
                Rect client;
                if(!GetClientRect(list, out client)) throw new Exception("Reading listbox client rectangle failed");
                int x = (row.Left + row.Right) / 2, y = (row.Top + row.Bottom) / 2;
                if(x < client.Left || x >= client.Right || y < client.Top || y >= client.Bottom)
                    throw new Exception("Requested listbox row is not visible");
                PostOwnedClick(list.ToInt64(), x, y);
                return;
            }
            throw new Exception("Requested window ID is absent from the owned listbox");
        } finally { SetThreadDpiAwarenessContext(previousDpi); }
    }
    // Queued behind the listbox click on the same UI thread: its State reply is
    // a processing barrier for the preceding native selection, without sleeps.
    public void PostOwnedState(long top) {
        var previousDpi = SetThreadDpiAwarenessContext(new IntPtr(-4));
        if(previousDpi == IntPtr.Zero) throw new Exception("Setting test thread DPI awareness failed");
        try {
            var button = ConsoleControl(top, 1006, "Button");
            Rect client;
            if(!GetClientRect(button, out client) || client.Right <= 0 || client.Bottom <= 0)
                throw new Exception("Reading State button rectangle failed");
            PostOwnedClick(button.ToInt64(), client.Right / 2, client.Bottom / 2);
        } finally { SetThreadDpiAwarenessContext(previousDpi); }
    }
    public void CloseOwnedWindow(long hwnd) {
        CheckOwnedWindow(hwnd);
        if(!PostMessageW(new IntPtr(hwnd), 0x0010, UIntPtr.Zero, IntPtr.Zero)) throw new Exception("WM_CLOSE failed");
    }
}
// A handle pins this single test-created process incarnation. PowerShell first
// verifies CIM parent PID, exact image, command line and session; the handle then
// checks creation time/image/session again before any suspend or terminate call.
public sealed class RemoteDebugMediaPause : IDisposable {
    IntPtr handle;
    bool suspended;
    [DllImport("kernel32.dll", SetLastError=true)] static extern IntPtr OpenProcess(uint access, bool inherit, uint pid);
    [DllImport("kernel32.dll", SetLastError=true)] static extern bool CloseHandle(IntPtr handle);
    [DllImport("kernel32.dll", SetLastError=true)] static extern bool GetProcessTimes(IntPtr process, out long creation, out long exit, out long kernel, out long user);
    [DllImport("kernel32.dll", CharSet=CharSet.Unicode, SetLastError=true)] static extern bool QueryFullProcessImageNameW(IntPtr process, uint flags, StringBuilder name, ref uint size);
    [DllImport("kernel32.dll", SetLastError=true)] static extern bool ProcessIdToSessionId(uint pid, out uint session);
    [DllImport("kernel32.dll", SetLastError=true)] static extern uint WaitForSingleObject(IntPtr handle, uint milliseconds);
    [DllImport("kernel32.dll", SetLastError=true)] static extern bool TerminateProcess(IntPtr process, uint exitCode);
    [DllImport("ntdll.dll")] static extern int NtSuspendProcess(IntPtr process);
    [DllImport("ntdll.dll")] static extern int NtResumeProcess(IntPtr process);
    public RemoteDebugMediaPause(uint pid, string executable, long creationTicks) {
        // PROCESS_SUSPEND_RESUME | QUERY_LIMITED_INFORMATION | SYNCHRONIZE |
        // PROCESS_TERMINATE; termination is only an unexpected-test-failure cleanup.
        handle = OpenProcess(0x0800 | 0x1000 | 0x00100000 | 0x0001, false, pid);
        if(handle == IntPtr.Zero) throw new Exception("OpenProcess owned media child failed: " + Marshal.GetLastWin32Error());
        try {
            long created, exited, kernel, user;
            if(!GetProcessTimes(handle, out created, out exited, out kernel, out user)) throw new Exception("Reading media child creation time failed");
            // CIM datetime has microsecond precision, native FILETIME has 100 ns.
            if(DateTime.FromFileTimeUtc(created).Ticks / 10 != creationTicks / 10) throw new Exception("Media child PID incarnation changed");
            var image = new StringBuilder(32768); uint length = (uint)image.Capacity;
            if(!QueryFullProcessImageNameW(handle, 0, image, ref length) || !string.Equals(Path.GetFullPath(image.ToString()), Path.GetFullPath(executable), StringComparison.OrdinalIgnoreCase))
                throw new Exception("Media child image changed");
            uint session;
            if(!ProcessIdToSessionId(pid, out session) || session != 1 || WaitForSingleObject(handle, 0) != 258)
                throw new Exception("Media child is not live in session 1");
        } catch { CloseHandle(handle); handle = IntPtr.Zero; throw; }
    }
    public void Suspend() {
        if(handle == IntPtr.Zero || suspended || WaitForSingleObject(handle, 0) != 258) throw new Exception("Owned media child cannot be suspended");
        int status = NtSuspendProcess(handle);
        if(status < 0) throw new Exception("NtSuspendProcess failed: 0x" + status.ToString("X8"));
        suspended = true;
    }
    public bool WaitExited(int milliseconds) {
        if(handle == IntPtr.Zero) throw new ObjectDisposedException("RemoteDebugMediaPause");
        uint result = WaitForSingleObject(handle, (uint)milliseconds);
        if(result != 0 && result != 258) throw new Exception("Waiting for owned media child failed");
        return result == 0;
    }
    public void Dispose() {
        if(handle == IntPtr.Zero) return;
        try {
            if(WaitForSingleObject(handle, 0) == 258) {
                // A failed assertion must not leave a suspended child preventing
                // the outer harness from cleaning up its own process tree.
                if(suspended) { NtResumeProcess(handle); suspended = false; }
                if(!TerminateProcess(handle, 0xD1) && WaitForSingleObject(handle, 0) != 0)
                    throw new Exception("Terminating owned media child during failed-test cleanup failed");
                if(WaitForSingleObject(handle, 5000) != 0) throw new Exception("Owned media child cleanup deadline");
            }
        } finally { CloseHandle(handle); handle = IntPtr.Zero; }
    }
}
'@

$script:observed = [Collections.Generic.List[object]]::new()
$script:request = 0
$checks = [Collections.Generic.List[string]]::new()
$children = [Collections.Generic.List[RemoteDebugProcess]]::new()
$script:mediaPause = $null
$result = [ordered]@{ passed = $false; checks = $checks; error = $null; intentional_kill_pid = $null; children = @() }
function Wait-Lab([string]$Name, [scriptblock]$Predicate, [int]$After = 0, [int]$TimeoutSeconds = 15) {
    $deadline = [DateTime]::UtcNow.AddSeconds($TimeoutSeconds)
    $index = $After
    while ($true) {
        while ($index -lt $script:observed.Count) {
            $entry = $script:observed[$index++]
            if ($entry.Name -eq $Name -and (& $Predicate $entry.Value)) { return $entry.Value }
        }
        if ([RemoteDebugProcess]::Overflow) { throw 'Child log queue overflow' }
        $remaining = [int]($deadline - [DateTime]::UtcNow).TotalMilliseconds
        if ($remaining -le 0) { throw "Timed out waiting for $Name : $Predicate" }
        $line = $null
        if (-not [RemoteDebugProcess]::Lines.TryTake([ref]$line, $remaining)) { continue }
        try { $value = $line.Text | ConvertFrom-Json -AsHashtable } catch { $value = @{ event = 'text'; text = $line.Text } }
        $script:observed.Add(@{ Name = $line.Name; Value = $value; Timestamp = $line.Timestamp })
    }
}
function Start-Lab([string]$Name, [string]$Executable, [string[]]$Arguments) {
    $log = Join-Path $EvidenceDirectory ($Name + '.jsonl')
    if (Test-Path -LiteralPath $log) { $log = Join-Path $EvidenceDirectory ($Name + '-reconnected.jsonl') }
    $child = [RemoteDebugProcess]::new($Name, (Join-Path $BinaryDirectory $Executable), $Arguments, $log)
    $children.Add($child)
    return $child
}
function Send-Debug([hashtable]$Command) {
    $script:request++
    $Command.id = $script:request
    $client.Send(($Command | ConvertTo-Json -Depth 12 -Compress))
    return $script:request
}
function Reply([hashtable]$Command, [string]$Variant) {
    $id = Send-Debug $Command
    $reply = Wait-Lab 'client' { param($e) $e.id -eq $id -and $e.event -in @('reply', 'error', 'input_ignored') }
    if ($reply.event -ne 'reply' -or -not $reply.message.ContainsKey($Variant)) {
        throw ('Unexpected reply: ' + ($reply | ConvertTo-Json -Depth 20 -Compress))
    }
    $value = $reply.message[$Variant]
    if ($Variant -eq 'InputResult' -and ($value.outcome -ne 'Accepted' -or $null -eq $value.state)) {
        throw ('Input request was not accepted: ' + ($value | ConvertTo-Json -Depth 20 -Compress))
    }
    if ($Variant -eq 'Detached' -and $value.cleanup -ne 'Complete') {
        throw ('Attachment retired with cleanup pending: ' + ($value | ConvertTo-Json -Depth 20 -Compress))
    }
    return $value
}
function Assert-RemoteAllowed {
    # Connected/Welcome precede the asynchronous session-status reply. A current
    # status request is the readiness barrier before authorization-dependent work.
    $status = (Reply @{ cmd = 'windows-session' } 'WindowsSessionStatus').status
    if ($status.state -ne 'RemoteAllowed') {
        throw ('Host has no current local grant for remote control: ' + ($status | ConvertTo-Json -Depth 12 -Compress))
    }
}
function Focus-Target([switch]$AllowViewerClick) {
    $mark = $script:observed.Count
    $activation = Reply @{ cmd = 'focus' } 'Activation'
    if (($WindowFamily -or $MediaIsolation -or $AllowViewerClick) -and $activation.outcome -eq 'NotForeground') {
        # This VM-owned test deliberately posts native viewer messages. Windows
        # may deny programmatic activation; the resulting BeginClick must still
        # carry one actual test DOWN/UP through the remote guarded input path.
        # This is WndProc coverage, not a claim of local physical SendInput.
        $deadline = [DateTime]::UtcNow.AddSeconds(10)
        do {
            $frameMark = $script:observed.Count
            $null = Reply @{ cmd = 'keyframe' } 'KeyframeRequested'
            $null = Wait-Lab 'client' { param($e) $e.event -eq 'frame' -and $e.presented } $frameMark
            $header = (Read-Pixels 'sample' @(1, 1)).header
            $surface = @($header.mapping.Window.surfaces | Where-Object window_id -eq $activation.window.window_id)
            $fresh = $header.attachment -eq $activation.attachment -and $surface.Count -eq 1 -and $surface[0].enabled -and $surface[0].geometry.input_revision -ge $activation.window.geometry.input_revision
            if ($fresh) { break }
        } while ([DateTime]::UtcNow -lt $deadline)
        if (-not $fresh) { throw 'Activation fallback did not obtain its matching presented geometry' }
        $imagePoint = Family-Point $header $activation.window.window_id @(60, 60)
        $point = Surface-Point $imagePoint $header
        $clickMark = $script:observed.Count
        $client.PostOwnedClick($surfaceHwnd, $point[0], $point[1])
        $down = Wait-Lab 'host' { param($e) $e.event -eq 'fixture_input' -and $e.message -eq 513 -and $e.point[0] -eq 60 -and $e.point[1] -eq 60 } $clickMark
        $null = Wait-Lab 'host' { param($e) $e.event -eq 'fixture_input' -and $e.message -eq 514 -and $e.hwnd -eq $down.hwnd } $clickMark
        $null = Wait-Lab 'client' { param($e) $e.message.InputResult.attachment -eq $activation.attachment -and $e.message.InputResult.outcome -eq 'Accepted' -and $e.message.InputResult.state.keyboard.synchronized -and $e.message.InputResult.state.buttons -contains 'Left' } $clickMark
        $null = Wait-Lab 'client' { param($e) $e.message.InputResult.attachment -eq $activation.attachment -and $e.message.InputResult.outcome -eq 'Accepted' -and $e.message.InputResult.state.keyboard.synchronized -and $null -eq $e.message.InputResult.sequence -and $e.message.InputResult.state.buttons.Count -eq 0 } $clickMark
        $mark = $script:observed.Count
        $activation = Reply @{ cmd = 'focus' } 'Activation'
        $checks.Add('VM-owned viewer WndProc test DOWN/UP activates a fixture after programmatic activation was denied; native receipt and empty button ownership confirmed')
    }
    if ($activation.outcome -ne 'Foreground' -or -not $activation.window.foreground -or $activation.window.geometry.input_revision -eq 0) {
        throw ('Focus did not confirm current foreground geometry: ' + ($activation | ConvertTo-Json -Depth 20 -Compress))
    }
    $null = Wait-Lab 'client' { param($e) $e.message.InputResult.outcome -eq 'Accepted' -and $e.message.InputResult.state.keyboard.synchronized -eq $true } $mark
}
function Read-Pixels([string]$Command, [int[]]$Point) {
    $id = Send-Debug @{ cmd = $Command; points = ,$Point }
    $reply = Wait-Lab 'client' { param($e) $e.id -eq $id -and $e.event -in @('sample', 'error') }
    if ($reply.event -ne 'sample') { throw ($reply | ConvertTo-Json -Compress) }
    return $reply
}
function Assert-Color([bool]$White, [ulong]$WindowId = 0, [ulong]$AttachmentId = 0) {
    $deadline = [DateTime]::UtcNow.AddSeconds(10)
    do {
        $mark = $script:observed.Count
        $null = Reply @{ cmd = 'keyframe' } 'KeyframeRequested'
        $null = Wait-Lab 'client' { param($e) $e.event -eq 'frame' -and $e.presented } $mark
        $decoded = Read-Pixels 'sample' @(100, 100)
        if ($WindowId -ne 0 -and ($decoded.header.mapping.Window.window_id -ne $WindowId -or $decoded.header.attachment -ne $AttachmentId)) {
            throw 'Decoded pixels belong to a retired or incorrect attachment'
        }
        $pixel = $decoded.points[0].bgra
        $matches = if ($White) { $pixel[0] -gt 235 -and $pixel[1] -gt 235 -and $pixel[2] -gt 235 } else { $pixel[0] -lt 20 -and $pixel[1] -lt 20 -and $pixel[2] -lt 20 }
        if ($matches) {
            $presented = Read-Pixels 'sample-presented' @(100, 100)
            if ($WindowId -ne 0 -and ($presented.header.mapping.Window.window_id -ne $WindowId -or $presented.header.attachment -ne $AttachmentId)) {
                throw 'Presented pixels belong to a retired or incorrect attachment'
            }
            $pixel = $presented.points[0].bgra
            $matches = if ($White) { $pixel[0] -gt 235 -and $pixel[1] -gt 235 -and $pixel[2] -gt 235 } else { $pixel[0] -lt 20 -and $pixel[1] -lt 20 -and $pixel[2] -lt 20 }
            if ($matches) { return $presented }
        }
    } while ([DateTime]::UtcNow -lt $deadline)
    throw 'Decoded/displayed color does not match the source fixture'
}

function Surface-Point([int[]]$Point, $Header) {
    $extent = $client.ClientSize($surfaceHwnd)
    $mapped = @(0, 0)
    for ($axis = 0; $axis -lt 2; $axis++) {
        if ($Point[$axis] -lt 0 -or $Point[$axis] -ge $Header.size[$axis] -or $extent[$axis] -le 0) { throw 'Invalid source/viewport coordinate' }
        $mapped[$axis] = [int][Math]::Floor((([double]$Point[$axis] + 0.5) * $extent[$axis]) / $Header.size[$axis])
    }
    return ,$mapped
}

function Client-State {
    $id = Send-Debug @{ cmd = 'state' }
    $state = Wait-Lab 'client' { param($e) $e.event -eq 'state' -and $e.id -eq $id }
    $null = Wait-Lab 'client' { param($e) $e.event -eq 'reply' -and $e.id -eq $id -and $null -ne $e.message.Status }
    return $state
}

function Assert-NoInputFailure([int]$After) {
    for ($index = $After; $index -lt $script:observed.Count; $index++) {
        $entry = $script:observed[$index]
        if ($entry.Name -ne 'client') { continue }
        $event = $entry.Value
        if ($null -ne $event.message.InputResult.outcome.Rejected -or $event.message.Error.error.code -eq 'InputRejected' -or ($event.event -eq 'error' -and $event.code -eq 'native_input')) {
            throw ('Viewer native input failed: ' + ($event | ConvertTo-Json -Depth 20 -Compress))
        }
    }
}

function Assert-NativeViewerInput($Header) {
    # The first posted DOWN calls SetFocus(surface) in the real WndProc, so its
    # Focus/Activate/reset handshake starts before this same queued DOWN/UP pair.
    # No JSON pointer/button command is used by any case in this function.
    $point = @([int]($Header.mapping.Window.geometry.client[0] - $Header.mapping.Window.geometry.capture_origin[0] + 60), [int]($Header.mapping.Window.geometry.client[1] - $Header.mapping.Window.geometry.capture_origin[1] + 60))
    $surfacePoint = Surface-Point $point $Header
    $before = Client-State
    if ($before.focused) { throw 'First-click regression requires a surface that has not yet received focus' }
    $mark = $script:observed.Count
    $client.PostOwnedClick($surfaceHwnd, $surfacePoint[0], $surfacePoint[1])
    $null = Wait-Lab 'client' { param($e) $e.event -eq 'focus' -and $e.focused } $mark
    $activation = (Wait-Lab 'client' { param($e) $null -ne $e.message.Activation } $mark).message.Activation
    if ($activation.outcome -notin @('Foreground', 'NotForeground') -or $activation.window.geometry.input_revision -eq 0) {
        throw 'First click activation result omitted its native observation'
    }
    $null = Wait-Lab 'client' { param($e) $e.message.InputResult.outcome -eq 'Accepted' -and $e.message.InputResult.state.keyboard.synchronized -eq $true -and $null -ne $e.message.InputResult.sequence } $mark
    $firstDown = Wait-Lab 'host' { param($e) $e.event -eq 'fixture_input' -and $e.message -eq 513 } $mark
    $firstUp = Wait-Lab 'host' { param($e) $e.event -eq 'fixture_input' -and $e.message -eq 514 } $mark
    if ($firstUp.count -ne $firstDown.count + 1) { throw 'First viewer click was duplicated or reordered' }
    $null = Wait-Lab 'client' { param($e) $e.message.InputResult.outcome -eq 'Accepted' -and $e.message.InputResult.state.keyboard.synchronized -eq $true -and $e.message.InputResult.state.buttons -contains 'Left' } $mark
    $null = Wait-Lab 'client' { param($e) $e.message.InputResult.outcome -eq 'Accepted' -and $e.message.InputResult.state.keyboard.synchronized -eq $true -and $null -eq $e.message.InputResult.sequence -and $e.message.InputResult.state.buttons.Count -eq 0 } $mark
    if (-not (Client-State).synchronized) { throw 'First-click handshake left input unsynchronized' }
    Assert-NoInputFailure $mark
    $checks.Add('viewer WndProc: first surface focus receives activation geometry and accepted reset/click state, preserving the queued native DOWN/UP pair')

    $titleHeight = [int]($Header.mapping.Window.geometry.client[1] - $Header.mapping.Window.geometry.capture_origin[1])
    if ($titleHeight -lt 2) { throw 'Fixture capture has no title bar for nonclient regression' }
    $caption = Surface-Point @([int]($Header.size[0] / 2), [int]($titleHeight / 2)) $Header
    $epoch = (Client-State).epoch
    $mark = $script:observed.Count
    $client.PostOwnedPointer($surfaceHwnd, 512, $caption[0], $caption[1], 0)
    $client.PostOwnedClick($surfaceHwnd, $surfacePoint[0], $surfacePoint[1])
    $nextDown = Wait-Lab 'host' { param($e) $e.event -eq 'fixture_input' -and $e.message -eq 513 } $mark
    $nextUp = Wait-Lab 'host' { param($e) $e.event -eq 'fixture_input' -and $e.message -eq 514 } $mark
    if ($nextDown.count -ne $firstUp.count + 1 -or $nextUp.count -ne $nextDown.count + 1) { throw 'Caption hover changed the expected native click count' }
    $null = Wait-Lab 'client' { param($e) $e.message.InputResult.outcome -eq 'Accepted' -and $e.message.InputResult.state.keyboard.synchronized -eq $true -and $null -eq $e.message.InputResult.sequence -and $e.message.InputResult.state.buttons.Count -eq 0 } $mark
    $after = Client-State
    if (-not $after.synchronized -or $after.epoch -ne $epoch) { throw 'Caption hover invalidated the input epoch' }
    Assert-NoInputFailure $mark
    $checks.Add('viewer WndProc: capture-title WM_MOUSEMOVE is ignored without breaking the next client-area click or epoch')

    $mark = $script:observed.Count
    $client.PostOwnedPointer($surfaceHwnd, 513, $surfacePoint[0], $surfacePoint[1], 1)
    $null = Wait-Lab 'host' { param($e) $e.event -eq 'fixture_input' -and $e.message -eq 513 } $mark
    $null = Wait-Lab 'client' { param($e) $e.message.InputResult.outcome -eq 'Accepted' -and $e.message.InputResult.state.buttons -contains 'Left' } $mark
    $releaseMark = $script:observed.Count
    $client.PostOwnedPointer($surfaceHwnd, 514, -12, -12, 0)
    $null = Wait-Lab 'host' { param($e) $e.event -eq 'fixture_input' -and $e.message -eq 514 } $releaseMark
    $null = Wait-Lab 'client' { param($e) $e.message.InputResult.outcome -eq 'Accepted' -and $e.message.InputResult.state.buttons.Count -eq 0 } $releaseMark
    Assert-NoInputFailure $mark
    $checks.Add('viewer WndProc: captured button UP outside the video viewport releases native ownership')
}

function Assert-SingleAttachment($Status, $Expected) {
    if ($Status.attachments.Count -ne 1) { throw 'Window selection must leave exactly one server attachment' }
    $actual = $Status.attachments[0]
    if ($actual.id -ne $Expected.id -or $actual.connection_id -ne $Expected.connection_id -or $actual.target.Window.window_id -ne $Expected.target.Window.window_id) {
        throw 'Server attachment does not match the selected window instance'
    }
}

function Assert-UiWindowSwitch($Target, $Other, $OriginalAttachment) {
    # A remains white after the earlier F24/death test; B has never received F24
    # and remains black. Check both actual pixels and frame identity on each hop.
    $null = Reply @{ cmd = 'list' } 'Windows'
    $null = Assert-Color $true $Target.window_id $OriginalAttachment.id
    $source = $ready.windows | Where-Object window_id -eq $Target.window_id
    $mark = $script:observed.Count
    $held = Reply @{ cmd = 'key'; message = 256; virtual_key = 134; lparam = 1 } 'InputResult'
    if ($held.state.keyboard.pressed.Count -ne 1) { throw 'Listbox switch setup did not hold F23 on A' }
    $null = Wait-Lab 'host' { param($e) $e.event -eq 'fixture_input' -and $e.hwnd -eq $source.hwnd -and $e.message -eq 256 -and $e.wparam -eq 134 } $mark

    $mark = $script:observed.Count
    $client.PostOwnedWindowSelection($viewerHwnd, $Other.window_id)
    $retired = (Wait-Lab 'client' { param($e) $e.message.Detached.attachment -eq $OriginalAttachment.id } $mark).message.Detached
    if ($retired.cleanup -ne 'Complete') { throw 'Switch from A retired the view without completing native cleanup' }
    $switched = (Wait-Lab 'client' { param($e) $e.message.Attached.view.Window.window_id -eq $Other.window_id } $mark).message.Attached
    $null = Wait-Lab 'host' { param($e) $e.event -eq 'fixture_input' -and $e.hwnd -eq $source.hwnd -and $e.message -eq 257 -and $e.wparam -eq 134 } $mark
    if ($switched.attachment.id -eq $OriginalAttachment.id -or $switched.attachment.connection_id -ne $OriginalAttachment.connection_id -or $switched.view.Window.process_id -ne $Other.process_id) {
        throw 'Selecting B did not create a fresh attachment on the existing connection'
    }
    Assert-SingleAttachment (Reply @{ cmd = 'state' } 'Status').status $switched.attachment
    $null = Assert-Color $false $Other.window_id $switched.attachment.id
    Assert-NoInputFailure $mark
    $checks.Add('owned listbox WndProc: A-to-B selection releases A native held F23, attaches B once, and presents B black pixels with the new frame identity')

    # A real click on the already-selected row must be harmless. Queue State on
    # the same UI thread after the row click; its reply proves the native work
    # has run before checking for unintended detach/attach requests.
    $mark = $script:observed.Count
    $client.PostOwnedWindowSelection($viewerHwnd, $Other.window_id)
    $client.PostOwnedState($viewerHwnd)
    # Native UI actions use local command ID 0; wire request IDs remain nonzero.
    $local = Wait-Lab 'client' { param($e) $e.event -eq 'state' -and $e.id -eq 0 } $mark
    $status = (Wait-Lab 'client' { param($e) $e.event -eq 'server' -and $null -ne $e.message.Status } $mark).message.Status.status
    if ($local.attachment.id -ne $switched.attachment.id) { throw 'Repeated listbox selection changed the local attachment' }
    Assert-SingleAttachment $status $switched.attachment
    for ($index = $mark; $index -lt $script:observed.Count; $index++) {
        $entry = $script:observed[$index]
        if ($entry.Name -eq 'client' -and ($null -ne $entry.Value.message.Attached -or $null -ne $entry.Value.message.Detached)) {
            throw 'Repeated listbox selection created or retired an attachment'
        }
    }
    Assert-NoInputFailure $mark
    $checks.Add('owned listbox WndProc: reselecting B preserves the same sole attachment after the native State-button barrier')

    $mark = $script:observed.Count
    $client.PostOwnedWindowSelection($viewerHwnd, $Target.window_id)
    $retired = (Wait-Lab 'client' { param($e) $e.message.Detached.attachment -eq $switched.attachment.id } $mark).message.Detached
    if ($retired.cleanup -ne 'Complete') { throw 'Return from B retired the view without completing native cleanup' }
    $returned = (Wait-Lab 'client' { param($e) $e.message.Attached.view.Window.window_id -eq $Target.window_id } $mark).message.Attached
    if ($returned.attachment.id -in @($OriginalAttachment.id, $switched.attachment.id) -or $returned.attachment.connection_id -ne $OriginalAttachment.connection_id -or $returned.view.Window.process_id -ne $Target.process_id) {
        throw 'Returning to A did not preserve its source window with a fresh attachment'
    }
    Assert-SingleAttachment (Reply @{ cmd = 'state' } 'Status').status $returned.attachment
    $null = Assert-Color $true $Target.window_id $returned.attachment.id
    # End the local physical-key bookkeeping too; switching already proved the
    # remote UP above. A stale UP must not be forwarded into the new attachment.
    $releaseId = Send-Debug @{ cmd = 'key'; message = 257; virtual_key = 134; lparam = 3221225473 }
    $null = Wait-Lab 'client' { param($e) $e.event -eq 'input_ignored' -and $e.id -eq $releaseId }
    Assert-NoInputFailure $mark
    $checks.Add('owned listbox WndProc: B-to-A returns to the original live source, with one fresh attachment and A white pixels; no system SendInput claim')
}

function Wait-FamilyInput {
    $deadline = [DateTime]::UtcNow.AddSeconds(15)
    $attachment = $null
    do {
        $mark = $script:observed.Count
        $state = Client-State
        if ($null -eq $attachment) { $attachment = $state.attachment.id }
        if ($null -eq $attachment -or $state.attachment.id -ne $attachment) { throw 'Family input readiness lost its expected attachment' }
        if ($state.synchronized -and -not $state.arming) { return }
        # Membership/foreground changes can clean input without retiring the
        # attachment. Wait for automatic recovery; never replay an ignored DOWN.
        $null = Wait-Lab 'client' { param($e) $e.event -eq 'frame' -and $e.presented -and $e.attachment -eq $attachment } $mark
    } while ([DateTime]::UtcNow -lt $deadline)
    throw 'Family input did not finish its presented-frame/reset barrier'
}

function Tap-FamilyKey([int]$VirtualKey) {
    Wait-FamilyInput
    $null = Reply @{ cmd = 'key'; message = 256; virtual_key = $VirtualKey; lparam = 1 } 'InputResult'
    $null = Reply @{ cmd = 'key'; message = 257; virtual_key = $VirtualKey; lparam = 3221225473 } 'InputResult'
}

function Family-Frame([ulong]$AttachmentId, [ulong[]]$SurfaceIds, [switch]$ForInput) {
    $deadline = [DateTime]::UtcNow.AddSeconds(15)
    do {
        $mark = $script:observed.Count
        $null = Reply @{ cmd = 'keyframe' } 'KeyframeRequested'
        $null = Wait-Lab 'client' { param($e) $e.event -eq 'frame' -and $e.presented } $mark
        # Input coordinates must come from the image actually presented, not a
        # newer decoded image which can still be waiting in the render queue.
        $sample = Read-Pixels 'sample-presented' @(1, 1)
        $ids = @($sample.header.mapping.Window.surfaces | ForEach-Object window_id | Sort-Object)
        $expected = @($SurfaceIds | Sort-Object)
        if ($sample.header.attachment -eq $AttachmentId -and ($ids -join ',') -eq ($expected -join ',')) {
            if ($ForInput) {
                # A modal can invalidate input while preserving the attachment.
                # The first new picture permits reset, but reset ACK still needs
                # a newer presented mapping before the next actual DOWN.
                $state = Client-State
                if ($state.attachment.id -ne $AttachmentId -or -not $state.synchronized -or $state.arming) { continue }
            }
            return $sample.header
        }
    } while ([DateTime]::UtcNow -lt $deadline)
    throw 'No presented frame contained the expected exact window family with the required input readiness'
}

function Family-Point($Header, [ulong]$WindowId, [int[]]$ClientPoint) {
    $surface = @($Header.mapping.Window.surfaces | Where-Object window_id -eq $WindowId)
    if ($surface.Count -ne 1 -or -not $surface[0].enabled) { throw 'Requested family surface is absent or disabled' }
    $geometry = $surface[0].geometry
    $point = @([int]($geometry.client[0] + $ClientPoint[0] - $geometry.capture_origin[0]), [int]($geometry.client[1] + $ClientPoint[1] - $geometry.capture_origin[1]))
    if ($point[0] -lt 0 -or $point[1] -lt 0 -or $point[0] -ge $Header.size[0] -or $point[1] -ge $Header.size[1]) { throw 'Family client point falls outside the composed image' }
    return ,$point
}

function Click-FamilyPoint([int[]]$Point) {
    # These commands travel through QUIC to guarded native SendInput in the VM.
    $null = Reply @{ cmd = 'button'; point = $Point; button = 'left'; down = $true } 'InputResult'
    $null = Reply @{ cmd = 'button'; point = $Point; button = 'left'; down = $false } 'InputResult'
}

function Assert-FamilyAttachment($Attachment, [int]$After) {
    Assert-SingleAttachment (Reply @{ cmd = 'state' } 'Status').status $Attachment
    for ($index = $After; $index -lt $script:observed.Count; $index++) {
        $entry = $script:observed[$index]
        if ($entry.Name -ne 'client') { continue }
        if ($null -ne $entry.Value.message.Attached -or $null -ne $entry.Value.message.Detached -or $null -ne $entry.Value.message.AttachmentRetired) {
            throw 'Opening or closing an associated popup replaced the attachment'
        }
    }
    Assert-NoInputFailure $After
}

function Assert-FamilyList([ulong]$AppId, [ulong[]]$ExpectedIds) {
    $listed = @((Reply @{ cmd = 'list' } 'Windows').windows)
    if (@($listed | Where-Object app_id -ne $AppId).Count -ne 0) { throw 'An unrelated application entered the explicit fixture catalog' }
    $actual = @($listed | ForEach-Object window_id | Sort-Object)
    $expected = @($ExpectedIds | Sort-Object)
    if (($actual -join ',') -ne ($expected -join ',')) { throw 'ListWindows does not match the observed dynamic window lifetime events' }
    return ,$listed
}

function Focus-FamilyViewer($Target, $Attachment) {
    $header = Family-Frame $Attachment.id @($Target.window_id)
    $point = Surface-Point (Family-Point $header $Target.window_id @(60, 60)) $header
    $before = Client-State
    $source = $ready.windows | Where-Object window_id -eq $Target.window_id
    $mark = $script:observed.Count
    # Deliberate native WndProc test injection into this VM-owned viewer. The
    # surface's own DOWN handling calls SetFocus; no fake Focus event is sent.
    $client.PostOwnedClick($surfaceHwnd, $point[0], $point[1])
    if (-not $before.focused) {
        $null = Wait-Lab 'client' { param($e) $e.event -eq 'focus' -and $e.focused } $mark
    }
    $null = Wait-Lab 'host' { param($e) $e.event -eq 'fixture_input' -and $e.hwnd -eq $source.hwnd -and $e.message -eq 513 -and $e.point[0] -eq 60 -and $e.point[1] -eq 60 } $mark
    $null = Wait-Lab 'host' { param($e) $e.event -eq 'fixture_input' -and $e.hwnd -eq $source.hwnd -and $e.message -eq 514 } $mark
    $null = Wait-Lab 'client' { param($e) $e.message.InputResult.attachment -eq $Attachment.id -and $e.message.InputResult.outcome -eq 'Accepted' -and $e.message.InputResult.state.keyboard.synchronized -and $e.message.InputResult.state.buttons -contains 'Left' } $mark
    $null = Wait-Lab 'client' { param($e) $e.message.InputResult.attachment -eq $Attachment.id -and $e.message.InputResult.outcome -eq 'Accepted' -and $e.message.InputResult.state.keyboard.synchronized -and $null -eq $e.message.InputResult.sequence -and $e.message.InputResult.state.buttons.Count -eq 0 } $mark
    $focused = Client-State
    if (-not $focused.focused -or -not $focused.synchronized -or $focused.attachment.id -ne $Attachment.id) { throw 'Native surface click did not leave the same viewer focused and synchronized' }
    Assert-NoInputFailure $mark
    $checks.Add('VM-owned viewer WndProc DOWN/UP establishes local surface focus and confirmed remote input; no local physical SendInput claim')
}

function Resume-FamilyInput([ulong]$AttachmentId, [int]$After, [ulong]$PreviousMapping) {
    # Scope removal invalidates its shared epoch after native releases complete.
    # Stdio cannot assume that a local viewer is focused; only a focused native
    # viewer may automatically resume. Establish the next epoch explicitly even
    # if an earlier fallback test click happened to focus the local video surface.
    $notice = (Wait-Lab 'client' { param($e) $e.message.InputState.attachment -eq $AttachmentId -and $e.message.InputState.cleanup -eq 'Complete' } $After).message.InputState
    $cleaned = $notice.state
    if ($cleaned.keyboard.synchronized -or $cleaned.keyboard.pressed.Count -ne 0 -or $cleaned.buttons.Count -ne 0) { throw 'Family membership cleanup did not report empty, unsynchronized ownership' }
    if ($ViewerFocus) {
        # No Focus/Inputreset request or sample/keyframe request may supply this
        # recovery. The actual focused-viewer path must schedule it itself.
        $automatic = Wait-Lab 'client' { param($e) $e.event -eq 'input_resume' -and $e.attachment -eq $AttachmentId -and $e.epoch -gt $cleaned.keyboard.epoch } $After
        if ($null -eq $notice.resume_after_mapping -or $notice.resume_after_mapping -lt $PreviousMapping -or $automatic.resume_after_mapping -ne $notice.resume_after_mapping -or $automatic.presented_mapping -le $notice.resume_after_mapping) { throw 'Automatic resume did not wait beyond the host cleanup mapping floor' }
        $afterResume = $After
        for ($index = $After; $index -lt $script:observed.Count; $index++) {
            if ([object]::ReferenceEquals($script:observed[$index].Value, $automatic)) { $afterResume = $index + 1; break }
        }
        $presentedBeforeResume = $false
        # Media and input notifications are independent QUIC streams: their
        # arrival order may differ, but the newer picture must actually have
        # been presented before input_resume, never merely received or queued.
        for ($index = $After; $index -lt $afterResume - 1; $index++) {
            $entry = $script:observed[$index]
            $e = $entry.Value
            if ($entry.Name -eq 'client' -and $e.event -eq 'frame' -and $e.presented -and $e.attachment -eq $AttachmentId -and $e.mapping_id -eq $automatic.presented_mapping -and $e.mapping.Window.surfaces.Count -eq 1 -and $e.mapping.Window.surfaces[0].enabled -and $e.mapping.Window.surfaces[0].foreground) { $presentedBeforeResume = $true; break }
        }
        if (-not $presentedBeforeResume) { throw 'Input resumed before a matching newer foreground picture was presented' }
        $null = Wait-Lab 'client' { param($e) $e.message.InputResult.attachment -eq $AttachmentId -and $e.message.InputResult.outcome -eq 'Accepted' -and $null -ne $e.message.InputResult.sequence -and $e.message.InputResult.state.keyboard.epoch -eq $automatic.epoch -and $e.message.InputResult.state.keyboard.synchronized -and $e.message.InputResult.state.keyboard.pressed.Count -eq 0 -and $e.message.InputResult.state.buttons.Count -eq 0 } $afterResume
        $null = Wait-Lab 'client' { param($e) $e.event -eq 'frame' -and $e.presented -and $e.attachment -eq $AttachmentId -and $e.mapping_id -gt $PreviousMapping -and $e.mapping.Window.surfaces.Count -eq 1 -and $e.mapping.Window.surfaces[0].enabled -and $e.mapping.Window.surfaces[0].foreground } $afterResume
    } else {
        Focus-Target
    }
    $resumed = Client-State
    if ($resumed.attachment.id -ne $AttachmentId -or -not $resumed.synchronized -or $resumed.epoch -le $cleaned.keyboard.epoch) { throw 'Family input resume did not confirm a newer epoch on the same attachment' }
    if ($ViewerFocus) {
        if (-not $resumed.focused -or $resumed.epoch -ne $automatic.epoch) { throw 'Automatic family resume did not retain local viewer focus and its confirmed epoch' }
        $checks.Add('focused viewer presents beyond the cleanup mapping floor before automatic input_resume and new-epoch reset ACK; no explicit Focus/Inputreset')
    }
}

function Get-OwnedMediaChild {
    $executable = [IO.Path]::GetFullPath((Join-Path $BinaryDirectory 'anyremote-windows-host.exe'))
    $owned = @(Get-CimInstance Win32_Process -Filter "ParentProcessId = $($hostProcess.Process.Id)" | Where-Object {
        $_.SessionId -eq 1 -and
        [string]::Equals([string]$_.ExecutablePath, $executable, [StringComparison]::OrdinalIgnoreCase) -and
        $_.CommandLine -match '(?:^|\s)--media-worker(?:\s|$)'
    })
    return $owned
}

function Observed-Time([string]$Name, [scriptblock]$Predicate, [int]$After) {
    for ($index = $After; $index -lt $script:observed.Count; $index++) {
        $entry = $script:observed[$index]
        if ($entry.Name -eq $Name -and (& $Predicate $entry.Value)) { return [long]$entry.Timestamp }
    }
    throw 'Required event has no observation timestamp'
}

function Assert-MediaIsolation($Target, $InitialWindows, $Attachment) {
    $owned = @(Get-OwnedMediaChild)
    if ($owned.Count -ne 1) { throw "Expected exactly one owned media child; found $($owned.Count)" }
    $worker = $owned[0]
    $script:mediaPause = [RemoteDebugMediaPause]::new([uint32]$worker.ProcessId, [string]$worker.ExecutablePath, $worker.CreationDate.ToUniversalTime().Ticks)
    $details = [ordered]@{
        host_pid = $hostProcess.Process.Id; worker_pid = [uint32]$worker.ProcessId
        parent_pid = [uint32]$worker.ParentProcessId; session_id = [uint32]$worker.SessionId
        executable = $worker.ExecutablePath; creation_utc = $worker.CreationDate.ToUniversalTime().ToString('O')
        mechanism = 'NtSuspendProcess of the verified test-owned media child; no system-service operation'
    }
    $result.media_isolation = $details
    $checks.Add("verified owned media child PID $($worker.ProcessId), exact host image, --media-worker, parent PID $($hostProcess.Process.Id), session 1")

    # Verify useful media before introducing the deterministic fault.
    $mark = $script:observed.Count
    Tap-FamilyKey 135
    $source = @($ready.windows | Where-Object window_id -eq $Target.window_id)[0]
    $null = Wait-Lab 'host' { param($e) $e.event -eq 'fixture_input' -and $e.hwnd -eq $source.hwnd -and $e.message -eq 257 -and $e.wparam -eq 135 } $mark
    $pixels = Assert-Color $true $Target.window_id $Attachment.id
    $checks.Add('media-isolation baseline: F24 reaches the native source and white pixels are decoded and presented')

    # Establish ownership before suspension. No CIM calls or pixel waits occur
    # between the held-input acknowledgments, suspension, and Detach request.
    $point = Family-Point $pixels.header $Target.window_id @(60, 60)
    $mark = $script:observed.Count
    $heldKey = Reply @{ cmd = 'key'; message = 256; virtual_key = 135; lparam = 1 } 'InputResult'
    if ($heldKey.state.keyboard.pressed.Count -ne 1) { throw 'F24 was not held before media suspension' }
    $null = Wait-Lab 'host' { param($e) $e.event -eq 'fixture_input' -and $e.hwnd -eq $source.hwnd -and $e.message -eq 256 -and $e.wparam -eq 135 } $mark
    $heldPointer = Reply @{ cmd = 'button'; point = $point; button = 'left'; down = $true } 'InputResult'
    if ($heldPointer.state.buttons -notcontains 'Left' -or $heldPointer.state.keyboard.pressed.Count -ne 1) { throw 'Combined key/button ownership was not established' }
    $null = Wait-Lab 'host' { param($e) $e.event -eq 'fixture_input' -and $e.hwnd -eq $source.hwnd -and $e.message -eq 513 -and $e.point[0] -eq 60 -and $e.point[1] -eq 60 } $mark

    $mark = $script:observed.Count
    $script:mediaPause.Suspend()
    $suspended = [Diagnostics.Stopwatch]::GetTimestamp()
    $details.suspended_qpc = $suspended
    $detachId = Send-Debug @{ cmd = 'detach' }
    $detached = Wait-Lab 'client' { param($e) $e.id -eq $detachId -and $e.event -in @('reply', 'error') } $mark 5
    if ($detached.event -ne 'reply' -or $detached.message.Detached.attachment -ne $Attachment.id -or $detached.message.Detached.cleanup -ne 'Complete') { throw 'Suspended media child prevented confirmed Detach/input cleanup' }
    $null = Wait-Lab 'host' { param($e) $e.event -eq 'fixture_input' -and $e.hwnd -eq $source.hwnd -and $e.message -eq 257 -and $e.wparam -eq 135 } $mark 5
    $null = Wait-Lab 'host' { param($e) $e.event -eq 'fixture_input' -and $e.hwnd -eq $source.hwnd -and $e.message -eq 514 } $mark 5
    $detachTime = Observed-Time 'client' { param($e) $e.id -eq $detachId -and $null -ne $e.message.Detached } $mark
    $keyTime = Observed-Time 'host' { param($e) $e.event -eq 'fixture_input' -and $e.hwnd -eq $source.hwnd -and $e.message -eq 257 -and $e.wparam -eq 135 } $mark
    $buttonTime = Observed-Time 'host' { param($e) $e.event -eq 'fixture_input' -and $e.hwnd -eq $source.hwnd -and $e.message -eq 514 } $mark
    $milliseconds = 1000.0 / [Diagnostics.Stopwatch]::Frequency
    $details.detach_observed_ms = ($detachTime - $suspended) * $milliseconds
    $details.key_up_observed_ms = ($keyTime - $suspended) * $milliseconds
    $details.button_up_observed_ms = ($buttonTime - $suspended) * $milliseconds
    if (@($details.detach_observed_ms, $details.key_up_observed_ms, $details.button_up_observed_ms | Where-Object { $_ -lt 0 -or $_ -ge 5000 }).Count -ne 0) { throw 'Detach or native input release exceeded the five-second media watchdog budget' }
    $checks.Add("suspended worker PID $($worker.ProcessId): Detach and native F24/Left UP completed before the five-second watchdog")

    $fault = Wait-Lab 'client' { param($e) $e.event -eq 'server' -and $null -ne $e.message.Fault } $mark 8
    if ($fault.message.Fault.error.code -ne 'Codec' -or $fault.message.Fault.error.message -notmatch '(?i)deadline|timed.?out|timeout') { throw ('Expected explicit media deadline Fault: ' + ($fault | ConvertTo-Json -Depth 12 -Compress)) }
    $faultTime = Observed-Time 'client' { param($e) $e.event -eq 'server' -and $null -ne $e.message.Fault } $mark
    $details.fault_observed_ms = ($faultTime - $suspended) * $milliseconds
    $details.fault = $fault.message.Fault
    if ($detachTime -ge $faultTime -or $keyTime -ge $faultTime -or $buttonTime -ge $faultTime) { throw 'Media Fault was observed before the independent Detach/input-release completion' }
    if (-not $script:mediaPause.WaitExited(5000)) { throw 'Owned suspended media child survived its watchdog failure by five seconds' }
    $details.worker_exit_confirmed_ms = ([Diagnostics.Stopwatch]::GetTimestamp() - $suspended) * $milliseconds
    $checks.Add('watchdog reports an unsolicited media timeout Fault and terminates only the suspended owned worker')

    $status = (Reply @{ cmd = 'state' } 'Status').status
    if ($status.lease -ne 'Available' -or $status.attachments.Count -ne 0) { throw 'Media failure left input lease/attachment ownership behind' }
    $other = @($InitialWindows | Where-Object window_id -ne $Target.window_id)[0]
    $attachId = Send-Debug @{ cmd = 'attach'; window_id = $other.window_id }
    $rejected = Wait-Lab 'client' { param($e) $e.id -eq $attachId -and $e.event -in @('reply', 'error') } $mark
    if ($rejected.event -ne 'reply' -or $null -eq $rejected.message.Error -or $rejected.message.Error.error.message -notmatch '(?i)media') { throw 'Attach after media failure was not explicitly rejected by the host' }
    $after = (Reply @{ cmd = 'state' } 'Status').status
    if ($after.session_id -ne $status.session_id -or $after.lease -ne 'Available' -or $after.attachments.Count -ne 0 -or $hostProcess.Process.HasExited) { throw 'The original host session did not remain responsive after media failure' }
    $remaining = @(Get-OwnedMediaChild)
    $details.remaining_worker_pids = @($remaining | ForEach-Object { [uint32]$_.ProcessId })
    if ($remaining.Count -ne 0) { throw 'Failed media worker was automatically replaced or remained alive' }
    $checks.Add('same host/session continues Status with Available lease and no attachments; further Attach is rejected and no media child is respawned')
}

function Assert-WindowFamily($Target, $InitialWindows, $Attachment) {
    $app = [ulong]$Target.app_id
    $source = $ready.windows | Where-Object window_id -eq $Target.window_id
    $other = $InitialWindows | Where-Object window_id -ne $Target.window_id
    if ($app -eq 0 -or $other.app_id -ne $app -or $Target.role -ne 'Independent' -or $other.role -ne 'Independent') { throw 'Initial independent windows did not share the authorized APP lifetime' }
    $initialIds = @($InitialWindows | ForEach-Object window_id)

    $mark = $script:observed.Count
    Tap-FamilyKey 119 # F8, actual native key UP opens a native popup menu.
    $null = Wait-Lab 'host' { param($e) $e.event -eq 'fixture_family' -and $e.action -eq 'menu_open' -and $e.hwnd -eq $source.hwnd } $mark
    $menu = (Wait-Lab 'client' { param($e) $e.message.WindowOpened.window.role -eq 'Menu' } $mark).message.WindowOpened.window
    if ($menu.app_id -ne $app -or $menu.parent_window_id -ne $Target.window_id) { throw 'Native menu relationship was not preserved' }
    $header = Family-Frame $Attachment.id @($Target.window_id, $menu.window_id) -ForInput
    if ($header.mapping.Window.surfaces[0].window_id -ne $menu.window_id) { throw 'Menu is not the frontmost composed input surface' }
    $null = Assert-FamilyList $app ($initialIds + @($menu.window_id))
    Assert-FamilyAttachment $Attachment $mark
    $checks.Add('native F8 popup publishes Menu identity/parent and appears above its root in one attachment and composed frame')

    # The first native menu row begins immediately below its client edge. Use
    # its own geometry, not the root image extent or an assumed canvas origin.
    $point = Family-Point $header $menu.window_id @(20, 12)
    $menuCloseMark = $script:observed.Count
    Click-FamilyPoint $point
    $selected = Wait-Lab 'host' { param($e) $e.event -eq 'fixture_family' -and $e.action -eq 'menu_selected' -and $e.hwnd -eq $source.hwnd } $mark
    if ($selected.command -ne 4) { throw 'Native menu click did not select its first Toggle item' }
    $null = Wait-Lab 'client' { param($e) $e.message.WindowClosed.window_id -eq $menu.window_id } $mark
    Resume-FamilyInput $Attachment.id $menuCloseMark $header.mapping_id
    $null = Family-Frame $Attachment.id @($Target.window_id)
    $null = Assert-Color $true $Target.window_id $Attachment.id
    $null = Assert-FamilyList $app $initialIds
    Assert-FamilyAttachment $Attachment $mark
    $checks.Add('remote pointer selects the real native menu item; root changes to white and menu retires without replacing its attachment')

    $mark = $script:observed.Count
    Tap-FamilyKey 120 # F9 opens a native owned window and disables its owner.
    $created = Wait-Lab 'host' { param($e) $e.event -eq 'fixture_family' -and $e.action -eq 'created' -and $e.kind -eq 'modal' -and $e.owner -eq $source.hwnd } $mark
    $modal = (Wait-Lab 'client' { param($e) $e.message.WindowOpened.window.role -eq 'Owned' -and $e.message.WindowOpened.window.parent_window_id -eq $Target.window_id } $mark).message.WindowOpened.window
    if ($modal.app_id -ne $app) { throw 'Owned modal belongs to a different APP lifetime' }
    $header = Family-Frame $Attachment.id @($Target.window_id, $modal.window_id) -ForInput
    $rootSurface = $header.mapping.Window.surfaces | Where-Object window_id -eq $Target.window_id
    if ($rootSurface.enabled -or $header.mapping.Window.surfaces[0].window_id -ne $modal.window_id) { throw 'Disabled owner/modal composition order is wrong' }
    $null = Assert-FamilyList $app ($initialIds + @($modal.window_id))
    $clickMark = $script:observed.Count
    $point = Family-Point $header $modal.window_id @(60, 60)
    Click-FamilyPoint $point
    $click = Wait-Lab 'host' { param($e) $e.event -eq 'fixture_input' -and $e.hwnd -eq $created.hwnd -and $e.message -eq 514 } $clickMark
    if ($click.point[0] -ne 60 -or $click.point[1] -ne 60) { throw 'Composed modal click was not routed to its exact native client pixel' }
    Tap-FamilyKey 135 # Modal's independent black/white oracle.
    $deadline = [DateTime]::UtcNow.AddSeconds(10)
    do {
        $header = Family-Frame $Attachment.id @($Target.window_id, $modal.window_id)
        $point = Family-Point $header $modal.window_id @(60, 60)
        $decoded = Read-Pixels 'sample' $point
        $presented = Read-Pixels 'sample-presented' $point
        $white = @($decoded.points[0].bgra[0..2] + $presented.points[0].bgra[0..2] | Where-Object { $_ -le 235 }).Count -eq 0
        if ($white) { break }
    } while ([DateTime]::UtcNow -lt $deadline)
    if (-not $white) { throw 'Modal native F24 change did not reach decoded and presented composed pixels' }
    Assert-FamilyAttachment $Attachment $mark
    $checks.Add('owned modal disables its owner, stays in the same attachment, receives the exact remote client click and keyboard, and presents its own changed pixels')

    $modalCloseMark = $script:observed.Count
    Tap-FamilyKey 27 # Esc closes the owned modal, re-enabling its original owner.
    $null = Wait-Lab 'host' { param($e) $e.event -eq 'fixture_family' -and $e.action -eq 'owner_enabled' -and $e.hwnd -eq $source.hwnd -and $e.enabled } $mark
    $null = Wait-Lab 'client' { param($e) $e.message.WindowClosed.window_id -eq $modal.window_id } $mark
    Resume-FamilyInput $Attachment.id $modalCloseMark $header.mapping_id
    $header = Family-Frame $Attachment.id @($Target.window_id)
    if (-not $header.mapping.Window.surfaces[0].enabled) { throw 'Modal closure left the owner disabled in the frame mapping' }
    $null = Assert-FamilyList $app $initialIds
    Assert-FamilyAttachment $Attachment $mark
    $checks.Add('Esc retires only the modal and restores the original enabled window in the existing attachment')

    $mark = $script:observed.Count
    Tap-FamilyKey 121 # F10 creates a separate ownerless top-level in the same APP.
    $createdTop = Wait-Lab 'host' { param($e) $e.event -eq 'fixture_family' -and $e.action -eq 'created' -and $e.kind -eq 'top_level' } $mark
    $independent = (Wait-Lab 'client' { param($e) $e.message.WindowOpened.window.role -eq 'Independent' } $mark).message.WindowOpened.window
    if ($independent.app_id -ne $app -or $null -ne $independent.parent_window_id -or $independent.window_id -in $initialIds) { throw 'New independent window was not assigned a fresh ID in the same APP' }
    $null = Assert-FamilyList $app ($initialIds + @($independent.window_id))
    Assert-FamilyAttachment $Attachment $mark
    $selected = Reply @{ cmd = 'attach'; window_id = $independent.window_id } 'Attached'
    Focus-Target
    $null = Assert-Color $false $independent.window_id $selected.attachment.id
    if ($selected.attachment.target.Window.app_id -ne $app -or $selected.attachment.id -eq $Attachment.id) { throw 'Independent selection did not keep the APP with a fresh single attachment' }
    $checks.Add('native F10 announces a new independent top-level in the same APP; selecting it presents its own black pixels through one fresh attachment')

    $mark = $script:observed.Count
    $hostProcess.CloseOwnedWindow([long]$source.hwnd)
    $null = Wait-Lab 'client' { param($e) $e.message.WindowClosed.window_id -eq $Target.window_id } $mark
    Assert-SingleAttachment (Reply @{ cmd = 'state' } 'Status').status $selected.attachment
    $null = Assert-FamilyList $app @($other.window_id, $independent.window_id)
    $null = Assert-Color $false $independent.window_id $selected.attachment.id
    for ($index = $mark; $index -lt $script:observed.Count; $index++) {
        if ($script:observed[$index].Value.message.AppClosed.app_id -eq $app) { throw 'Closing the original window incorrectly retired the still-live APP' }
    }
    $checks.Add('closing the original window leaves its independently selected sibling, APP identity, attachment and rendered pixels alive')

    $otherNative = $ready.windows | Where-Object window_id -eq $other.window_id
    $hostProcess.CloseOwnedWindow([long]$otherNative.hwnd)
    $null = Wait-Lab 'client' { param($e) $e.message.WindowClosed.window_id -eq $other.window_id } $mark
    $null = Assert-FamilyList $app @($independent.window_id)
    $mark = $script:observed.Count
    Tap-FamilyKey 122 # F11 closes only the selected last top-level.
    $null = Wait-Lab 'host' { param($e) $e.event -eq 'fixture_family' -and $e.action -eq 'destroyed' -and $e.hwnd -eq $createdTop.hwnd } $mark
    $null = Wait-Lab 'client' { param($e) $e.message.WindowClosed.window_id -eq $independent.window_id } $mark
    $null = Wait-Lab 'client' { param($e) $e.message.AppClosed.app_id -eq $app } $mark
    $retired = (Wait-Lab 'client' { param($e) $e.message.AttachmentRetired.attachment -eq $selected.attachment.id } $mark).message.AttachmentRetired
    if ($retired.reason -ne 'SourceClosed' -or $retired.cleanup -ne 'Complete') { throw 'Last window did not retire with confirmed input cleanup' }
    $null = Assert-FamilyList $app @()
    if ((Reply @{ cmd = 'state' } 'Status').status.attachments.Count -ne 0) { throw 'Last APP window left an attachment alive' }
    $checks.Add('closing the last native top-level emits WindowClosed and AppClosed, retires its attachment, and leaves the authenticated session usable')
}

try {
    $identity = Join-Path $EvidenceDirectory 'identities'
    & (Join-Path $BinaryDirectory 'anyremote-debug-client.exe') identities --directory $identity
    if ($LASTEXITCODE -ne 0) { throw 'Identity generation failed' }
    $hostProcess = Start-Lab 'host' 'anyremote-windows-host.exe' @('--listen', '127.0.0.1:0', '--identity', (Join-Path $identity 'server.json'), '--fixture', '--software')
    $ready = Wait-Lab 'host' { param($e) $e.event -eq 'ready' }
    if ($ready.windows.Count -ne 2) { throw 'Expected two owned fixture windows' }
    $client = Start-Lab 'client' 'anyremote-debug-client.exe' @('--connect', $ready.listen, '--identity', (Join-Path $identity 'client.json'), '--software', '--no-activate', '--stdio')
    $viewerReady = Wait-Lab 'client' { param($e) $e.event -eq 'ready' }
    $surfaceHwnd = [Convert]::ToInt64(([string]$viewerReady.surface_hwnd -replace '^0x', ''), 16)
    if ($surfaceHwnd -eq 0) { throw 'Client did not report its video surface HWND' }
    $null = Wait-Lab 'client' { param($e) $e.event -eq 'connected' }
    $welcome = Wait-Lab 'client' { param($e) $null -ne $e.message.Welcome }
    $initialConnection = $welcome.message.Welcome.connection_id
    Assert-RemoteAllowed
    $windows = (Reply @{ cmd = 'list' } 'Windows').windows
    if ($windows.Count -ne 2) { throw 'List must contain only the two explicit targets' }
    $target = $windows[0]
    $attached = Reply @{ cmd = 'attach'; window_id = $target.window_id } 'Attached'
    $initialAttachment = $attached.attachment.id
    $null = Wait-Lab 'client' { param($e) $e.event -eq 'frame' -and $e.presented }
    Focus-Target
    $null = Assert-Color $false
    $checks.Add('authenticated QUIC, explicit window enumeration, attach, native presentation')

    if ($MediaIsolation) {
        Assert-MediaIsolation $target $windows $attached.attachment
    } elseif ($WindowFamily) {
        if ($ViewerFocus) { Focus-FamilyViewer $target $attached.attachment }
        Assert-WindowFamily $target $windows $attached.attachment
    } else {
    $nativeMark = $script:observed.Count
    $down = Reply @{ cmd = 'key'; message = 256; virtual_key = 135; lparam = 1 } 'InputResult'
    if ($down.state.keyboard.pressed.Count -ne 1) { throw 'DOWN not held in receiver state' }
    $up = Reply @{ cmd = 'key'; message = 257; virtual_key = 135; lparam = 3221225473 } 'InputResult'
    if ($up.state.keyboard.pressed.Count -ne 0) { throw 'UP did not clear receiver state' }
    $null = Wait-Lab 'host' { param($e) $e.event -eq 'fixture_input' -and $e.message -eq 257 -and $e.wparam -eq 135 } $nativeMark
    $pixels = Assert-Color $true
    $checks.Add('raw F24 DOWN/UP, native receipt, captured/encoded/network/decoded/displayed white pixels')

    $viewId = Send-Debug @{ cmd = 'view'; size = @(709, 503) }
    $null = Wait-Lab 'client' { param($e) $e.event -eq 'view' -and $e.id -eq $viewId }
    $pixels = Assert-Color $true
    $geometry = $pixels.header.mapping.Window.geometry
    $imagePoint = @([int]($geometry.client[0] - $geometry.capture_origin[0] + 60), [int]($geometry.client[1] - $geometry.capture_origin[1] + 60))
    $nativeMark = $script:observed.Count
    $null = Reply @{ cmd = 'button'; point = $imagePoint; button = 'left'; down = $true } 'InputResult'
    $null = Reply @{ cmd = 'button'; point = $imagePoint; button = 'left'; down = $false } 'InputResult'
    $click = Wait-Lab 'host' { param($e) $e.event -eq 'fixture_input' -and $e.message -eq 514 } $nativeMark
    if (($click.lparam -band 65535) -ne 60 -or (($click.lparam -shr 16) -band 65535) -ne 60) { throw 'Pointer did not reach client pixel (60,60)' }
    $checks.Add('viewer scale and physical image-to-window pointer mapping, native click at (60,60)')

    Assert-NativeViewerInput $pixels.header

    $mark = $script:observed.Count
    $null = Reply @{ cmd = 'resize'; size = @(641, 361) } 'Resized'
    $null = Wait-Lab 'client' { param($e) $e.event -eq 'frame' -and $e.generation -gt $pixels.header.generation } $mark
    $resized = Assert-Color $true
    if (($resized.header.mapping.Window.geometry.client[2] - $resized.header.mapping.Window.geometry.client[0]) -ne 641 -or ($resized.header.mapping.Window.geometry.client[3] - $resized.header.mapping.Window.geometry.client[1]) -ne 361) { throw 'Remote client dimensions mismatch' }
    $checks.Add('odd remote client resize, new video generation, displayed pixel preservation')
    Focus-Target -AllowViewerClick
    $null = Assert-Color $true

    $nativeMark = $script:observed.Count
    $null = Reply @{ cmd = 'button'; point = @(100, 100); button = 'left'; down = $true } 'InputResult'
    $held = Reply @{ cmd = 'key'; message = 256; virtual_key = 135; lparam = 1 } 'InputResult'
    $disconnectId = Send-Debug @{ cmd = 'disconnect' }
    $null = Wait-Lab 'client' { param($e) $e.event -eq 'disconnected' -and $e.id -eq $disconnectId }
    $null = Wait-Lab 'host' { param($e) $e.event -eq 'fixture_input' -and $e.message -eq 257 -and $e.wparam -eq 135 } $nativeMark
    $null = Wait-Lab 'host' { param($e) $e.event -eq 'fixture_input' -and $e.message -eq 514 } $nativeMark
    $mark = $script:observed.Count
    $reconnectId = Send-Debug @{ cmd = 'reconnect' }
    $null = Wait-Lab 'client' { param($e) $e.event -eq 'connected' -and $e.id -eq $reconnectId } $mark
    Assert-RemoteAllowed
    $reattached = Wait-Lab 'client' { param($e) $null -ne $e.message.Attached } $mark
    if ($reattached.message.Attached.attachment.id -eq $initialAttachment -or $reattached.message.Attached.attachment.connection_id -eq $initialConnection -or $reattached.message.Attached.view.Window.window_id -ne $target.window_id -or $reattached.message.Attached.view.Window.process_id -ne $target.process_id) { throw 'Reconnect did not preserve window with fresh connection/attachment' }
    Focus-Target
    $state = Reply @{ cmd = 'state' } 'Status'
    if ($state.status.lease.Held.attachment -ne $reattached.message.Attached.attachment.id) { throw 'New attachment did not acquire control lease' }
    $ignoredId = Send-Debug @{ cmd = 'key'; message = 256; virtual_key = 135; lparam = 1073741825 }
    $null = Wait-Lab 'client' { param($e) $e.event -eq 'input_ignored' -and $e.id -eq $ignoredId }
    $ignoredId = Send-Debug @{ cmd = 'key'; message = 257; virtual_key = 135; lparam = 3221225473 }
    $null = Wait-Lab 'client' { param($e) $e.event -eq 'input_ignored' -and $e.id -eq $ignoredId }
    $checks.Add('held key/button disconnect releases native UP; reconnect preserves source with fresh attachment; held repeat blocked until physical UP')

    $null = Assert-Color $false
    $nativeMark = $script:observed.Count
    $null = Reply @{ cmd = 'key'; message = 256; virtual_key = 135; lparam = 1 } 'InputResult'
    $result.intentional_kill_pid = $client.Process.Id
    $client.Process.Kill($true)
    if (-not $client.Process.WaitForExit(5000)) { throw 'Killed client did not exit' }
    # QUIC peer liveness has a documented 30s idle deadline; abrupt death has no close frame.
    $null = Wait-Lab 'host' { param($e) $e.event -eq 'fixture_input' -and $e.message -eq 257 -and $e.wparam -eq 135 } $nativeMark 45
    $checks.Add('abrupt client process death releases held native key within transport liveness deadline')

    $mark = $script:observed.Count
    $client = Start-Lab 'client' 'anyremote-debug-client.exe' @('--connect', $ready.listen, '--identity', (Join-Path $identity 'client.json'), '--software', '--no-activate', '--stdio')
    $viewerReady = Wait-Lab 'client' { param($e) $e.event -eq 'ready' } $mark
    $viewerHwnd = [Convert]::ToInt64(([string]$viewerReady.viewer_hwnd -replace '^0x', ''), 16)
    $surfaceHwnd = [Convert]::ToInt64(([string]$viewerReady.surface_hwnd -replace '^0x', ''), 16)
    if ($viewerHwnd -eq 0 -or $surfaceHwnd -eq 0) { throw 'Reconnected client did not report its owned viewer HWNDs' }
    $null = Wait-Lab 'client' { param($e) $e.event -eq 'connected' } $mark
    Assert-RemoteAllowed
    $null = Reply @{ cmd = 'attach'; window_id = $target.window_id } 'Attached'
    Focus-Target -AllowViewerClick
    $null = Reply @{ cmd = 'detach' } 'Detached'
    $other = $windows | Where-Object window_id -ne $target.window_id
    $null = Reply @{ cmd = 'attach'; window_id = $other.window_id } 'Attached'
    Focus-Target -AllowViewerClick
    $null = Assert-Color $false
    $null = Reply @{ cmd = 'detach' } 'Detached'
    $switchStart = Reply @{ cmd = 'attach'; window_id = $target.window_id } 'Attached'
    Focus-Target -AllowViewerClick
    $checks.Add('detach/attach switches owned window targets within one connection without closing either source')
    Assert-UiWindowSwitch $target $other $switchStart.attachment
    $mark = $script:observed.Count
    $nativeTarget = $ready.windows | Where-Object window_id -eq $target.window_id
    $hostProcess.CloseOwnedWindow([long]$nativeTarget.hwnd)
    $retired = (Wait-Lab 'client' { param($e) $e.message.AttachmentRetired.reason -eq 'SourceClosed' } $mark).message.AttachmentRetired
    if ($retired.cleanup -ne 'Complete') { throw 'Source closed with native cleanup pending' }
    $null = Wait-Lab 'client' { param($e) $e.message.WindowClosed.window_id -eq $target.window_id } $mark
    $checks.Add('source closure reported, active attachment retired')
    }
    $quitId = Send-Debug @{ cmd = 'quit' }
    if (-not $client.Process.WaitForExit(10000) -or $client.Process.ExitCode -ne 0) { throw 'Client clean exit failed' }
    $hostProcess.Send('quit')
    if (-not $hostProcess.Process.WaitForExit(10000) -or $hostProcess.Process.ExitCode -ne 0) { throw 'Host native cleanup failed' }
    $checks.Add('clean client/host shutdown and owned fixture cleanup')
    $result.passed = $true
} catch {
    $result.error = $_.ToString() + "`n" + $_.ScriptStackTrace
} finally {
    if ($null -ne $script:mediaPause) {
        try { $script:mediaPause.Dispose() } catch { $result.media_cleanup_error = $_.ToString(); $result.passed = $false }
    }
    foreach ($child in $children) {
        try {
            if (-not $child.Process.HasExited) {
                $child.Send($(if ($child.Process.StartInfo.FileName.EndsWith('anyremote-windows-host.exe')) { 'quit' } else { '{"id":999999,"cmd":"quit"}' }))
                $null = $child.Process.WaitForExit(5000)
            }
            $result.children += @{ pid = $child.Process.Id; executable = $child.Process.StartInfo.FileName; exited_before_cleanup = $child.Process.HasExited; exit_code = $(if ($child.Process.HasExited) { $child.Process.ExitCode } else { $null }) }
        } catch { $result.children += @{ cleanup_error = $_.ToString() } }
        $child.Dispose()
    }
    $result | ConvertTo-Json -Depth 24 | Set-Content -LiteralPath (Join-Path $EvidenceDirectory 'result.tmp') -Encoding utf8
    Move-Item -LiteralPath (Join-Path $EvidenceDirectory 'result.tmp') -Destination (Join-Path $EvidenceDirectory 'result.json')
}
$result | ConvertTo-Json -Depth 24
if (-not $result.passed) { exit 1 }
