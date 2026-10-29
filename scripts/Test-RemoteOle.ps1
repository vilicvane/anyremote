#requires -Version 7.0
<#
.SYNOPSIS
Validates cross-process desktop OLE input and cancellation in ANYREMOTE-LAB.
.DESCRIPTION
Starts its own fixture, host and debug client on the limited interactive lab
desktop. The registered target consumes only an owned harmless string in memory.
Success requires native receipts, exact Drop/UP counts and cancellation ordering.
The ignored-Escape negative case uses a separately recorded private cancellation
only after quarantine assertions; it never counts as successful product cancel.
Window-mode OLE routing and arbitrary third-party drop sources are outside scope.
EvidenceDirectory must be new. Its private-identities directory must not be
included in diagnostic exports.
.EXAMPLE
./scripts/Test-RemoteOle.ps1 -BinaryDirectory ./target/debug -EvidenceDirectory C:/AnyRemoteLab/ole-evidence
.EXAMPLE
./scripts/Test-RemoteOle.ps1 -BinaryDirectory ./target/debug -EvidenceDirectory C:/AnyRemoteLab/ole-child-evidence -ChildThreadSource
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$BinaryDirectory,
    [Parameter(Mandatory)][string]$EvidenceDirectory,
    [switch]$ChildThreadSource
)
$ErrorActionPreference = 'Stop'
if ($env:COMPUTERNAME -cne 'ANYREMOTE-LAB') { throw 'Dedicated ANYREMOTE-LAB only.' }
if ([Diagnostics.Process]::GetCurrentProcess().SessionId -eq 0) { throw 'Interactive session required.' }
$BinaryDirectory = (Resolve-Path -LiteralPath $BinaryDirectory).Path
$EvidenceDirectory = [IO.Path]::GetFullPath($EvidenceDirectory)
if (Test-Path -LiteralPath $EvidenceDirectory) { throw 'EvidenceDirectory must be new.' }
$null = New-Item -ItemType Directory -Path $EvidenceDirectory
Add-Type -TypeDefinition @'
using System;
using System.Collections.Concurrent;
using System.Diagnostics;
using System.IO;
using System.Runtime.InteropServices;
public sealed class RemoteOleProcess : IDisposable {
    public sealed class Line { public string Name; public string Text; public long Timestamp; }
    public static BlockingCollection<Line> Lines = new BlockingCollection<Line>(4096);
    public static volatile bool Overflow;
    public readonly Process Process;
    readonly StreamWriter log;
    long logged;
    public RemoteOleProcess(string name, string exe, string[] args, string path) {
        log = new StreamWriter(path, false) { AutoFlush = true };
        var start = new ProcessStartInfo(exe) { UseShellExecute = false, CreateNoWindow = true,
            RedirectStandardInput = true, RedirectStandardOutput = true, RedirectStandardError = true,
            StandardInputEncoding = new System.Text.UTF8Encoding(false),
            StandardOutputEncoding = new System.Text.UTF8Encoding(false),
            StandardErrorEncoding = new System.Text.UTF8Encoding(false) };
        foreach(var arg in args) start.ArgumentList.Add(arg);
        Process = new Process { StartInfo = start };
        DataReceivedEventHandler receive = (sender, e) => {
            if(e.Data == null) return;
            lock(log) {
                logged += e.Data.Length;
                if(e.Data.Length > 65536 || logged > 32L * 1024 * 1024) { Overflow=true; return; }
                log.WriteLine(e.Data);
            }
            if(!Lines.TryAdd(new Line { Name = name, Text = e.Data, Timestamp = Stopwatch.GetTimestamp() })) Overflow = true;
        };
        Process.OutputDataReceived += receive; Process.ErrorDataReceived += receive;
        Process.Start(); Process.BeginOutputReadLine(); Process.BeginErrorReadLine();
    }
    public void Send(string line) { Process.StandardInput.WriteLine(line); Process.StandardInput.Flush(); }
    [DllImport("user32.dll")] static extern bool AllowSetForegroundWindow(uint pid);
    public void PermitForeground() {
        if(Process.HasExited) throw new Exception("Owned process already exited");
        // This grants only this test-created fixture permission. Its own command
        // checks actual native foreground/focus; a grant is not a focus oracle.
        AllowSetForegroundWindow((uint)Process.Id);
    }
    [DllImport("user32.dll")] static extern uint GetWindowThreadProcessId(IntPtr hwnd, out uint pid);
    [DllImport("user32.dll", CharSet=CharSet.Unicode)] static extern IntPtr FindWindowExW(IntPtr parent, IntPtr after, string cls, string title);
    [DllImport("user32.dll")] static extern IntPtr GetDlgItem(IntPtr parent, int id);
    [DllImport("user32.dll")] static extern IntPtr GetParent(IntPtr hwnd);
    [DllImport("user32.dll")] static extern bool PostMessageW(IntPtr hwnd, uint msg, UIntPtr w, IntPtr l);
    // Exercise the retained debug client's real button WndProc and native focus
    // transition. This posts no message to the remote source or OLE capture.
    public void Toolbar(long top, int id) {
        if(id != 1005 && id != 1006) throw new Exception("Only Focus/State are permitted");
        var parent=new IntPtr(top);
        uint pid;
        GetWindowThreadProcessId(parent, out pid);
        if(Process.HasExited || pid != (uint)Process.Id) throw new Exception("Viewer process identity differs");
        var panel=FindWindowExW(parent, IntPtr.Zero, "AnyRemoteDebugConsole", null);
        var button=GetDlgItem(panel, id);
        GetWindowThreadProcessId(button, out pid);
        if(panel == IntPtr.Zero || button == IntPtr.Zero || GetParent(button) != panel || pid != (uint)Process.Id)
            throw new Exception("Owned toolbar button identity differs");
        if(!PostMessageW(button, 0x201, new UIntPtr(1), new IntPtr(0x00050005)) ||
           !PostMessageW(button, 0x202, UIntPtr.Zero, new IntPtr(0x00050005))) throw new Exception("Owned toolbar click failed");
    }
    public void Dispose() {
        if(!Process.HasExited) {
            Process.Kill(true);
            if(!Process.WaitForExit(5000)) throw new Exception("Test-owned process cleanup deadline");
        }
        Process.WaitForExit(); lock(log) log.Dispose(); Process.Dispose();
    }
}
'@

