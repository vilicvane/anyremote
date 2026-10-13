#requires -Version 7.0
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$BinaryDirectory,
    [Parameter(Mandatory)][string]$EvidenceDirectory
)

$ErrorActionPreference = 'Stop'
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
public sealed class RemoteDebugProcess : IDisposable {
    public sealed class Line { public string Name; public string Text; }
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
            if (!Lines.TryAdd(new Line { Name = name, Text = e.Data })) Overflow = true;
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
    public void CloseOwnedWindow(long hwnd) {
        CheckOwnedWindow(hwnd);
        if(!PostMessageW(new IntPtr(hwnd), 0x0010, UIntPtr.Zero, IntPtr.Zero)) throw new Exception("WM_CLOSE failed");
    }
}
'@

$script:observed = [Collections.Generic.List[object]]::new()
$script:request = 0
$checks = [Collections.Generic.List[string]]::new()
$children = [Collections.Generic.List[RemoteDebugProcess]]::new()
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
        $script:observed.Add(@{ Name = $line.Name; Value = $value })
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
    return $reply.message[$Variant]
}
function Focus-Target {
    $mark = $script:observed.Count
    $null = Reply @{ cmd = 'focus' } 'Active'
    $null = Wait-Lab 'client' { param($e) $e.message.InputAck.state.synchronized -eq $true } $mark
}
function Read-Pixels([string]$Command, [int[]]$Point) {
    $id = Send-Debug @{ cmd = $Command; points = ,$Point }
    $reply = Wait-Lab 'client' { param($e) $e.id -eq $id -and $e.event -in @('sample', 'error') }
    if ($reply.event -ne 'sample') { throw ($reply | ConvertTo-Json -Compress) }
    return $reply
}
function Assert-Color([bool]$White) {
    $deadline = [DateTime]::UtcNow.AddSeconds(10)
    do {
        $mark = $script:observed.Count
        $null = Reply @{ cmd = 'keyframe' } 'KeyframeRequested'
        $null = Wait-Lab 'client' { param($e) $e.event -eq 'frame' -and $e.presented } $mark
        $decoded = Read-Pixels 'sample' @(100, 100)
        $pixel = $decoded.points[0].bgra
        $matches = if ($White) { $pixel[0] -gt 235 -and $pixel[1] -gt 235 -and $pixel[2] -gt 235 } else { $pixel[0] -lt 20 -and $pixel[1] -lt 20 -and $pixel[2] -lt 20 }
        if ($matches) {
            $presented = Read-Pixels 'sample-presented' @(100, 100)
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
        if ($event.message.Error.code -eq 'InputRejected' -or ($event.event -eq 'error' -and $event.code -eq 'native_input')) {
            throw ('Viewer native input failed: ' + ($event | ConvertTo-Json -Depth 20 -Compress))
        }
    }
}

function Assert-NativeViewerInput($Header) {
    # The first posted DOWN calls SetFocus(surface) in the real WndProc, so its
    # Focus/Activate/reset handshake starts before this same queued DOWN/UP pair.
    # No JSON pointer/button command is used by any case in this function.
    $point = @([int]($Header.geometry.client[0] - $Header.geometry.capture_origin[0] + 60), [int]($Header.geometry.client[1] - $Header.geometry.capture_origin[1] + 60))
    $surfacePoint = Surface-Point $point $Header
    $before = Client-State
    if ($before.focused) { throw 'First-click regression requires a surface that has not yet received focus' }
    $mark = $script:observed.Count
    $client.PostOwnedClick($surfaceHwnd, $surfacePoint[0], $surfacePoint[1])
    $null = Wait-Lab 'client' { param($e) $e.event -eq 'focus' -and $e.focused } $mark
    $null = Wait-Lab 'client' { param($e) $null -ne $e.message.Active } $mark
    $null = Wait-Lab 'client' { param($e) $e.message.InputAck.state.synchronized -eq $true -and $null -ne $e.message.InputAck.sequence } $mark
    $firstDown = Wait-Lab 'host' { param($e) $e.event -eq 'fixture_input' -and $e.message -eq 513 } $mark
    $firstUp = Wait-Lab 'host' { param($e) $e.event -eq 'fixture_input' -and $e.message -eq 514 } $mark
    if ($firstUp.count -ne $firstDown.count + 1) { throw 'First viewer click was duplicated or reordered' }
    $null = Wait-Lab 'client' { param($e) $e.message.InputAck.state.synchronized -eq $true -and $e.message.InputAck.buttons -contains 'Left' } $mark
    $null = Wait-Lab 'client' { param($e) $e.message.InputAck.state.synchronized -eq $true -and $null -eq $e.message.InputAck.sequence -and $e.message.InputAck.buttons.Count -eq 0 } $mark
    if (-not (Client-State).synchronized) { throw 'First-click handshake left input unsynchronized' }
    Assert-NoInputFailure $mark
    $checks.Add('viewer WndProc: first surface focus activates/reset-ACKs then preserves the queued native DOWN/UP pair')

    $titleHeight = [int]($Header.geometry.client[1] - $Header.geometry.capture_origin[1])
    if ($titleHeight -lt 2) { throw 'Fixture capture has no title bar for nonclient regression' }
    $caption = Surface-Point @([int]($Header.size[0] / 2), [int]($titleHeight / 2)) $Header
    $epoch = (Client-State).epoch
    $mark = $script:observed.Count
    $client.PostOwnedPointer($surfaceHwnd, 512, $caption[0], $caption[1], 0)
    $client.PostOwnedClick($surfaceHwnd, $surfacePoint[0], $surfacePoint[1])
    $nextDown = Wait-Lab 'host' { param($e) $e.event -eq 'fixture_input' -and $e.message -eq 513 } $mark
    $nextUp = Wait-Lab 'host' { param($e) $e.event -eq 'fixture_input' -and $e.message -eq 514 } $mark
    if ($nextDown.count -ne $firstUp.count + 1 -or $nextUp.count -ne $nextDown.count + 1) { throw 'Caption hover changed the expected native click count' }
    $null = Wait-Lab 'client' { param($e) $e.message.InputAck.state.synchronized -eq $true -and $null -eq $e.message.InputAck.sequence -and $e.message.InputAck.buttons.Count -eq 0 } $mark
    $after = Client-State
    if (-not $after.synchronized -or $after.epoch -ne $epoch) { throw 'Caption hover invalidated the input epoch' }
    Assert-NoInputFailure $mark
    $checks.Add('viewer WndProc: capture-title WM_MOUSEMOVE is ignored without breaking the next client-area click or epoch')

    $mark = $script:observed.Count
    $client.PostOwnedPointer($surfaceHwnd, 513, $surfacePoint[0], $surfacePoint[1], 1)
    $null = Wait-Lab 'host' { param($e) $e.event -eq 'fixture_input' -and $e.message -eq 513 } $mark
    $null = Wait-Lab 'client' { param($e) $e.message.InputAck.buttons -contains 'Left' } $mark
    $releaseMark = $script:observed.Count
    $client.PostOwnedPointer($surfaceHwnd, 514, -12, -12, 0)
    $null = Wait-Lab 'host' { param($e) $e.event -eq 'fixture_input' -and $e.message -eq 514 } $releaseMark
    $null = Wait-Lab 'client' { param($e) $null -ne $e.message.InputAck -and $e.message.InputAck.buttons.Count -eq 0 } $releaseMark
    Assert-NoInputFailure $mark
    $checks.Add('viewer WndProc: captured button UP outside the video viewport releases native ownership')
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
    $windows = (Reply @{ cmd = 'list' } 'Windows').windows
    if ($windows.Count -ne 2) { throw 'List must contain only the two explicit targets' }
    $target = $windows[0]
    $attached = Reply @{ cmd = 'attach'; window_id = $target.window_id } 'Attached'
    $initialAttachment = $attached.attachment.id
    $null = Wait-Lab 'client' { param($e) $e.event -eq 'frame' -and $e.presented }
    Focus-Target
    $null = Assert-Color $false
    $checks.Add('authenticated QUIC, explicit window enumeration, attach, native presentation')

    $nativeMark = $script:observed.Count
    $down = Reply @{ cmd = 'key'; message = 256; virtual_key = 135; lparam = 1 } 'InputAck'
    if ($down.state.pressed.Count -ne 1) { throw 'DOWN not held in receiver state' }
    $up = Reply @{ cmd = 'key'; message = 257; virtual_key = 135; lparam = 3221225473 } 'InputAck'
    if ($up.state.pressed.Count -ne 0) { throw 'UP did not clear receiver state' }
    $null = Wait-Lab 'host' { param($e) $e.event -eq 'fixture_input' -and $e.message -eq 257 -and $e.wparam -eq 135 } $nativeMark
    $pixels = Assert-Color $true
    $checks.Add('raw F24 DOWN/UP, native receipt, captured/encoded/network/decoded/displayed white pixels')

    $viewId = Send-Debug @{ cmd = 'view'; size = @(709, 503) }
    $null = Wait-Lab 'client' { param($e) $e.event -eq 'view' -and $e.id -eq $viewId }
    $pixels = Assert-Color $true
    $geometry = $pixels.header.geometry
    $imagePoint = @([int]($geometry.client[0] - $geometry.capture_origin[0] + 60), [int]($geometry.client[1] - $geometry.capture_origin[1] + 60))
    $nativeMark = $script:observed.Count
    $null = Reply @{ cmd = 'button'; point = $imagePoint; button = 'left'; down = $true } 'InputAck'
    $null = Reply @{ cmd = 'button'; point = $imagePoint; button = 'left'; down = $false } 'InputAck'
    $click = Wait-Lab 'host' { param($e) $e.event -eq 'fixture_input' -and $e.message -eq 514 } $nativeMark
    if (($click.lparam -band 65535) -ne 60 -or (($click.lparam -shr 16) -band 65535) -ne 60) { throw 'Pointer did not reach client pixel (60,60)' }
    $checks.Add('viewer scale and physical image-to-window pointer mapping, native click at (60,60)')

    Assert-NativeViewerInput $pixels.header

    $mark = $script:observed.Count
    $null = Reply @{ cmd = 'resize'; size = @(641, 361) } 'Resized'
    $null = Wait-Lab 'client' { param($e) $e.event -eq 'frame' -and $e.generation -gt $pixels.header.generation } $mark
    $resized = Assert-Color $true
    if (($resized.header.geometry.client[2] - $resized.header.geometry.client[0]) -ne 641 -or ($resized.header.geometry.client[3] - $resized.header.geometry.client[1]) -ne 361) { throw 'Remote client dimensions mismatch' }
    $checks.Add('odd remote client resize, new video generation, displayed pixel preservation')
    Focus-Target
    $null = Assert-Color $true

    $nativeMark = $script:observed.Count
    $null = Reply @{ cmd = 'button'; point = @(100, 100); button = 'left'; down = $true } 'InputAck'
    $held = Reply @{ cmd = 'key'; message = 256; virtual_key = 135; lparam = 1 } 'InputAck'
    $disconnectId = Send-Debug @{ cmd = 'disconnect' }
    $null = Wait-Lab 'client' { param($e) $e.event -eq 'disconnected' -and $e.id -eq $disconnectId }
    $null = Wait-Lab 'host' { param($e) $e.event -eq 'fixture_input' -and $e.message -eq 257 -and $e.wparam -eq 135 } $nativeMark
    $null = Wait-Lab 'host' { param($e) $e.event -eq 'fixture_input' -and $e.message -eq 514 } $nativeMark
    $mark = $script:observed.Count
    $reconnectId = Send-Debug @{ cmd = 'reconnect' }
    $null = Wait-Lab 'client' { param($e) $e.event -eq 'connected' -and $e.id -eq $reconnectId } $mark
    $reattached = Wait-Lab 'client' { param($e) $null -ne $e.message.Attached } $mark
    if ($reattached.message.Attached.attachment.id -eq $initialAttachment -or $reattached.message.Attached.attachment.connection_id -eq $initialConnection -or $reattached.message.Attached.window.window_id -ne $target.window_id -or $reattached.message.Attached.window.process_id -ne $target.process_id) { throw 'Reconnect did not preserve window with fresh connection/attachment' }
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
    $null = Reply @{ cmd = 'key'; message = 256; virtual_key = 135; lparam = 1 } 'InputAck'
    $result.intentional_kill_pid = $client.Process.Id
    $client.Process.Kill($true)
    if (-not $client.Process.WaitForExit(5000)) { throw 'Killed client did not exit' }
    # QUIC peer liveness has a documented 30s idle deadline; abrupt death has no close frame.
    $null = Wait-Lab 'host' { param($e) $e.event -eq 'fixture_input' -and $e.message -eq 257 -and $e.wparam -eq 135 } $nativeMark 45
    $checks.Add('abrupt client process death releases held native key within transport liveness deadline')

    $mark = $script:observed.Count
    $client = Start-Lab 'client' 'anyremote-debug-client.exe' @('--connect', $ready.listen, '--identity', (Join-Path $identity 'client.json'), '--software', '--no-activate', '--stdio')
    $null = Wait-Lab 'client' { param($e) $e.event -eq 'connected' } $mark
    $null = Reply @{ cmd = 'attach'; window_id = $target.window_id } 'Attached'
    Focus-Target
    $null = Reply @{ cmd = 'detach' } 'Detached'
    $other = $windows | Where-Object window_id -ne $target.window_id
    $null = Reply @{ cmd = 'attach'; window_id = $other.window_id } 'Attached'
    Focus-Target
    $null = Assert-Color $false
    $null = Reply @{ cmd = 'detach' } 'Detached'
    $null = Reply @{ cmd = 'attach'; window_id = $target.window_id } 'Attached'
    Focus-Target
    $checks.Add('detach/attach switches owned window targets within one connection without closing either source')
    $mark = $script:observed.Count
    $nativeTarget = $ready.windows | Where-Object window_id -eq $target.window_id
    $hostProcess.CloseOwnedWindow([long]$nativeTarget.hwnd)
    $null = Wait-Lab 'client' { param($e) $e.message.WindowClosed.window_id -eq $target.window_id } $mark
    $checks.Add('source closure reported, active attachment retired')
    $quitId = Send-Debug @{ cmd = 'quit' }
    if (-not $client.Process.WaitForExit(10000) -or $client.Process.ExitCode -ne 0) { throw 'Client clean exit failed' }
    $hostProcess.Send('quit')
    if (-not $hostProcess.Process.WaitForExit(10000) -or $hostProcess.Process.ExitCode -ne 0) { throw 'Host native cleanup failed' }
    $checks.Add('clean client/host shutdown and owned fixture cleanup')
    $result.passed = $true
} catch {
    $result.error = $_.ToString() + "`n" + $_.ScriptStackTrace
} finally {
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
