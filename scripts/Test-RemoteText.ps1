#requires -Version 7.0
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$BinaryDirectory,
    [Parameter(Mandatory)][string]$TipDll,
    [Parameter(Mandatory)][string]$EvidenceDirectory
)

# Run after installing this build's TIP in the dedicated VM. The fixture is an
# independent native observer; a successful protocol reply alone never proves an edit.
$ErrorActionPreference = 'Stop'
if ([Environment]::MachineName -notin 'ANYREMOTE-LAB','ANYREMOTE-A9457') { throw 'Dedicated AnyRemote text lab VM required.' }
if ([Diagnostics.Process]::GetCurrentProcess().SessionId -eq 0) { throw 'Interactive session required.' }
$BinaryDirectory = (Resolve-Path -LiteralPath $BinaryDirectory).Path
$TipDll = (Resolve-Path -LiteralPath $TipDll).Path
$EvidenceDirectory = [IO.Path]::GetFullPath($EvidenceDirectory)
if (Test-Path -LiteralPath $EvidenceDirectory) { throw 'EvidenceDirectory must be new.' }
$null = New-Item -ItemType Directory -Path $EvidenceDirectory

Add-Type -TypeDefinition @'
using System;
using System.Collections.Concurrent;
using System.Diagnostics;
using System.IO;
using System.Runtime.InteropServices;
public sealed class RemoteTextProcess : IDisposable {
    public sealed class Line { public string Name; public string Text; public long Timestamp; }
    public static BlockingCollection<Line> Lines = new BlockingCollection<Line>(4096);
    public static volatile bool Overflow;
    public readonly Process Process;
    readonly StreamWriter log;
    public RemoteTextProcess(string name, string exe, string[] args, string path) {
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
            lock(log) log.WriteLine(e.Data);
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
$script:composition = 0
$children = [Collections.Generic.List[RemoteTextProcess]]::new()
$checks = [Collections.Generic.List[string]]::new()
$result = [ordered]@{
    passed = $false; checks = $checks; error = $null; children = @()
    actual_dpi = $null; intentional_kill_pid = $null
    binary_directory = $BinaryDirectory; tip_dll = $TipDll
    started_utc = [DateTime]::UtcNow.ToString('o')
    os_version = [Environment]::OSVersion.Version.ToString()
    session_id = [Diagnostics.Process]::GetCurrentProcess().SessionId
    qpc_frequency = [Diagnostics.Stopwatch]::Frequency; cleanup_started_qpc = $null
    failure_native_state = $null; failure_native_state_error = $null
}
function Observe-Line($Line) {
    try { $value = $Line.Text | ConvertFrom-Json -AsHashtable }
    catch { $value = @{ event = 'text'; text = $Line.Text } }
    if ($script:events.Count -ge 16384) { throw 'Observed event retention bound exceeded.' }
    $script:events.Add(@{ Name = $Line.Name; Value = $value; Timestamp = $Line.Timestamp })
}
function Wait-Text([string]$Name, [scriptblock]$Predicate, [int]$After = 0, [int]$Seconds = 15) {
    $deadline = [DateTime]::UtcNow.AddSeconds($Seconds)
    $index = $After
    while ($true) {
        while ($index -lt $script:events.Count) {
            $event = $script:events[$index++]
            if ($event.Name -eq $Name -and (& $Predicate $event.Value)) { return $event.Value }
        }
        if ([RemoteTextProcess]::Overflow) { throw 'Child log queue overflow.' }
        $remaining = [int]($deadline - [DateTime]::UtcNow).TotalMilliseconds
        if ($remaining -le 0) { throw "Timed out waiting for $Name : $Predicate" }
        $line = $null
        if ([RemoteTextProcess]::Lines.TryTake([ref]$line, $remaining)) {
            Observe-Line $line
        }
    }
}
function Start-TextProcess([string]$Name, [string]$Binary, [string[]]$Arguments) {
    $child = [RemoteTextProcess]::new($Name, (Join-Path $BinaryDirectory $Binary), $Arguments, (Join-Path $EvidenceDirectory "$Name.jsonl"))
    $children.Add($child)
    return $child
}
function Send-Client([hashtable]$Command) {
    $Command.id = ++$script:request
    $client.Send(($Command | ConvertTo-Json -Depth 20 -Compress))
    return $script:request
}
function Reply([hashtable]$Command, [string]$Variant) {
    $id = Send-Client $Command
    $response = Wait-Text 'client' { param($e) $e.id -eq $id -and $e.event -in @('reply', 'error', 'input_ignored') }
    if ($response.event -ne 'reply' -or -not $response.message.ContainsKey($Variant)) {
        throw ('Unexpected client reply: ' + ($response | ConvertTo-Json -Depth 20 -Compress))
    }
    return $response.message[$Variant]
}
function Fixture([hashtable]$Command) {
    if ($Command.command -eq 'focus') { $fixture.PermitForeground() }
    $Command.id = ++$script:request
    $id = $script:request
    $fixture.Send(($Command | ConvertTo-Json -Depth 12 -Compress))
    $response = Wait-Text 'fixture' { param($e) $e.event -eq 'text_fixture_reply' -and $e.id -eq $id }
    if (-not $response.ok) { throw ('Fixture failed: ' + $response.error) }
    return $response.state
}
function Units([string]$Text) { return ,@($Text.ToCharArray() | ForEach-Object { [int]$_ }) }
function Assert-Native([string]$Target, [string]$Text, [int]$Compositions) {
    $mark = $script:events.Count
    $state = Fixture @{ command = 'state' }
    # SendInput acceptance is earlier than native WM_CHAR processing. The
    # independent observer wakes this bounded wait when complete UTF-16 arrives.
    if (($state[$Target].utf16 -join ',') -ne ((Units $Text) -join ',') -or ($Compositions -ge 0 -and $state.tsf.compositions -ne $Compositions)) {
        $null = Wait-Text 'fixture' { param($e)
            $e.event -eq 'text_fixture_state' -and
            ($e.state[$Target].utf16 -join ',') -eq ((Units $Text) -join ',') -and
            ($Compositions -lt 0 -or $e.state.tsf.compositions -eq $Compositions)
        } $mark
        $state = Fixture @{ command = 'state' }
    }
    if ($state[$Target].text -cne $Text -or ($state[$Target].utf16 -join ',') -ne ((Units $Text) -join ',')) {
        throw "Native $Target text does not equal expected UTF-16."
    }
    if ($Compositions -ge 0 -and $state.tsf.compositions -ne $Compositions) {
        throw "Native TSF composition count expected $Compositions, got $($state.tsf.compositions)."
    }
    return $state
}
function Text-Reply([hashtable]$Command, [bool]$Accepted = $true) {
    $response = Reply $Command 'TextResult'
    $native = $response.outcome.Ok
    if ($Accepted) {
        if ($null -eq $native -or -not $native.accepted) { throw ('Text operation rejected: ' + ($response | ConvertTo-Json -Depth 20 -Compress)) }
    } elseif ($null -ne $native -and $native.accepted) { throw 'Unsafe/stale text operation was accepted.' }
    return $response
}
function Open-Text([string]$Target = 'rich') {
    $null = Fixture @{ command = 'focus'; target = $Target }
    $mark = $script:events.Count
    $activation = Reply @{ cmd = 'focus' } 'Activation'
    if ($activation.outcome -ne 'Foreground') { throw 'Native target activation was denied.' }
    $null = Wait-Text 'client' { param($e) $e.message.InputResult.outcome -eq 'Accepted' -and $e.message.InputResult.state.keyboard.synchronized } $mark
    $opened = Text-Reply @{ cmd = 'text-open'; window_id = $targetWindow }
    $script:generation = $opened.generation
    # Open establishes ownership; metadata needs a granted native read session.
    return Snapshot-Text
}
function Close-Text([switch]$AlreadyRetired) {
    $closed = Reply @{ cmd = 'text-close'; generation = $script:generation } 'TextResult'
    if ($AlreadyRetired -and $closed.outcome.Err.kind -eq 'StaleContext') {
        $null = Wait-Text 'client' { param($e) $e.message.TextState.generation -eq $script:generation -and $e.message.TextState.cleanup -eq 'Complete' }
        return
    }
    if ($closed.cleanup -ne 'Complete') { throw 'Native text cleanup was not confirmed.' }
}
function Snapshot-Text {
    $reply = Text-Reply @{ cmd = 'text-snapshot'; generation = $script:generation }
    $script:context = $reply.outcome.Ok.context
    return $script:context
}
function Apply([hashtable]$Operation, [bool]$Accepted = $true) {
    return Text-Reply @{ cmd = 'text-apply'; generation = $script:generation; operation = $Operation } $Accepted
}
function Begin-Text {
    $context = Snapshot-Text
    $script:composition++
    $null = Apply @{ kind = 'begin'; context = $context.epoch; composition = $script:composition }
}
function Update-Text([string]$Text, [int]$Serial = 1) {
    $units = Units $Text
    $null = Apply @{ kind = 'update'; composition = $script:composition; serial = $Serial; preedit = @{ text = $units; cursor = $units.Count; attributes = @(0) * $units.Count } }
}
function Seed([string]$Target, [string]$Text, [int[]]$Selection) {
    $null = Fixture @{ command = 'seed'; target = $Target; text = $Text; selection = $Selection }
}

try {
    $identity = Join-Path $EvidenceDirectory 'identities'
    & (Join-Path $BinaryDirectory 'anyremote-debug-client.exe') identities --directory $identity
    if ($LASTEXITCODE -ne 0) { throw 'Identity generation failed.' }
    $fixture = Start-TextProcess 'fixture' 'anyremote-windows-host.exe' @('--text-fixture')
    $fixtureReady = Wait-Text 'fixture' { param($e) $e.event -eq 'text_fixture_ready' }
    $hostProcess = Start-TextProcess 'host' 'anyremote-windows-host.exe' @('--listen', '127.0.0.1:0', '--identity', (Join-Path $identity 'server.json'), '--window', [string]$fixtureReady.hwnd, '--text-service', $TipDll, '--software')
    $hostReady = Wait-Text 'host' { param($e) $e.event -eq 'ready' }
    $client = Start-TextProcess 'client' 'anyremote-debug-client.exe' @('--connect', $hostReady.listen, '--identity', (Join-Path $identity 'client.json'), '--software', '--no-activate', '--stdio')
    $null = Wait-Text 'client' { param($e) $e.event -eq 'connected' }
    $windows = (Reply @{ cmd = 'list' } 'Windows').windows
    if ($windows.Count -ne 1) { throw 'Only the explicitly authorized text fixture should be listed.' }
    $targetWindow = $windows[0].window_id
    $attached = Reply @{ cmd = 'attach'; window_id = $targetWindow } 'Attached'
    $null = Wait-Text 'client' { param($e) $e.event -eq 'frame' -and $e.presented }

    Seed 'rich' 'prefix|suffix' @(7, 7)
    $context = Open-Text
    if (-not $context.supported -or $context.hwnd -ne $fixtureReady.rich_hwnd) { throw 'RichEdit did not expose its real editable TSF context.' }
    Begin-Text
    Update-Text '拼音'
    $native = Assert-Native 'rich' 'prefix|拼音suffix' 1
    $result.actual_dpi = $native.dpi
    if ($native.composition_transitions -lt 1 -or $native.tsf_edit_events -lt 1) { throw 'Independent TSF observer did not observe the composition.' }
    $unicode = '中文😀é'
    $null = Apply @{ kind = 'commit'; composition = $script:composition; serial = 2; text = (Units $unicode) }
    $null = Assert-Native 'rich' ('prefix|' + $unicode + 'suffix') 0
    $checks.Add('RichEdit native composition, exact UTF-16 Chinese/emoji/combining commit, and independently observed TSF terminal state')
    Close-Text

    Seed 'rich' 'left|right' @(5, 5)
    $null = Open-Text
    Begin-Text
    Update-Text 'cancel'
    $null = Assert-Native 'rich' 'left|cancelright' 1
    $null = Apply @{ kind = 'cancel'; composition = $script:composition; serial = 2 }
    $null = Assert-Native 'rich' 'left|right' 0
    $checks.Add('Cancel removes only owned preedit and preserves surrounding text')
    Begin-Text
    Update-Text 'ordered'
    $null = Apply @{ kind = 'update'; composition = $script:composition; serial = 1; preedit = @{ text = @(88); cursor = 1; attributes = @(0) } } $false
    $null = Assert-Native 'rich' 'left|orderedright' 1
    $null = Apply @{ kind = 'commit'; composition = $script:composition; serial = 3; text = @(88) } $false
    $null = Assert-Native 'rich' 'left|orderedright' 1
    $null = Apply @{ kind = 'cancel'; composition = $script:composition; serial = 2 }
    $null = Assert-Native 'rich' 'left|right' 0
    $checks.Add('Duplicate and gap operations reject without mutating the native document')
    Close-Text

    Seed 'rich' 'selected' @(0, 8)
    $context = Open-Text
    $script:composition++
    $null = Apply @{ kind = 'begin'; context = $context.epoch; composition = $script:composition } $false
    $native = Assert-Native 'rich' 'selected' 0
    if (($native.rich.selection -join ',') -ne '0,8') { throw 'Rejected composition changed the application selection.' }
    $checks.Add('Nonempty selection refuses native composition and preserves original selection/text')
    $script:composition++
    $null = Apply @{ kind = 'insert'; context = $context.epoch; transaction = $script:composition; text = (Units '替换😀') }
    $null = Assert-Native 'rich' '替换😀' 0
    $checks.Add('Explicit one-shot insertion replaces a selection only after an intentional commit request')
    Close-Text

    Seed 'edit' 'plain|' @(6, 6)
    $context = Open-Text 'edit'
    if ($context.supported) { throw 'Plain EDIT unexpectedly advertises native composition; acceptance expectation needs review.' }
    $script:composition++
    $null = Apply @{ kind = 'begin'; context = $context.epoch; composition = $script:composition } $false
    $null = Assert-Native 'edit' 'plain|' 0
    $script:composition++
    $null = Apply @{ kind = 'insert'; context = $context.epoch; transaction = $script:composition; text = (Units '中文😀') }
    $null = Assert-Native 'edit' 'plain|中文😀' 0
    $null = Apply @{ kind = 'insert'; context = $context.epoch; transaction = $script:composition; text = (Units '中文😀') } $false
    $null = Assert-Native 'edit' 'plain|中文😀' 0
    $checks.Add('Plain EDIT reports unsupported composition, accepts one explicit Unicode insertion, and rejects replay')
    Close-Text

    foreach ($protected in @('read_only', 'password')) {
        Seed 'edit' 'protected' @(9, 9)
        $null = Fixture @{ command = $protected; target = 'edit'; enabled = $true }
        $context = Open-Text 'edit'
        if ($context.supported -or ($protected -eq 'read_only' -and -not $context.read_only) -or ($protected -eq 'password' -and -not $context.sensitive)) { throw 'Protected control capability was incorrect.' }
        if ($protected -eq 'password' -and ($null -ne $context.surrounding -or $null -ne $context.selection -or $null -ne $context.caret)) { throw 'Protected context leaked text/selection/caret metadata.' }
        if ($protected -eq 'password') {
            $pushed = Wait-Text 'client' { param($e) $e.message.TextContext.generation -eq $script:generation -and $e.message.TextContext.context.sensitive }
            $privateContext = $pushed.message.TextContext.context
            if ($null -ne $privateContext.surrounding -or $null -ne $privateContext.selection -or $null -ne $privateContext.caret) { throw 'Protected context push leaked text/selection/caret metadata.' }
        }
        $script:composition++
        $null = Apply @{ kind = 'insert'; context = $context.epoch; transaction = $script:composition; text = @(88) } $false
        $null = Assert-Native 'edit' 'protected' 0
        Close-Text
        $null = Fixture @{ command = $protected; target = 'edit'; enabled = $false }
    }
    $checks.Add('Read-only and password contexts reject insertion; protected text/selection/caret are redacted')

    Seed 'rich' 'focus|' @(6, 6)
    $context = Open-Text
    $oldContext = $context.epoch
    $oldGeneration = $script:generation
    Begin-Text
    Update-Text 'temporary'
    $null = Assert-Native 'rich' 'focus|temporary' 1
    $focusMark = $script:events.Count
    $null = Fixture @{ command = 'focus'; target = 'button' }
    $snapshot = Reply @{ cmd = 'text-snapshot'; generation = $script:generation } 'TextResult'
    $failure = if ($snapshot.outcome.Err) { $snapshot.outcome.Err } else { $snapshot.outcome.Ok.failure }
    if ($failure -and $failure.kind -notin @('StaleContext', 'FocusLost', 'Cancelled')) { throw ('Unexpected focus cleanup failure: ' + ($snapshot | ConvertTo-Json -Depth 20 -Compress)) }
    # RichEdit may terminate and retain its composition before the bridge can
    # cancel it. A native app_ended terminal transfers ownership back to the app;
    # cleanup must not subsequently delete that committed application text.
    $terminal = $snapshot.outcome.Ok.context.terminal
    if ($terminal.composition -ne $script:composition) { $terminal = $null }
    if ($null -eq $terminal) {
        for ($index = $focusMark; $index -lt $script:events.Count; $index++) {
            $entry = $script:events[$index]
            $contextEvent = $entry.Value.message.TextContext
            if ($entry.Name -eq 'client' -and $contextEvent.generation -eq $oldGeneration -and $contextEvent.context.terminal.composition -eq $script:composition) {
                $terminal = $contextEvent.context.terminal
            }
        }
    }
    if ($null -eq $terminal -and $failure) {
        $ended = Wait-Text 'client' { param($e)
            ($e.message.TextContext.generation -eq $oldGeneration -and $e.message.TextContext.context.terminal.composition -eq $script:composition) -or
            ($e.message.TextState.generation -eq $oldGeneration -and $e.message.TextState.cleanup -eq 'Complete')
        } $focusMark
        $terminal = $ended.message.TextContext.context.terminal
    }
    $focusText = if ($terminal.reason -eq 'app_ended') { 'focus|temporary' } else { 'focus|' }
    $null = Assert-Native 'rich' $focusText 0
    Close-Text -AlreadyRetired
    $null = Open-Text
    $script:composition++
    $null = Text-Reply @{ cmd = 'text-apply'; generation = $oldGeneration; operation = @{ kind = 'begin'; context = $oldContext; composition = $script:composition } } $false
    $null = Assert-Native 'rich' $focusText 0
    $checks.Add('Native focus change ends composition; app-ended text is preserved and the old context/generation cannot mutate the returned editor')
    Close-Text

    Seed 'rich' 'original|' @(9, 9)
    $null = Open-Text
    Begin-Text
    Update-Text 'temporary'
    Seed 'rich' 'application replacement' @(23, 23)
    Close-Text
    $null = Assert-Native 'rich' 'application replacement' 0
    $checks.Add('Native application replacement is preserved during owner cleanup')

    Seed 'rich' 'geometry|' @(9, 9)
    $null = Open-Text
    Begin-Text
    Update-Text '移动'
    $null = Assert-Native 'rich' 'geometry|移动' 1
    $oldGeneration = $script:generation
    $mark = $script:events.Count
    $before = Fixture @{ command = 'state' }
    $null = Fixture @{ command = 'move'; origin = @(180, 160) }
    $null = Snapshot-Text
    $null = Wait-Text 'client' { param($e)
        $e.message.TextContext.generation -eq $oldGeneration -and
        $e.message.TextContext.context.composition -eq $script:composition -and
        $null -ne $e.message.TextContext.context.caret -and
        $e.message.TextContext.geometry.window[0] -eq 180 -and
        $e.message.TextContext.geometry.window[1] -eq 160
    } $mark
    $null = Assert-Native 'rich' 'geometry|移动' 1
    $checks.Add('Pure native window translation preserves the text generation and live preedit while publishing a fresh bound caret')
    $null = Fixture @{ command = 'resize'; size = @(800, 600) }
    $null = Wait-Text 'client' { param($e) $e.message.TextState.generation -eq $oldGeneration -and $e.message.TextState.cleanup -eq 'Complete' } $mark
    $null = Assert-Native 'rich' 'geometry|' 0
    $null = Open-Text
    $null = Text-Reply @{ cmd = 'text-snapshot'; generation = $oldGeneration } $false
    $null = Assert-Native 'rich' 'geometry|' 0
    Begin-Text
    Update-Text '移动'
    $mark = $script:events.Count
    $null = Snapshot-Text
    $resizedState = Assert-Native 'rich' 'geometry|移动' 1
    $geometry = Wait-Text 'client' { param($e) $e.message.TextContext.generation -eq $script:generation -and $null -ne $e.message.TextContext.context.caret -and $e.message.TextContext.geometry.dpi -eq $resizedState.dpi } $mark
    $caret = $geometry.message.TextContext.context.caret
    if ($caret[0] -lt $resizedState.rich.rect[0] -or $caret[1] -lt $resizedState.rich.rect[1] -or $caret[2] -gt $resizedState.rich.rect[2] -or $caret[3] -gt $resizedState.rich.rect[3]) { throw 'Bound physical TSF caret is outside the actual editor.' }
    if (($before.rich.rect -join ',') -eq ($resizedState.rich.rect -join ',')) { throw 'Fixture geometry did not change.' }
    $null = Apply @{ kind = 'cancel'; composition = $script:composition; serial = 2 }
    Close-Text
    $checks.Add('Layout invalidation cleans preedit and rejects the old generation; fresh reset/open restores composition and bound physical caret at measured VM DPI')

    Seed 'rich' 'disconnect|' @(11, 11)
    $null = Open-Text
    $keyBaseline = Fixture @{ command = 'state' }
    $keyMark = $script:events.Count
    $held = Reply @{ cmd = 'key'; message = 256; virtual_key = 134; lparam = 1 } 'InputResult'
    if ($held.state.keyboard.pressed.Count -ne 1) { throw 'Disconnect setup did not own F23.' }
    $null = Wait-Text 'fixture' { param($e) $e.event -eq 'text_fixture_state' -and $e.state.f23.held -and $e.state.f23.down -eq ($keyBaseline.f23.down + 1) } $keyMark
    Begin-Text
    Update-Text 'temporary'
    $null = Assert-Native 'rich' 'disconnect|temporary' 1
    $mark = $script:events.Count
    $null = Send-Client @{ cmd = 'disconnect' }
    $null = Wait-Text 'client' { param($e) $e.event -eq 'disconnected' } $mark
    $null = Wait-Text 'fixture' { param($e) $e.event -eq 'text_fixture_state' -and -not $e.state.f23.held -and $e.state.f23.up -eq ($keyBaseline.f23.up + 1) } $mark
    $null = Wait-Text 'fixture' { param($e) $e.event -eq 'text_fixture_state' -and $e.state.rich.text -ceq 'disconnect|' -and $e.state.tsf.compositions -eq 0 } $mark
    $null = Assert-Native 'rich' 'disconnect|' 0
    $null = Send-Client @{ cmd = 'reconnect' }
    $null = Wait-Text 'client' { param($e) $e.event -eq 'connected' } $mark
    $null = Wait-Text 'client' { param($e) $null -ne $e.message.Attached } $mark
    $null = Assert-Native 'rich' 'disconnect|' 0
    $checks.Add('Disconnect releases a real held F23 and cleans native preedit; reconnect preserves the same application document')

    $null = Open-Text
    Begin-Text
    Update-Text 'crash cleanup'
    $null = Assert-Native 'rich' 'disconnect|crash cleanup' 1
    $mark = $script:events.Count
    $result.intentional_kill_pid = $client.Process.Id
    $client.Process.Kill($true)
    $null = $client.Process.WaitForExit(5000)
    # A terminated process cannot send a QUIC close. Allow the configured 30s
    # peer idle deadline first, then independently bound native cleanup.
    $null = Wait-Text 'host' { param($e) $e.event -eq 'disconnected' } $mark 40
    $null = Wait-Text 'fixture' { param($e) $e.event -eq 'text_fixture_state' -and $e.state.rich.text -ceq 'disconnect|' -and $e.state.tsf.compositions -eq 0 } $mark
    $null = Assert-Native 'rich' 'disconnect|' 0
    $checks.Add('Abrupt termination of the exact test client also cleans native preedit without replacing application text')
    $result.passed = $true
} catch {
    $result.error = $_.ToString() + "`n" + $_.ScriptStackTrace
    if ($null -ne $fixture -and -not $fixture.Process.HasExited) {
        try { $result.failure_native_state = Fixture @{ command = 'state' } }
        catch { $result.failure_native_state_error = $_.ToString() }
    }
} finally {
    $result.cleanup_started_qpc = [Diagnostics.Stopwatch]::GetTimestamp()
    # Retire the controller/host before destroying the independently observed document.
    for ($index = $children.Count - 1; $index -ge 0; $index--) {
        $child = $children[$index]
        try {
            if (-not $child.Process.HasExited) {
                if ($child -eq $fixture) { $child.Send('{"id":999999,"command":"close"}') }
                elseif ($child -eq $hostProcess) { $child.Send('quit') }
                else { $child.Send('{"id":999999,"cmd":"quit"}') }
                $null = $child.Process.WaitForExit(10000)
            }
            $result.children += @{ pid = $child.Process.Id; exited = $child.Process.HasExited; exit_code = $(if ($child.Process.HasExited) { $child.Process.ExitCode } else { $null }) }
            if (-not $child.Process.HasExited -or ($child.Process.ExitCode -ne 0 -and $child.Process.Id -ne $result.intentional_kill_pid)) {
                $result.passed = $false
                $result.error += "`nTest-owned process did not exit cleanly: $($child.Process.Id)"
            }
        } finally { $child.Dispose() }
    }
    $line = $null
    while ([RemoteTextProcess]::Lines.TryTake([ref]$line)) { Observe-Line $line }
    $script:events | ForEach-Object { $_ | ConvertTo-Json -Depth 30 -Compress } |
        Set-Content -LiteralPath (Join-Path $EvidenceDirectory 'observed.jsonl') -Encoding utf8
    $result | ConvertTo-Json -Depth 20 | Set-Content -LiteralPath (Join-Path $EvidenceDirectory 'result.json') -Encoding utf8
}
$result | ConvertTo-Json -Depth 20
if (-not $result.passed) { exit 1 }