$script:events = [Collections.Generic.List[object]]::new()
$script:request = 0
$children = [Collections.Generic.List[RemoteOleProcess]]::new()
$checks = [Collections.Generic.List[string]]::new()
$trials = [Collections.Generic.List[object]]::new()
$result = [ordered]@{
    passed=$false; checks=$checks; trials=$trials; error=$null; cleanup_error=$null
    children=@(); started_utc=[DateTime]::UtcNow.ToString('o')
    os_version=[Environment]::OSVersion.Version.ToString()
    session_id=[Diagnostics.Process]::GetCurrentProcess().SessionId
    failure_native_state=$null; emergency_cleanup=$false
    child_thread_source=[bool]$ChildThreadSource
}
$fixture = $null; $hostProcess = $null; $client = $null

function Observe-Line($Line) {
    try { $value = $Line.Text | ConvertFrom-Json -AsHashtable -Depth 40 }
    catch { $value = @{ event='text'; text=$Line.Text } }
    if ($script:events.Count -ge 32768) { throw 'Observed event retention bound exceeded.' }
    $script:events.Add(@{ Name=$Line.Name; Value=$value; Timestamp=$Line.Timestamp })
    if ($value.event -eq 'ole_fixture' -and $value.data.kind -in @('ui_error','command_overflow')) {
        throw ('Native fixture failed: ' + ($value | ConvertTo-Json -Compress -Depth 10))
    }
}
function Mark {
    $line=$null
    while ([RemoteOleProcess]::Lines.TryTake([ref]$line)) { Observe-Line $line }
    return $script:events.Count
}
function Observe-Window([int]$Milliseconds) {
    # A negative oracle needs a bounded observation window covering the host's
    # one-second cleanup retry budget. Drain events while waiting; do not poll.
    $deadline=[Diagnostics.Stopwatch]::GetTimestamp()+[long]($Milliseconds*[Diagnostics.Stopwatch]::Frequency/1000)
    while ($true) {
        $remaining=[int][Math]::Ceiling(($deadline-[Diagnostics.Stopwatch]::GetTimestamp())*1000.0/[Diagnostics.Stopwatch]::Frequency)
        if ($remaining -le 0) { return }
        $line=$null
        if ([RemoteOleProcess]::Lines.TryTake([ref]$line,$remaining)) { Observe-Line $line }
        if ([RemoteOleProcess]::Overflow) { throw 'Child output exceeded evidence bound.' }
    }
}
function Wait-Ole([string]$Name, [scriptblock]$Predicate, [int]$After=0, [int]$Seconds=15) {
    $deadline=[Diagnostics.Stopwatch]::GetTimestamp() + $Seconds * [Diagnostics.Stopwatch]::Frequency
    $index=$After
    while ($true) {
        while ($index -lt $script:events.Count) {
            $item=$script:events[$index++]
            if ($item.Name -eq $Name -and (& $Predicate $item.Value)) { return $item.Value }
        }
        if ([RemoteOleProcess]::Overflow) { throw 'Child output exceeded evidence bound.' }
        $remaining=[int][Math]::Ceiling(($deadline-[Diagnostics.Stopwatch]::GetTimestamp())*1000.0/[Diagnostics.Stopwatch]::Frequency)
        if ($remaining -le 0) { throw "Timed out waiting for $Name : $Predicate" }
        $line=$null
        if ([RemoteOleProcess]::Lines.TryTake([ref]$line,$remaining)) { Observe-Line $line }
    }
}
function Start-Owned([string]$Name,[string]$Executable,[string[]]$Arguments) {
    $child=[RemoteOleProcess]::new($Name,$Executable,$Arguments,(Join-Path $EvidenceDirectory "$Name.jsonl"))
    $children.Add($child)
    return $child
}
function Send-Client([hashtable]$Command) {
    $Command.id=++$script:request
    $client.Send(($Command | ConvertTo-Json -Compress -Depth 20))
    return $script:request
}
function Terminal([hashtable]$Command) {
    $id=Send-Client $Command
    return Wait-Ole client { param($e) $e.id -eq $id -and $e.event -in @('reply','error','input_ignored') }
}
function Reply([hashtable]$Command,[string]$Variant) {
    $reply=Terminal $Command
    if ($reply.event -ne 'reply' -or -not $reply.message.ContainsKey($Variant)) {
        throw ('Unexpected client result: ' + ($reply | ConvertTo-Json -Compress -Depth 20))
    }
    $value=$reply.message[$Variant]
    if ($Variant -eq 'InputResult' -and $value.outcome -ne 'Accepted') {
        throw ('Product input rejected: ' + ($value | ConvertTo-Json -Compress -Depth 20))
    }
    return $value
}
function Fixture([hashtable]$Command) {
    if ($Command.command -in @('arm','focus-source','focus-target')) { $fixture.PermitForeground() }
    $Command.id=++$script:request; $id=$script:request
    $fixture.Send(($Command | ConvertTo-Json -Compress -Depth 12))
    $reply=Wait-Ole fixture { param($e) $e.event -eq 'ole_fixture' -and $e.data.kind -eq 'reply' -and $e.data.id -eq $id }
    if (-not $reply.data.ok) { throw ('Owned fixture command failed: ' + $reply.data.error) }
    return $reply.data.state
}
function Client-State {
    $id=Send-Client @{cmd='state'}
    $state=Wait-Ole client { param($e) $e.id -eq $id -and $e.event -eq 'state' }
    $null=Wait-Ole client { param($e) $e.id -eq $id -and $e.event -eq 'reply' -and $null -ne $e.message.Status }
    return $state
}
function Remote-Allowed {
    $status=(Reply @{cmd='windows-session'} WindowsSessionStatus).status
    if ($status.state -ne 'RemoteAllowed') { throw 'Current Windows session has not granted remote control.' }
}
function Ready-Input {
    $deadline=[DateTime]::UtcNow.AddSeconds(15)
    do {
        $state=Client-State
        if ($state.attachment.id -eq $script:attachment.id -and $state.synchronized -and -not $state.arming -and
            $state.frame.attachment -eq $script:attachment.id) { return $state }
        $mark=Mark
        $null=Reply @{cmd='keyframe'} KeyframeRequested
        $null=Wait-Ole client { param($e) $e.event -eq 'frame' -and $e.presented -and $e.attachment -eq $script:attachment.id } $mark
    } while ([DateTime]::UtcNow -lt $deadline)
    throw 'Client input did not become ready after a fresh presented mapping.'
}
function Open-Desktop {
    $mark=Mark
    $view=Reply @{cmd='desktop';display_id=$display.display_id} Attached
    $script:attachment=$view.attachment
    $null=Wait-Ole client { param($e) $e.event -eq 'frame' -and $e.presented -and $e.attachment -eq $script:attachment.id } $mark
    $null=Reply @{cmd='inputreset'} InputResult
    $null=Ready-Input
    return $view
}
function Image-Point([object[]]$ScreenPoint) {
    $point=@(([int]$ScreenPoint[0]-[int]$display.bounds[0]),([int]$ScreenPoint[1]-[int]$display.bounds[1]))
    if ($point[0] -lt 0 -or $point[1] -lt 0 -or $point[0] -ge ($display.bounds[2]-$display.bounds[0]) -or $point[1] -ge ($display.bounds[3]-$display.bounds[1])) {
        throw 'Owned fixture point is outside the authorized display.'
    }
    return ,$point
}
function Start-Drag([string]$Name,[switch]$IgnoreEscape,[switch]$DelayCancelMode,[switch]$OrdinaryCapture) {
    $native=Fixture @{command='arm';ignore_escape=[bool]$IgnoreEscape;delay_cancelmode=[bool]$DelayCancelMode;ordinary_capture=[bool]$OrdinaryCapture}
    if ($native.source_hit.hwnd -ne $native.source -or $native.target_hit.hwnd -ne $native.target -or
        $native.source_hit.pid -ne $fixture.Process.Id -or $native.target_hit.pid -ne $fixture.Process.Id) {
        throw 'Owned source or registered target is occluded at the exact input point.'
    }
    if ($ChildThreadSource -and (-not $native.root_alive -or $native.source_parent -ne $native.source_root -or
        $native.source_ancestor_root -ne $native.source_root -or $native.source_thread -ne $native.ui_thread -or
        $native.source_hit.thread -ne $native.ui_thread -or $native.source_pid -ne $fixture.Process.Id -or
        $native.root_pid -ne $fixture.Process.Id -or $native.root_native_thread -ne $native.source_root_thread -or
        $native.source_thread -eq $native.root_native_thread)) { throw 'Native source-child/root process, ancestry or distinct UI-thread binding differs.' }
    $null=Reply @{cmd='inputreset'} InputResult
    $null=Ready-Input
    $sourcePoint=Image-Point $native.source_point
    $script:dropPoint=Image-Point $native.target_point
    $mark=Mark
    $down=Reply @{cmd='button';point=$sourcePoint;button='left';down=$true} InputResult
    if ($down.state.buttons -notcontains 'Left') { throw 'Product did not own the initial left DOWN.' }
    $enterKind=if ($OrdinaryCapture) { 'capture_enter' } else { 'drag_enter' }
    $null=Wait-Ole fixture { param($e) $e.event -eq 'ole_fixture' -and $e.trial -eq $native.trial -and $e.data.kind -eq $enterKind } $mark
    $moved=Reply @{cmd='pointer';point=$script:dropPoint} InputResult
    if (-not $OrdinaryCapture) {
        $null=Wait-Ole fixture { param($e) $e.event -eq 'ole_fixture' -and $e.trial -eq $native.trial -and $e.data.kind -eq 'target_enter' } $mark
    }
    $state=Fixture @{command='state'}
    $captureClass=if ($OrdinaryCapture) { 'AnyRemoteOleAcceptance' } else { 'CLIPBRDWNDCLASS' }
    if (-not $state.active -or -not $state.left_down -or $state.capture_class -ne $captureClass -or
        -not $state.message_only_capture -or $state.enum_desktop_capture -or $state.capture_pid -ne $fixture.Process.Id -or
        $state.capture_thread -ne $state.ui_thread -or $state.drop_count -ne 0 -or $state.emergency -or $state.mouse_downs -ne 1) {
        throw 'Active native OLE capture does not match the owned fixture and no-drop setup.'
    }
    $trial=[ordered]@{name=$Name;trial=$state.trial;mark=$mark;active=$state;down=$down;move=$moved;result=$null}
    $trials.Add($trial)
    return $trial
}
function Assert-Cancelled($Trial) {
    $decision=Wait-Ole fixture { param($e) $e.event -eq 'ole_fixture' -and $e.trial -eq $Trial.trial -and $e.data.kind -eq 'query_continue' -and $e.data.decision -eq 262401 } $Trial.mark
    $leave=Wait-Ole fixture { param($e) $e.event -eq 'ole_fixture' -and $e.trial -eq $Trial.trial -and $e.data.kind -eq 'target_leave' } $Trial.mark
    $returned=Wait-Ole fixture { param($e) $e.event -eq 'ole_fixture' -and $e.trial -eq $Trial.trial -and $e.data.kind -eq 'drag_return' } $Trial.mark
    $up=Wait-Ole fixture { param($e) $e.event -eq 'ole_fixture' -and $e.trial -eq $Trial.trial -and $e.data.kind -eq 'native_message' -and $e.data.message -eq 514 } $Trial.mark
    $state=Fixture @{command='state'}
    # Escape here is a value-only message to a revalidated capture, not a
    # physical keyboard DOWN. Successful cancellation may retire that capture
    # before its UP can be posted/dequeued; never require posting to a stale HWND.
    # The ignored-Escape negative case below still requires the full live pair.
    if ($decision.data.cancel -or $decision.data.ignored -or -not $decision.data.escape -or -not $decision.data.left_down -or ($decision.data.keys -band 1) -ne 1 -or
        $returned.data.hresult -ne 262401 -or $returned.data.effect -ne 0 -or
        $returned.data.emergency -or $state.emergency -or $state.drop_count -ne 0 -or $state.get_data_calls -ne 0 -or
        $state.left_down -or $state.right_down -or $state.escape_down -or $state.active -or $state.mouse_ups -ne 1 -or $state.escape_downs -ne 1 -or $state.escape_ups -lt 0 -or $state.escape_ups -gt 1 -or
        $decision.sequence -ge $leave.sequence -or $leave.sequence -ge $returned.sequence -or $up.sequence -le $returned.sequence) {
        throw 'Cleanup was not proven native CANCEL decision while held, then target leave/return/UP with zero Drop and one semantic Escape DOWN without replay.'
    }
    $Trial.result=@{decision=$decision;leave=$leave;returned=$returned;up=$up;state=$state}
    $checks.Add("$($Trial.name): native CANCEL decision while held, then target leave/return/UP with zero Drop and no emergency")
}
function Old-Up {
    # Physical/client ownership must see its old UP, but it must never produce a
    # second native UP or a Drop after product cleanup retired the old gesture.
    $reply=Terminal @{cmd='button';point=$script:dropPoint;button='left';down=$false}
    if ($reply.event -ne 'input_ignored') { throw 'Old button UP was not consumed locally after cleanup.' }
    $state=Fixture @{command='state'}
    if ($state.mouse_ups -ne 1 -or $state.drop_count -ne 0 -or $state.get_data_calls -ne 0) { throw 'Old client UP changed the native release or Drop counters.' }
}
function Continue-Client {
    $null=Fixture @{command='focus-target'}
    $null=Reply @{cmd='inputreset'} InputResult
    $null=Ready-Input
    $before=Fixture @{command='state'}
    $mark=Mark
    $null=Reply @{cmd='key';message=256;virtual_key=135;lparam=1} InputResult
    $null=Reply @{cmd='key';message=257;virtual_key=135;lparam=3221225473} InputResult
    $down=Wait-Ole fixture { param($e) $e.event -eq 'ole_fixture' -and $e.data.kind -eq 'native_message' -and $e.data.message -eq 256 -and $e.data.wparam -eq 135 } $mark
    $up=Wait-Ole fixture { param($e) $e.event -eq 'ole_fixture' -and $e.data.kind -eq 'native_message' -and $e.data.message -eq 257 -and $e.data.wparam -eq 135 } $mark
    $after=Fixture @{command='state'}
    if ($after.f24_downs -ne ($before.f24_downs+1) -or $after.f24_ups -ne ($before.f24_ups+1) -or $up.sequence -le $down.sequence -or $after.escape_down) { throw 'Continuation did not deliver exactly one ordered native F24 DOWN/UP pair with physical Escape released.' }
    $checks.Add('Client continuation reached the independent native fixture with F24 DOWN/UP')
}

try {
    $identity=Join-Path $EvidenceDirectory 'private-identities'
    & (Join-Path $BinaryDirectory 'anyremote-debug-client.exe') identities --directory $identity
    if ($LASTEXITCODE -ne 0) { throw 'Identity generation failed.' }
    $fixtureArguments=@('-NoProfile','-File',(Join-Path $PSScriptRoot 'fixtures/Start-OleFixture.ps1'))
    if ($ChildThreadSource) { $fixtureArguments+='-ChildThreadSource' }
    $fixture=Start-Owned fixture (Join-Path $PSHOME 'pwsh.exe') $fixtureArguments
    $nativeReady=(Wait-Ole fixture {param($e) $e.event -eq 'ole_fixture' -and $e.data.kind -eq 'ready'}).data.state
    if ($ChildThreadSource -and ($nativeReady.source -eq $nativeReady.source_root -or $nativeReady.ui_thread -eq $nativeReady.source_root_thread)) { throw 'Child-source mode did not create distinct child and root UI threads.' }
    $hostProcess=Start-Owned host (Join-Path $BinaryDirectory 'anyremote-windows-host.exe') @('--listen','127.0.0.1:0','--identity',(Join-Path $identity 'server.json'),'--app-window',[string]$nativeReady.source_root,'--desktop','--software')
    $hostReady=Wait-Ole host {param($e) $e.event -eq 'ready'}
    $client=Start-Owned client (Join-Path $BinaryDirectory 'anyremote-debug-client.exe') @('--connect',$hostReady.listen,'--identity',(Join-Path $identity 'client.json'),'--software','--no-activate','--stdio')
    $clientReady=Wait-Ole client {param($e) $e.event -eq 'ready'}
    $null=Wait-Ole client {param($e) $e.event -eq 'connected'}
    Remote-Allowed
    $windows=(Reply @{cmd='list'} Windows).windows
    $sourceBinding=@($hostReady.windows | Where-Object hwnd -eq $nativeReady.source_root)
    if ($sourceBinding.Count -ne 1) { throw 'Host source HWND binding is missing or ambiguous.' }
    $app=@($windows | Where-Object { $_.process_id -eq $fixture.Process.Id -and $_.window_id -eq $sourceBinding[0].window_id })
    if ($app.Count -ne 1) { throw 'Expected the exact explicitly authorized fixture source HWND/window ID.' }
    $display=(Reply @{cmd='list-displays'} Displays).displays | Where-Object primary | Select-Object -First 1
    if (-not $display) { throw 'No authorized primary display.' }
    $result.fixture=@{pid=$fixture.Process.Id;created_100ns=$fixture.Process.StartTime.ToUniversalTime().ToFileTimeUtc();initial=$nativeReady}
    $result.display=$display
    $null=Open-Desktop

    $trial=Start-Drag 'normal release control'
    $null=Reply @{cmd='button';point=$script:dropPoint;button='left';down=$false} InputResult
    $returned=Wait-Ole fixture {param($e) $e.event -eq 'ole_fixture' -and $e.trial -eq $trial.trial -and $e.data.kind -eq 'drag_return'} $trial.mark
    $state=Fixture @{command='state'}
    if ($returned.data.hresult -ne 262400 -or $state.drop_count -ne 1 -or -not $state.text_matches -or
        $state.get_data_calls -ne 1 -or $state.mouse_ups -ne 1 -or $state.emergency -or $state.left_down -or $state.active) { throw 'Normal product UP did not make exactly one real memory-only Drop.' }
    $trial.result=@{returned=$returned;state=$state}
    $checks.Add('Cross-process desktop MOVE routes while OLE owns message-only capture; explicit UP makes exactly one real Drop')

    $trial=Start-Drag 'input reset cleanup'
    $trial.cleanup=Terminal @{cmd='inputreset'}
    Assert-Cancelled $trial
    Continue-Client
    Old-Up

    # This control releases normal message-only capture when WM_CANCELMODE
    # actually executes. A sender that times out and queues semantic Escape
    # early will deliver an unwanted Escape after the 300ms procedure returns.
    $trial=Start-Drag 'delayed ordinary capture needs no semantic Escape' -DelayCancelMode -OrdinaryCapture
    $trial.cleanup=Terminal @{cmd='inputreset'}
    $start=Wait-Ole fixture {param($e) $e.event -eq 'ole_fixture' -and $e.trial -eq $trial.trial -and $e.data.kind -eq 'mode_start'} $trial.mark
    $delayEnd=Wait-Ole fixture {param($e) $e.event -eq 'ole_fixture' -and $e.trial -eq $trial.trial -and $e.data.kind -eq 'mode_delay_end'} $trial.mark
    $released=Wait-Ole fixture {param($e) $e.event -eq 'ole_fixture' -and $e.trial -eq $trial.trial -and $e.data.kind -eq 'capture_released'} $trial.mark
    $modeEnd=Wait-Ole fixture {param($e) $e.event -eq 'ole_fixture' -and $e.trial -eq $trial.trial -and $e.data.kind -eq 'mode_end'} $trial.mark
    $up=Wait-Ole fixture {param($e) $e.event -eq 'ole_fixture' -and $e.trial -eq $trial.trial -and $e.data.kind -eq 'native_message' -and $e.data.message -eq 514} $trial.mark
    $delayMs=($delayEnd.qpc-$start.qpc)*1000.0/$start.qpc_frequency
    Continue-Client
    Old-Up
    # The F24 pair plus this native command forms the post-cleanup queue barrier.
    $state=Fixture @{command='state'}
    $trial.result=@{released=$released;up=$up;state=$state}
    $trial.delay=@{start=$start;delay_end=$delayEnd;mode_end=$modeEnd;elapsed_ms=$delayMs}
    if ($delayMs -lt 290 -or $start.data.hwnd -ne $trial.active.capture -or $modeEnd.data.hwnd -ne $trial.active.capture -or
        -not $start.data.left_down -or -not $delayEnd.data.left_down -or -not $released.data.left_down -or -not $modeEnd.data.left_down -or
        $start.sequence -ge $delayEnd.sequence -or $delayEnd.sequence -ge $released.sequence -or
        $released.sequence -ge $modeEnd.sequence -or $modeEnd.sequence -ge $up.sequence -or
        $state.cancel_mode_calls -ne 1 -or $state.active -or $state.capture -ne 0 -or $state.mouse_ups -ne 1 -or
        $state.escape_downs -ne 0 -or $state.escape_ups -ne 0 -or $state.drop_count -ne 0 -or $state.get_data_calls -ne 0 -or
        $state.left_down -or $state.right_down -or $state.escape_down -or $state.emergency) {
        throw 'Delayed ordinary capture must release on mode completion, then one cleanup UP and zero semantic Escape through continuation.'
    }
    $checks.Add('Delayed ordinary capture completes WM_CANCELMODE before cleanup UP and receives zero semantic Escape through native F24 continuation')

    $trial=Start-Drag 'delayed WM_CANCELMODE receipt cleanup' -DelayCancelMode
    $trial.cleanup=Terminal @{cmd='inputreset'}
    Assert-Cancelled $trial
    $start=Wait-Ole fixture {param($e) $e.event -eq 'ole_fixture' -and $e.trial -eq $trial.trial -and $e.data.kind -eq 'mode_start'} $trial.mark
    $delayEnd=Wait-Ole fixture {param($e) $e.event -eq 'ole_fixture' -and $e.trial -eq $trial.trial -and $e.data.kind -eq 'mode_delay_end'} $trial.mark
    $modeEnd=Wait-Ole fixture {param($e) $e.event -eq 'ole_fixture' -and $e.trial -eq $trial.trial -and $e.data.kind -eq 'mode_end'} $trial.mark
    $escape=Wait-Ole fixture {param($e) $e.event -eq 'ole_fixture' -and $e.trial -eq $trial.trial -and $e.data.kind -eq 'native_message' -and $e.data.message -eq 256 -and $e.data.wparam -eq 27} $trial.mark
    $delayMs=($delayEnd.qpc-$start.qpc)*1000.0/$start.qpc_frequency
    if ($delayMs -lt 290 -or $start.data.hwnd -ne $trial.active.capture -or $modeEnd.data.hwnd -ne $trial.active.capture -or
        -not $start.data.left_down -or -not $delayEnd.data.left_down -or -not $modeEnd.data.left_down -or
        $start.sequence -ge $delayEnd.sequence -or $delayEnd.sequence -ge $modeEnd.sequence -or
        $modeEnd.sequence -ge $escape.sequence -or $trial.result.state.cancel_mode_calls -ne 1) {
        throw 'Busy capture did not finish its single native WM_CANCELMODE before Escape receipt and cleanup UP.'
    }
    $trial.delay=@{start=$start;delay_end=$delayEnd;mode_end=$modeEnd;first_escape=$escape;elapsed_ms=$delayMs}
    Continue-Client
    Old-Up

    $trial=Start-Drag 'desktop to APP switch cleanup'
    $switched=Reply @{cmd='attach';window_id=$app[0].window_id} Attached
    if ($switched.attachment.connection_id -ne $script:attachment.connection_id -or $switched.view.Window.process_id -ne $fixture.Process.Id) { throw 'Switch changed the connection or fixture process.' }
    Assert-Cancelled $trial
    $null=Open-Desktop
    Old-Up
    Continue-Client

    $trial=Start-Drag 'detach cleanup'
    $trial.cleanup=Reply @{cmd='detach'} Detached
    Assert-Cancelled $trial
    $null=Open-Desktop
    Old-Up
    Continue-Client

    $trial=Start-Drag 'disconnect cleanup'
    $mark=Mark; $id=Send-Client @{cmd='disconnect'}
    $null=Wait-Ole client {param($e) $e.event -eq 'disconnected' -and $e.id -eq $id} $mark
    Assert-Cancelled $trial
    $mark=Mark; $id=Send-Client @{cmd='reconnect'}
    $null=Wait-Ole client {param($e) $e.event -eq 'connected' -and $e.id -eq $id} $mark
    Remote-Allowed
    $reconnected=Wait-Ole client {param($e) $null -ne $e.message.Attached} $mark
    $script:attachment=$reconnected.message.Attached.attachment
    $null=Wait-Ole client {param($e) $e.event -eq 'frame' -and $e.presented -and $e.attachment -eq $script:attachment.id} $mark
    Continue-Client
    Old-Up

    # Focus/State clicks change native focus in the actual test-owned viewer.
    $mark=Mark
    $client.Toolbar([Convert]::ToInt64($clientReady.viewer_hwnd,16),1005)
    $null=Wait-Ole client {param($e) $e.event -eq 'focus' -and $e.focused} $mark
    $null=Ready-Input
    $trial=Start-Drag 'native viewer focus loss cleanup'
    $beforeBlur=Client-State
    if (-not $beforeBlur.focused -or $beforeBlur.attachment.id -ne $script:attachment.id) { throw 'Viewer was not natively focused immediately before the focus-loss trigger.' }
    $blurMark=Mark
    $client.Toolbar([Convert]::ToInt64($clientReady.viewer_hwnd,16),1006)
    $null=Wait-Ole client {param($e) $e.event -eq 'focus' -and -not $e.focused} $blurMark
    Assert-Cancelled $trial
    Continue-Client
    Old-Up

    $trial=Start-Drag 'destroyed source with surviving UI-thread capture'
    $destroyed=Fixture @{command='destroy-source'}
    if ($destroyed.source_alive -or -not $destroyed.active -or $destroyed.capture -ne $trial.active.capture -or
        $destroyed.capture_pid -ne $fixture.Process.Id -or $destroyed.capture_thread -ne $trial.active.ui_thread -or
        ($ChildThreadSource -and (-not $destroyed.root_alive -or $destroyed.root_native_thread -ne $trial.active.root_native_thread))) {
        throw 'Source destruction did not retain the exact live OLE capture and expected root lifetime.'
    }
    $trial.destroyed=$destroyed
    $chordMark=Mark
    $rightDown=Reply @{cmd='button';point=$script:dropPoint;button='right';down=$true} InputResult
    $null=Wait-Ole fixture {param($e) $e.event -eq 'ole_fixture' -and $e.trial -eq $trial.trial -and $e.data.kind -eq 'native_message' -and $e.data.message -eq 516} $chordMark
    $rightUp=Reply @{cmd='button';point=$script:dropPoint;button='right';down=$false} InputResult
    $null=Wait-Ole fixture {param($e) $e.event -eq 'ole_fixture' -and $e.trial -eq $trial.trial -and $e.data.kind -eq 'native_message' -and $e.data.message -eq 517} $chordMark
    $chordState=Fixture @{command='state'}
    if ($rightDown.state.buttons -notcontains 'Left' -or $rightDown.state.buttons -notcontains 'Right' -or
        $rightUp.state.buttons.Count -ne 1 -or $rightUp.state.buttons -notcontains 'Left' -or
        -not $chordState.active -or -not $chordState.left_down -or $chordState.right_down -or
        $chordState.right_downs -ne 1 -or $chordState.right_ups -ne 1 -or $chordState.drop_count -ne 0 -or
        $chordState.capture -ne $trial.active.capture) { throw 'Destroyed source did not retain a real right-button chord on the original left OLE gesture.' }
    $trial.chord=@{down=$rightDown;up=$rightUp;state=$chordState}
    $checks.Add('Destroyed source accepts a native right DOWN/UP chord through retained capture while the original left drag remains active')
    $trial.cleanup=Terminal @{cmd='detach'}
    Assert-Cancelled $trial
    $null=Open-Desktop
    Old-Up
    Continue-Client

    $trial=Start-Drag 'ignored Escape quarantine' -IgnoreEscape
    $trial.cleanup=Terminal @{cmd='inputreset'}
    $null=Wait-Ole fixture {param($e) $e.event -eq 'ole_fixture' -and $e.trial -eq $trial.trial -and $e.data.kind -eq 'query_continue' -and $e.data.escape -and $e.data.ignored} $trial.mark
    $before=Fixture @{command='state'}
    $trial.repeated=@()
    foreach ($unused in 1..3) { $trial.repeated += Terminal @{cmd='inputreset'} }
    Observe-Window 1200
    $trial.pending_status=Reply @{cmd='state'} Status
    # A fresh native command is the message-pump barrier after repeated requests.
    $after=Fixture @{command='state'}
    if (-not $after.active -or -not $after.left_down -or $after.drop_count -ne 0 -or $after.mouse_ups -ne 0 -or
        $after.escape_downs -ne 1 -or $after.escape_ups -ne 1 -or $after.emergency -or
        $after.capture -ne $before.capture -or $trial.pending_status.status.lease.Releasing.attachment -ne $script:attachment.id) {
        throw 'Ignored Escape did not retain capture/left quarantine and Releasing lease without repost or cleanup UP.'
    }
    $trial.result=@{before=$before;after=$after}
    $checks.Add('Ignored Escape retains capture/left and Releasing lease through the automatic retry budget; repeated reset admission probes cause no takeover or Escape replay')
    # Negative-path cleanup is separate evidence and cannot satisfy success of
    # any positive product cancellation case above.
    $null=Fixture @{command='emergency-cancel'}
    $null=Wait-Ole fixture {param($e) $e.event -eq 'ole_fixture' -and $e.trial -eq $trial.trial -and $e.data.kind -eq 'drag_return'} $trial.mark
    $trial.recovery=Terminal @{cmd='inputreset'}
    $null=Wait-Ole fixture {param($e) $e.event -eq 'ole_fixture' -and $e.trial -eq $trial.trial -and $e.data.kind -eq 'native_message' -and $e.data.message -eq 514} $trial.mark
    $trial.negative_cleanup=Fixture @{command='state'}
    if ($trial.negative_cleanup.active -or $trial.negative_cleanup.left_down -or $trial.negative_cleanup.drop_count -ne 0) { throw 'Negative trial did not clean safely.' }
    Continue-Client
    $result.passed=$true
} catch {
    $result.error=$_.ToString()+"`n"+$_.ScriptStackTrace
    if ($null -ne $fixture -and -not $fixture.Process.HasExited) {
        try { $result.failure_native_state=Fixture @{command='state'} } catch { $result.failure_native_state_error=$_.ToString() }
    }
} finally {
    # First cancel the owned fixture's failed drag without dropping data. Only
    # then release its test-owned physical left; this path is always recorded.
    if ($null -ne $fixture -and -not $fixture.Process.HasExited) {
        try {
            $state=Fixture @{command='state'}
            if ($state.active) {
                $result.emergency_cleanup=$true; $result.passed=$false
                $mark=Mark; $null=Fixture @{command='emergency-cancel'}
                $null=Wait-Ole fixture {param($e) $e.event -eq 'ole_fixture' -and $e.data.kind -in @('drag_return','capture_released')} $mark
                $state=Fixture @{command='state'}
            }
            if ($state.left_down -or $state.right_down) { $result.emergency_cleanup=$true; $result.passed=$false; $null=Fixture @{command='emergency-up'} }
        } catch { $result.cleanup_error=$_.ToString(); $result.passed=$false }
    }
    for ($index=$children.Count-1; $index -ge 0; --$index) {
        $child=$children[$index]
        try {
            if (-not $child.Process.HasExited) {
                if ($child -eq $fixture) { $null=Fixture @{command='quit'} }
                elseif ($child -eq $hostProcess) { $child.Send('quit') }
                else { $child.Send('{"id":999999,"cmd":"quit"}') }
                $null=$child.Process.WaitForExit(10000)
            }
            $result.children+=@{pid=$child.Process.Id;created_100ns=$child.Process.StartTime.ToUniversalTime().ToFileTimeUtc();exited=$child.Process.HasExited;exit_code=$(if($child.Process.HasExited){$child.Process.ExitCode}else{$null})}
            if (-not $child.Process.HasExited -or $child.Process.ExitCode -ne 0) { $result.passed=$false; $result.cleanup_error+="`nOwned process failed clean exit: $($child.Process.Id)" }
        } catch { $result.passed=$false; $result.cleanup_error+="`n$_" }
        finally {
            try { $child.Dispose() }
            catch { $result.passed=$false; $result.cleanup_error+="`nOwned process disposal: $_" }
        }
    }
    try {
        try { $null=Mark }
        catch { $result.passed=$false; $result.cleanup_error+="`nFinal event drain: $_" }
        $script:events | ForEach-Object { $_ | ConvertTo-Json -Compress -Depth 40 } | Set-Content -LiteralPath (Join-Path $EvidenceDirectory 'observed.jsonl') -Encoding utf8
    } catch { $result.passed=$false; $result.cleanup_error+="`nParsed evidence write: $_" }
    finally {
        $result.finished_utc=[DateTime]::UtcNow.ToString('o')
        $result | ConvertTo-Json -Depth 40 | Set-Content -LiteralPath (Join-Path $EvidenceDirectory 'result.json') -Encoding utf8
    }
}
$result | ConvertTo-Json -Depth 40
if (-not $result.passed) { exit 1 }
