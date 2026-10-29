#requires -Version 7.0
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$BinaryDirectory,
    [Parameter(Mandatory)][string]$Endpoint,
    [Parameter(Mandatory)][string]$IdentityFile,
    [Parameter(Mandatory)][string]$EvidenceDirectory,
    [string]$LauncherId = 'fixture',
    [switch]$AppFixture,
    [switch]$Desktop,
    [switch]$LocalFixtureEvidence,
    [switch]$ReturnLocal,
    [switch]$RetainAppOnReturn
)

$ErrorActionPreference = 'Stop'
$BinaryDirectory = [IO.Path]::GetFullPath($BinaryDirectory)
$IdentityFile = [IO.Path]::GetFullPath($IdentityFile)
$EvidenceDirectory = [IO.Path]::GetFullPath($EvidenceDirectory)
$executable = Join-Path $BinaryDirectory 'anyremote-debug-client.exe'
if (-not (Test-Path -LiteralPath $executable -PathType Leaf)) { throw 'Missing anyremote-debug-client.exe.' }
if (-not (Test-Path -LiteralPath $IdentityFile -PathType Leaf)) { throw 'IdentityFile must exist.' }
if ([string]::IsNullOrWhiteSpace($LauncherId)) { throw 'LauncherId is required.' }
if ($Desktop -and -not $AppFixture) { throw '-Desktop requires the dedicated -AppFixture, never an arbitrary APP.' }
if ($RetainAppOnReturn -and (-not $ReturnLocal -or -not $Desktop)) { throw '-RetainAppOnReturn requires -ReturnLocal -Desktop.' }
if ($LocalFixtureEvidence -and (-not $AppFixture -or -not $Desktop -or $env:COMPUTERNAME -cne 'ANYREMOTE-LAB' -or
    -not [Net.IPAddress]::IsLoopback([Net.IPEndPoint]::Parse($Endpoint).Address))) {
    throw '-LocalFixtureEvidence requires the dedicated desktop APP fixture on the ANYREMOTE-LAB loopback endpoint.'
}
if (Test-Path -LiteralPath $EvidenceDirectory) { throw 'EvidenceDirectory must be new.' }
$null = New-Item -ItemType Directory -Path $EvidenceDirectory

# The helper owns only the debug client it creates. Pipes are drained concurrently
# with bounded line, queue and total-log sizes; stdout and stderr stay distinguishable.
# No window automation, remote process termination or password handling is used.
if (-not ('RemoteAppsProcess' -as [type])) {
    Add-Type -TypeDefinition @'
using System;
using System.Collections.Concurrent;
using System.Collections.Generic;
using System.Diagnostics;
using System.IO;
using System.Text;
using System.Threading;
using System.Threading.Tasks;
public sealed class RemoteAppsProcess : IDisposable {
    public sealed class Line { public string Stream; public string Text; public long Timestamp; }
    public readonly BlockingCollection<Line> Lines = new BlockingCollection<Line>(2048);
    public readonly Process Process;
    readonly StreamWriter log;
    readonly Task output;
    readonly Task errors;
    readonly object gate = new object();
    long loggedBytes;
    volatile string failure;
    bool disposed;
    public string Failure { get { return failure; } }
    public RemoteAppsProcess(string executable, string[] arguments, string logfile) {
        log = new StreamWriter(new FileStream(logfile, FileMode.CreateNew, FileAccess.Write, FileShare.Read), new UTF8Encoding(false)) { AutoFlush = true };
        var start = new ProcessStartInfo(executable) {
            UseShellExecute = false, CreateNoWindow = true,
            RedirectStandardInput = true, RedirectStandardOutput = true, RedirectStandardError = true,
            StandardInputEncoding = new UTF8Encoding(false), StandardOutputEncoding = new UTF8Encoding(false, true), StandardErrorEncoding = new UTF8Encoding(false, true)
        };
        foreach (var argument in arguments) start.ArgumentList.Add(argument);
        Process = new Process { StartInfo = start };
        try { Process.Start(); }
        catch { log.Dispose(); Process.Dispose(); throw; }
        output = Drain(Process.StandardOutput, "stdout");
        errors = Drain(Process.StandardError, "stderr");
    }
    async Task Drain(StreamReader reader, string stream) {
        try {
            var buffer = new char[2048];
            var line = new StringBuilder();
            while (true) {
                int count = await reader.ReadAsync(buffer, 0, buffer.Length).ConfigureAwait(false);
                if (count == 0) { if (line.Length != 0) Publish(stream, line.ToString()); return; }
                for (int i = 0; i < count; ++i) {
                    if (buffer[i] == '\n') { Publish(stream, line.ToString().TrimEnd('\r')); line.Clear(); }
                    else {
                        line.Append(buffer[i]);
                        if (line.Length > 65536) throw new IOException("Client log line exceeds 65536 characters");
                    }
                }
            }
        } catch (Exception error) { failure = stream + ": " + error.Message; }
    }
    void Publish(string stream, string text) {
        lock (gate) {
            loggedBytes += Encoding.UTF8.GetByteCount(text) + 32;
            if (loggedBytes > 64L * 1024 * 1024) throw new IOException("Client evidence exceeds 64 MiB");
            // Each disk line is a wrapper, so stderr cannot corrupt stdout JSONL.
            log.WriteLine(System.Text.Json.JsonSerializer.Serialize(new { stream, text, qpc = Stopwatch.GetTimestamp() }));
        }
        if (!Lines.TryAdd(new Line { Stream = stream, Text = text, Timestamp = Stopwatch.GetTimestamp() }))
            throw new IOException("Client log queue overflow");
    }
    public void Send(string line) {
        if (line.Length > 65536) throw new IOException("Command exceeds line bound");
        if (Process.HasExited) throw new IOException("Owned debug client has exited");
        Process.StandardInput.WriteLine(line); Process.StandardInput.Flush();
    }
    public bool WaitExited(int milliseconds) { return Process.WaitForExit(milliseconds); }
    public void Dispose() {
        if (disposed) return;
        disposed = true;
        if (!Process.HasExited) {
            // Only the retained test-created debug client is terminated on failed
            // test cleanup. Never terminate host, its APPs or another process tree.
            Process.Kill(false);
            if (!Process.WaitForExit(5000)) throw new IOException("Owned debug client did not exit within cleanup deadline");
        }
        if (!Task.WhenAll(output, errors).Wait(2000)) throw new IOException("Owned debug client pipes did not close within deadline");
        lock (gate) log.Dispose();
        Process.Dispose(); Lines.Dispose();
    }
}
public sealed class RemoteFixtureReceipts : IDisposable {
    readonly StreamReader reader;
    readonly FileSystemWatcher watcher;
    readonly AutoResetEvent changed = new AutoResetEvent(false);
    readonly Queue<string> lines = new Queue<string>();
    string pending = "";
    long consumed;
    Exception failure;
    public RemoteFixtureReceipts(string path) {
        watcher = new FileSystemWatcher(Path.GetDirectoryName(path), Path.GetFileName(path));
        watcher.NotifyFilter = NotifyFilters.LastWrite | NotifyFilters.Size;
        watcher.Changed += (_, e) => Signal();
        watcher.Error += (_, e) => { failure = e.GetException(); Signal(); };
        watcher.EnableRaisingEvents = true;
        reader = new StreamReader(new FileStream(path, FileMode.Open, FileAccess.Read, FileShare.ReadWrite | FileShare.Delete), new UTF8Encoding(false, true));
    }
    void Signal() { try { changed.Set(); } catch (ObjectDisposedException) {} }
    void Pump() {
        if (failure != null) throw new IOException("Fixture evidence watcher failed", failure);
        string added = reader.ReadToEnd();
        consumed += added.Length;
        if (consumed > 32L * 1024 * 1024) throw new IOException("Fixture evidence exceeds 32 MiB");
        pending += added;
        int end;
        while ((end = pending.IndexOf('\n')) >= 0) {
            if (end > 65536 || lines.Count >= 32768) throw new IOException("Fixture receipt bound exceeded");
            lines.Enqueue(pending.Substring(0, end).TrimEnd('\r'));
            pending = pending.Substring(end + 1);
        }
        if (pending.Length > 65536) throw new IOException("Fixture receipt line exceeds bound");
    }
    public string Read(int milliseconds) {
        Pump();
        if (lines.Count == 0 && milliseconds > 0) { changed.WaitOne(milliseconds); Pump(); }
        return lines.Count == 0 ? null : lines.Dequeue();
    }
    public void Dispose() { watcher.EnableRaisingEvents = false; watcher.Dispose(); reader.Dispose(); changed.Dispose(); }
}
'@
}

$script:client = $null
$script:request = 0
$script:observed = [Collections.Generic.List[object]]::new()
$checks = [Collections.Generic.List[string]]::new()
$videoSamples = [Collections.Generic.List[object]]::new()
$script:ownedApp = $null
$script:ownedAppExited = $false
$script:connected = $false
$script:returnRequested = $false
$script:lastPresentation = $null
$script:fixtureReceipts = $null
$script:fixtureProcess = $null
$script:fixtureObserved = [Collections.Generic.List[object]]::new()
$result = [ordered]@{
    passed = $false; endpoint = $Endpoint; launcher_id = $LauncherId; checks = $checks
    app_fixture = [bool]$AppFixture
    app = $null; windows = @(); client_pid = $null; return_local_requested = [bool]$ReturnLocal
    return_local_attempted = $false; post_return_launch_outcome = 'not_attempted'
    retain_app_on_return = [bool]$RetainAppOnReturn; retained_app = $null; desktop_return = $null
    video_samples = $videoSamples; return_denial_source = $null
    error = $null; error_stack = $null; cleanup_error = $null; remote_app_cleanup = 'not_started'
}

function Read-Client([int]$WaitMilliseconds) {
    if ($script:client.Failure) { throw $script:client.Failure }
    $line = $null
    if (-not $script:client.Lines.TryTake([ref]$line, $WaitMilliseconds)) {
        if ($script:client.Failure) { throw $script:client.Failure }
        if ($script:client.Process.HasExited) { throw "Debug client exited with code $($script:client.Process.ExitCode)." }
        return
    }
    if ($script:observed.Count -ge 32768) { throw 'Parsed client event capacity exceeded.' }
    if ($line.Stream -eq 'stdout') {
        try { $value = $line.Text | ConvertFrom-Json -AsHashtable -Depth 64 }
        catch { throw "Debug client stdout was not JSON: $($line.Text)" }
    } else { $value = @{ event = 'stderr'; text = $line.Text } }
    $script:observed.Add(@{ Value = $value; Stream = $line.Stream; Timestamp = $line.Timestamp })
    if ($value.event -eq 'connected') { $script:connected = $true }
    if ($value.event -eq 'disconnected') { $script:connected = $false }
}

function Wait-Client([scriptblock]$Predicate, [int]$After = 0, [int]$TimeoutSeconds = 20) {
    $deadline = [Diagnostics.Stopwatch]::GetTimestamp() + [long]($TimeoutSeconds * [Diagnostics.Stopwatch]::Frequency)
    $index = $After
    while ($true) {
        while ($index -lt $script:observed.Count) {
            $entry = $script:observed[$index++]
            if ($entry.Stream -eq 'stdout' -and (& $Predicate $entry.Value)) { return $entry.Value }
        }
        $remaining = [int][Math]::Ceiling(($deadline - [Diagnostics.Stopwatch]::GetTimestamp()) * 1000.0 / [Diagnostics.Stopwatch]::Frequency)
        if ($remaining -le 0) { throw "Timed out waiting for client event: $Predicate" }
        # This is a blocking output wait, not a timed request/retry loop. A short
        # cap lets pipe failures or process exit interrupt an otherwise silent wait.
        Read-Client ([Math]::Min($remaining, 1000))
    }
}

function Send-Client([hashtable]$Command) {
    $script:request++
    $Command.id = $script:request
    $script:client.Send(($Command | ConvertTo-Json -Depth 20 -Compress))
    return $script:request
}

function Reply([hashtable]$Command, [string]$Variant) {
    $id = Send-Client $Command
    $reply = Wait-Client { param($event) $event.id -eq $id -and $event.event -in @('reply', 'error', 'input_ignored') }
    if ($reply.event -ne 'reply' -or -not $reply.message.ContainsKey($Variant)) {
        throw ('Unexpected terminal reply: ' + ($reply | ConvertTo-Json -Depth 30 -Compress))
    }
    $value = $reply.message[$Variant]
    if ($Variant -eq 'InputResult' -and ($value.outcome -ne 'Accepted' -or $null -eq $value.state)) {
        throw ('Input request was not accepted: ' + ($value | ConvertTo-Json -Depth 30 -Compress))
    }
    return $value
}

function Check([string]$Description) {
    $checks.Add($Description)
    Write-Output $Description
}

function Open-FixtureReceipts {
    $process = Get-Process -Id $script:ownedApp.process_id -ErrorAction Stop
    $null = $process.Handle # Retain the actual process, not only its reusable PID.
    $expected = [IO.Path]::GetFullPath((Join-Path $BinaryDirectory 'anyremote-windows-host.exe'))
    if ($process.Path -ine $expected -or $process.HasExited) { throw 'Local fixture executable identity differs.' }
    $started = $process.StartTime.ToUniversalTime()
    $directories = @(Get-ChildItem -LiteralPath ([IO.Path]::GetTempPath()) -Directory -Filter "anyremote-app-fixture-$($process.Id)-*" | Where-Object {
        $_.Name -match '^anyremote-app-fixture-\d+-(\d+)$' -and
        [DateTimeOffset]::FromUnixTimeMilliseconds([long]([decimal]$Matches[1] / 1000000)).UtcDateTime -ge $started.AddMilliseconds(-1) -and
        [DateTimeOffset]::FromUnixTimeMilliseconds([long]([decimal]$Matches[1] / 1000000)).UtcDateTime -le $started.AddSeconds(10)
    })
    if ($directories.Count -ne 1 -or ($directories[0].Attributes -band [IO.FileAttributes]::ReparsePoint)) { throw 'Current fixture evidence directory is missing or ambiguous.' }
    $log = Get-Item -LiteralPath (Join-Path $directories[0].FullName 'host.stderr.log')
    if ($log.Attributes -band [IO.FileAttributes]::ReparsePoint) { throw 'Fixture log must not be a reparse point.' }
    $script:fixtureProcess = $process
    $script:fixtureReceipts = [RemoteFixtureReceipts]::new($log.FullName)
    $result.local_fixture = @{ process_id=$process.Id; created_100ns=$started.ToFileTimeUtc(); image=$expected; log=$log.FullName; session_id=$process.SessionId; receipts=@() }
}

function Read-Fixture([int]$WaitMilliseconds) {
    if ($script:fixtureProcess.HasExited) { throw 'Owned fixture exited while waiting for native receipt.' }
    $line = $script:fixtureReceipts.Read($WaitMilliseconds)
    if ($null -eq $line) { return $false }
    if ($script:fixtureObserved.Count -ge 32768) { throw 'Native fixture receipt capacity exceeded.' }
    $value = $line | ConvertFrom-Json -AsHashtable -Depth 32
    if ($value.event -eq 'fixture_family' -and $value.action -eq 'error') { throw "Fixture action failed: $($value.message)" }
    $script:fixtureObserved.Add($value)
    return $true
}

function Fixture-Mark {
    while (Read-Fixture 0) {}
    return $script:fixtureObserved.Count
}

function Wait-Fixture([scriptblock]$Predicate, [int]$After = 0) {
    $deadline = [Diagnostics.Stopwatch]::GetTimestamp() + 10 * [Diagnostics.Stopwatch]::Frequency
    $index = $After
    while ($true) {
        while ($index -lt $script:fixtureObserved.Count) {
            $value = $script:fixtureObserved[$index++]
            if (& $Predicate $value) {
                $result.local_fixture.receipts += $value
                return $value
            }
        }
        $remaining = [int][Math]::Ceiling(($deadline - [Diagnostics.Stopwatch]::GetTimestamp()) * 1000.0 / [Diagnostics.Stopwatch]::Frequency)
        if ($remaining -le 0) { throw "Timed out waiting for native fixture receipt: $Predicate" }
        $null = Read-Fixture ([Math]::Min($remaining, 1000))
    }
}

function Release-LocalShift {
    # Switching releases remote ownership, but the local sender must still see
    # the real physical UP. Until then it blocks fresh keys to prevent accidental
    # shortcuts. This old UP must not be forwarded into the replacement view.
    $id = Send-Client @{ cmd = 'key'; message = 257; virtual_key = 160; lparam = 3223977985 }
    $event = Wait-Client { param($value) $value.id -eq $id -and $value.event -in @('reply', 'error', 'input_ignored') }
    if ($event.event -ne 'input_ignored') { throw 'Old Shift UP was not consumed locally after the view switch.' }
}

function Read-Pixels([string]$Command, [object[]]$Points) {
    $id = Send-Client @{ cmd = $Command; points = $Points }
    $sample = Wait-Client { param($event) $event.id -eq $id -and $event.event -in @('sample', 'error') }
    if ($sample.event -ne 'sample') { throw ('Pixel sample failed: ' + ($sample | ConvertTo-Json -Depth 30 -Compress)) }
    return $sample
}

function Source-Capture($Header, [ulong]$WindowId) {
    $surface = @($Header.mapping.Window.surfaces | Where-Object window_id -EQ $WindowId)
    if ($surface.Count -ne 1 -or $surface[0].capture_timestamp_100ns -le 0) {
        throw 'Frame has no source-window capture timestamp.'
    }
    return [long]$surface[0].capture_timestamp_100ns
}

function Current-Pixels([ulong]$Attachment, [object[]]$Points) {
    $mark = $script:observed.Count
    $null = Reply @{ cmd = 'keyframe' } 'KeyframeRequested'
    $null = Wait-Client { param($event) $event.event -eq 'frame' -and $event.presented -and $event.attachment -eq $Attachment } $mark 10
    return Read-Pixels 'sample' $Points
}

function Focus-Fixture([ulong]$Attachment, [ulong]$WindowId, [object[]]$Points) {
    $activation = Reply @{ cmd = 'focus' } 'Activation'
    if ($activation.attachment -ne $Attachment -or $activation.window.window_id -ne $WindowId) { throw 'Focus selected another fixture attachment.' }
    if ($activation.outcome -eq 'NotForeground') {
        # Only the explicitly selected fixture receives this real activation
        # click, on its inert black/white panel, never an arbitrary launcher.
        $deadline = [DateTime]::UtcNow.AddSeconds(10)
        do {
            $sample = Current-Pixels $Attachment $Points
            $surface = @($sample.header.mapping.Window.surfaces | Where-Object window_id -EQ $WindowId)
            $fresh = $surface.Count -eq 1 -and $surface[0].enabled -and
                $surface[0].geometry.input_revision -ge $activation.window.geometry.input_revision
            if ($fresh) { break }
        } while ([DateTime]::UtcNow -lt $deadline)
        if (-not $fresh) { throw 'Fixture activation did not receive fresh presented input geometry.' }
        $null = Reply @{ cmd = 'begin-click'; point = $Points[0]; button = 'left' } 'InputResult'
        $up = Reply @{ cmd = 'button'; point = $Points[0]; button = 'left'; down = $false } 'InputResult'
        if ($up.attachment -ne $Attachment -or $up.state.buttons.Count -ne 0) { throw 'Fixture activation click was not released.' }
        $activation = Reply @{ cmd = 'focus' } 'Activation'
    }
    if ($activation.outcome -ne 'Foreground' -or -not $activation.window.foreground) { throw 'Fixture did not become the native foreground window.' }
    $reset = Reply @{ cmd = 'inputreset' } 'InputResult'
    if ($reset.attachment -ne $Attachment -or -not $reset.state.keyboard.synchronized -or $reset.state.keyboard.pressed.Count -ne 0) {
        throw 'Fixture input reset did not establish empty synchronized ownership.'
    }
}

function Assert-FixtureToggle([ulong]$Attachment, [ulong]$WindowId, [object[]]$Points, [bool]$White, [long]$AfterCapture) {
    $down = Reply @{ cmd = 'key'; message = 256; virtual_key = 135; lparam = 1 } 'InputResult'
    $up = Reply @{ cmd = 'key'; message = 257; virtual_key = 135; lparam = 3221225473 } 'InputResult'
    if ($down.attachment -ne $Attachment -or $down.state.keyboard.pressed.Count -ne 1 -or
        $up.attachment -ne $Attachment -or $up.state.keyboard.pressed.Count -ne 0) { throw 'Fixture F24 ownership was not pressed and released.' }
    $deadline = [DateTime]::UtcNow.AddSeconds(10)
    do {
        $decoded = Current-Pixels $Attachment $Points
        $capture = Source-Capture $decoded.header $WindowId
        $pixel = $decoded.points[0].bgra
        $matches = if ($White) { $pixel[0] -gt 235 -and $pixel[1] -gt 235 -and $pixel[2] -gt 235 } else { $pixel[0] -lt 20 -and $pixel[1] -lt 20 -and $pixel[2] -lt 20 }
        if (-not $matches -or $capture -le $AfterCapture) { continue }
        $presented = Read-Pixels 'sample-presented' $Points
        $pixel = $presented.points[0].bgra
        $matches = if ($White) { $pixel[0] -gt 235 -and $pixel[1] -gt 235 -and $pixel[2] -gt 235 } else { $pixel[0] -lt 20 -and $pixel[1] -lt 20 -and $pixel[2] -lt 20 }
        if ($matches -and $presented.source -eq 'presented' -and $presented.header.attachment -eq $Attachment -and
            $presented.header.mapping.Window.window_id -eq $WindowId -and $presented.capture_timestamp_100ns -gt 0 -and
            (Source-Capture $presented.header $WindowId) -gt $AfterCapture) {
            return @{ white = $White; decoded = $decoded; presented = $presented }
        }
    } while ([DateTime]::UtcNow -lt $deadline)
    throw 'Fixture F24 did not produce newly captured and actually presented expected pixels.'
}

function Assert-PresentedWindow($Window, [string]$Stage) {
    $mark = $script:observed.Count
    $attached = Reply @{ cmd = 'attach'; window_id = $Window.window_id } 'Attached'
    $attachment = $attached.attachment.id
    if ($attached.attachment.target.Window.window_id -ne $Window.window_id -or $attached.attachment.target.Window.app_id -ne $script:ownedApp.app_id) {
        throw 'Video attachment selected another APP or window lifetime.'
    }
    $frame = Wait-Client { param($event)
        $event.event -eq 'frame' -and $event.presented -and $event.attachment -eq $attachment -and $event.mapping.Window.window_id -eq $Window.window_id
    } $mark 30
    $surface = @($frame.mapping.Window.surfaces | Where-Object window_id -EQ $Window.window_id)
    if ($surface.Count -ne 1 -or $frame.timing.capture_timestamp_100ns -le 0) { throw 'Presented frame has no matching native capture metadata.' }
    $geometry = $surface[0].geometry
    if ($AppFixture) {
        # Fixture client y=32..110 is reserved black/white; y=220 is its
        # colored panel below the text. A blank black viewer must not pass.
        $x = $geometry.client[0] - $geometry.capture_origin[0] + 100
        $y = $geometry.client[1] - $geometry.capture_origin[1]
        $points = @(@($x, ($y + 75)), @($x, ($y + 220)))
    } else {
        $points = ,@([int]($frame.size[0] / 2), [int]($frame.size[1] / 2))
    }
    foreach ($point in $points) {
        if ($point[0] -lt 0 -or $point[1] -lt 0 -or $point[0] -ge $frame.size[0] -or $point[1] -ge $frame.size[1]) {
            throw 'Source window is too small for its expected presented pixel probe.'
        }
    }
    $decoded = Read-Pixels 'sample' $points
    $presented = Read-Pixels 'sample-presented' $points
    foreach ($sample in @($decoded, $presented)) {
        if ($sample.header.mapping.Window.window_id -ne $Window.window_id -or $sample.header.attachment -ne $attachment -or
            $sample.header.capture_timestamp_100ns -le 0 -or $sample.points.Count -ne $points.Count) {
            throw 'Pixel sample belongs to another attachment or lacks source capture evidence.'
        }
    }
    if ($presented.source -ne 'presented' -or $presented.capture_timestamp_100ns -le 0) { throw 'Viewer WGC did not supply an independently captured presented image.' }
    for ($index = 0; $index -lt $points.Count; $index++) {
        for ($channel = 0; $channel -lt 3; $channel++) {
            if ([Math]::Abs([int]$decoded.points[$index].bgra[$channel] - [int]$presented.points[$index].bgra[$channel]) -gt 20) {
                throw 'Decoded source pixels and the actual viewer pixels differ.'
            }
        }
    }
    if ($AppFixture) {
        foreach ($sample in @($decoded, $presented)) {
            for ($channel = 0; $channel -lt 3; $channel++) {
                if ($sample.points[0].bgra[$channel] -ge 20 -or
                    [Math]::Abs([int]$sample.points[1].bgra[$channel] - @(96, 48, 32)[$channel]) -gt 20) {
                    throw 'Actual fixture black region or colored panel was not captured and presented.'
                }
            }
        }
    }
    $capture = [Math]::Min((Source-Capture $decoded.header $Window.window_id), (Source-Capture $presented.header $Window.window_id))
    if ($null -ne $script:lastPresentation -and
        ($attachment -eq $script:lastPresentation.attachment -or $capture -le $script:lastPresentation.capture_timestamp_100ns)) {
        throw 'Reconnected view reused an attachment or did not advance the source capture timestamp.'
    }
    $evidence = @{ stage = $Stage; window_id = $Window.window_id; native_geometry = $geometry; decoded = $decoded; presented = $presented }
    if ($AppFixture) {
        Focus-Fixture $attachment $Window.window_id $points
        $white = Assert-FixtureToggle $attachment $Window.window_id $points $true $capture
        $whiteCapture = Source-Capture $white.presented.header $Window.window_id
        $black = Assert-FixtureToggle $attachment $Window.window_id $points $false $whiteCapture
        $evidence.fixture_white = $white
        $evidence.fixture_restored_black = $black
        $capture = Source-Capture $black.presented.header $Window.window_id
    }
    $videoSamples.Add($evidence)
    $script:lastPresentation = @{ attachment = $attachment; capture_timestamp_100ns = $capture }
    $detached = Reply @{ cmd = 'detach' } 'Detached'
    if ($detached.attachment -ne $attachment -or $detached.cleanup -ne 'Complete') { throw 'Video detach did not confirm cleanup for the sampled attachment.' }
}

function Wait-DesktopReady([ulong]$Attachment, [ulong]$AfterMapping) {
    $deadline = [DateTime]::UtcNow.AddSeconds(15)
    do {
        $id = Send-Client @{ cmd = 'state' }
        $state = Wait-Client { param($event) $event.event -eq 'state' -and $event.id -eq $id }
        if ($state.attachment.id -eq $Attachment -and $state.synchronized -and -not $state.arming -and
            $state.frame.attachment -eq $Attachment -and $state.frame.mapping_id -gt $AfterMapping) { return $state }
        $mark = $script:observed.Count
        $null = Reply @{ cmd = 'keyframe' } 'KeyframeRequested'
        $null = Wait-Client { param($event) $event.event -eq 'frame' -and $event.presented -and $event.attachment -eq $Attachment } $mark 10
    } while ([DateTime]::UtcNow -lt $deadline)
    throw 'Desktop input did not arm after reset and a newer presented image.'
}

function Tap-DesktopKey([int]$VirtualKey) {
    $down = Reply @{ cmd = 'key'; message = 256; virtual_key = $VirtualKey; lparam = 1 } 'InputResult'
    $up = Reply @{ cmd = 'key'; message = 257; virtual_key = $VirtualKey; lparam = 3221225473 } 'InputResult'
    if ($down.state.keyboard.pressed.Count -ne 1 -or $up.state.keyboard.pressed.Count -ne 0) { throw 'Desktop fixture key ownership did not complete.' }
}

function Click-DesktopPoint([object[]]$Point) {
    $down = Reply @{ cmd = 'button'; point = $Point; button = 'left'; down = $true } 'InputResult'
    $up = Reply @{ cmd = 'button'; point = $Point; button = 'left'; down = $false } 'InputResult'
    if ($down.state.buttons.Count -ne 1 -or $up.state.buttons.Count -ne 0) { throw 'Desktop pointer ownership did not complete.' }
}

function Desktop-RectanglePoint([object[]]$Rectangle, $Display) {
    if ($Rectangle.Count -ne 4 -or $Rectangle[2] -le $Rectangle[0] -or $Rectangle[3] -le $Rectangle[1]) { throw 'Native fixture control has invalid geometry.' }
    $x = [int][Math]::Floor(($Rectangle[0] + $Rectangle[2]) / 2) - [int]$Display.bounds[0]
    $y = [int][Math]::Floor(($Rectangle[1] + $Rectangle[3]) / 2) - [int]$Display.bounds[1]
    $point = @($x, $y)
    if ($point[0] -lt 0 -or $point[1] -lt 0 -or $point[0] -ge ($Display.bounds[2] - $Display.bounds[0]) -or $point[1] -ge ($Display.bounds[3] - $Display.bounds[1])) {
        throw 'Native fixture control is outside the selected monitor.'
    }
    return ,$point
}

function Park-DesktopProbe([ulong]$Attachment, $Display, [object[]]$Points, [object[]]$ClientBounds, [ulong]$Root = 0) {
    # Monitor capture includes the real cursor. Keep its hotspot away from the
    # pixel probe after activation/control clicks, inside this fixture client.
    if ($Points.Count -ne 1 -or $Points[0].Count -ne 2 -or $ClientBounds.Count -ne 4) { throw 'Cursor exclusion requires one fixture pixel probe and native client bounds.' }
    $away = @(([int]$Points[0][0] + 40), [int]$Points[0][1])
    $screenX = [int]$away[0] + [int]$Display.bounds[0]
    $screenY = [int]$away[1] + [int]$Display.bounds[1]
    if ($LocalFixtureEvidence) {
        if ($Root -eq 0) { throw 'Cursor exclusion requires the bound native fixture window.' }
        $mark = Fixture-Mark
        $lastMove = $script:fixtureObserved | Where-Object { $_.event -eq 'fixture_input' -and $_.hwnd -eq $Root -and $_.message -eq 512 } | Select-Object -Last 1
        # The fixture suppresses duplicate native move positions. Choose a
        # distinct safe point so this receipt proves the new pointer command.
        if ($null -ne $lastMove -and $lastMove.point[0] -eq ($screenX - [int]$ClientBounds[0]) -and $lastMove.point[1] -eq ($screenY - [int]$ClientBounds[1])) {
            $away[0] += 4
            $screenX += 4
        }
    }
    if ($screenX -lt $ClientBounds[0] -or $screenX -ge $ClientBounds[2] -or $screenY -lt $ClientBounds[1] -or $screenY -ge $ClientBounds[3] -or
        $screenX -lt $Display.bounds[0] -or $screenX -ge $Display.bounds[2] -or $screenY -lt $Display.bounds[1] -or $screenY -ge $Display.bounds[3]) {
        throw 'Cursor exclusion point lies outside the selected fixture client or monitor.'
    }
    $nativePoint = @(($screenX - [int]$ClientBounds[0]), ($screenY - [int]$ClientBounds[1]))
    $ack = Reply @{ cmd='pointer'; point=$away } 'InputResult'
    if ($ack.attachment -ne $Attachment -or $ack.state.buttons.Count -ne 0) { throw 'Cursor exclusion did not acknowledge the intended desktop attachment with no held buttons.' }
    $moved = $null
    if ($LocalFixtureEvidence) {
        $moved = Wait-Fixture { param($e) $e.event -eq 'fixture_input' -and $e.hwnd -eq $Root -and $e.message -eq 512 -and $e.point[0] -eq $nativePoint[0] -and $e.point[1] -eq $nativePoint[1] } $mark
    }
    return @{ point=$away; native_point=$nativePoint; acknowledgement=$ack; native=$moved }
}

function Assert-DesktopColor([ulong]$Attachment, $Display, [object[]]$Points, [bool]$White, [long]$AfterCapture) {
    $deadline = [DateTime]::UtcNow.AddSeconds(15)
    do {
        $decoded = Current-Pixels $Attachment $Points
        if ($decoded.header.capture_timestamp_100ns -le $AfterCapture) { continue }
        $presented = Read-Pixels 'sample-presented' $Points
        $matches = $true
        foreach ($sample in @($decoded, $presented)) {
            $pixel = $sample.points[0].bgra
            $color = if ($White) { $pixel[0] -gt 235 -and $pixel[1] -gt 235 -and $pixel[2] -gt 235 } else { $pixel[0] -lt 20 -and $pixel[1] -lt 20 -and $pixel[2] -lt 20 }
            $matches = $matches -and $color -and $sample.header.attachment -eq $Attachment -and
                $sample.header.mapping.Desktop.display_id -eq $Display.display_id -and $sample.header.capture_timestamp_100ns -gt $AfterCapture
        }
        if ($matches -and $presented.source -eq 'presented' -and $presented.capture_timestamp_100ns -gt 0) {
            return @{ white=$White; decoded=$decoded; presented=$presented }
        }
    } while ([DateTime]::UtcNow -lt $deadline)
    throw 'Desktop action did not produce new expected decoded and independently presented pixels.'
}

function Assert-DesktopControls([ulong]$Attachment, $Display, [object[]]$Points, [ulong]$Root, [object[]]$ClientBounds) {
    $evidence = [ordered]@{}
    $result.desktop_controls = $evidence
    $mark = Fixture-Mark
    Tap-DesktopKey 119 # F8 opens the native menu after its UP.
    $menu = Wait-Fixture { param($e) $e.event -eq 'fixture_desktop' -and $e.action -eq 'menu_ready' -and $e.hwnd -eq $Root } $mark
    if ($menu.capture -eq 0 -or $menu.left_down -or $menu.right_down) { throw 'Menu test did not reach native capture with no physical button held.' }
    $before = Current-Pixels $Attachment $Points
    Click-DesktopPoint (Desktop-RectanglePoint $menu.details.item $Display)
    $selected = Wait-Fixture { param($e) $e.event -eq 'fixture_family' -and $e.action -eq 'menu_selected' -and $e.hwnd -eq $Root } $mark
    if ($selected.command -ne 4) { throw 'Desktop click did not select the native menu Toggle item.' }
    $evidence.menu_cursor = Park-DesktopProbe $Attachment $Display $Points $ClientBounds $Root
    $evidence.menu = Assert-DesktopColor $Attachment $Display $Points $true $before.header.capture_timestamp_100ns
    Tap-DesktopKey 135
    $evidence.menu_restored = Assert-DesktopColor $Attachment $Display $Points $false $evidence.menu.presented.header.capture_timestamp_100ns

    $mark = Fixture-Mark
    Tap-DesktopKey 117 # F6 clears only this fixture thread's focus after UP.
    $cleared = Wait-Fixture { param($e) $e.event -eq 'fixture_desktop' -and $e.action -eq 'focus_cleared' -and $e.hwnd -eq $Root } $mark
    if ($cleared.focus -ne 0 -or $cleared.foreground -ne $Root) { throw 'Fixture did not establish the focused-foreground eligibility failure.' }
    $before = Current-Pixels $Attachment $Points
    $reset = Reply @{ cmd = 'inputreset' } 'InputResult'
    if (-not $reset.state.keyboard.synchronized -or $reset.state.keyboard.pressed.Count -ne 0 -or $reset.state.buttons.Count -ne 0) { throw 'Desktop reset without native focus did not succeed cleanly.' }
    $null = Wait-DesktopReady $Attachment $before.header.mapping_id
    $mark = Fixture-Mark
    Click-DesktopPoint $Points[0]
    $focused = Wait-Fixture { param($e) $e.event -eq 'fixture_desktop' -and $e.action -eq 'pointer_focus' -and $e.hwnd -eq $Root } $mark
    if ($focused.focus -ne $Root -or $focused.foreground -ne $Root) { throw 'Actual desktop pointer click did not restore native fixture focus.' }
    $evidence.focus_cursor = Park-DesktopProbe $Attachment $Display $Points $ClientBounds $Root
    Tap-DesktopKey 135
    $evidence.focus = Assert-DesktopColor $Attachment $Display $Points $true $before.header.capture_timestamp_100ns
    Tap-DesktopKey 135
    $evidence.focus_restored = Assert-DesktopColor $Attachment $Display $Points $false $evidence.focus.presented.header.capture_timestamp_100ns

    $mark = Fixture-Mark
    Tap-DesktopKey 118 # F7 creates a standard combo; only the real arrow click opens it.
    $created = Wait-Fixture { param($e) $e.event -eq 'fixture_desktop' -and $e.action -eq 'combo_created' -and $e.hwnd -eq $Root } $mark
    Click-DesktopPoint (Desktop-RectanglePoint $created.details.arrow $Display)
    $opened = Wait-Fixture { param($e) $e.event -eq 'fixture_desktop' -and $e.action -eq 'combo_ready' -and $e.hwnd -eq $Root } $mark
    if ($opened.capture -eq 0 -or $opened.left_down -or $opened.right_down) { throw 'Combo test did not retain native capture after its opening UP.' }
    $before = Current-Pixels $Attachment $Points
    Click-DesktopPoint (Desktop-RectanglePoint $opened.details.item $Display)
    $selected = Wait-Fixture { param($e) $e.event -eq 'fixture_desktop' -and $e.action -eq 'combo_selected' -and $e.hwnd -eq $Root } $mark
    if ($selected.details.selected -ne 1) { throw 'Desktop click selected the wrong native combo item.' }
    $null = Wait-Fixture { param($e) $e.event -eq 'fixture_desktop' -and $e.action -eq 'combo_closed' -and $e.hwnd -eq $Root } $mark
    $evidence.combo_cursor = Park-DesktopProbe $Attachment $Display $Points $ClientBounds $Root
    $evidence.combo = Assert-DesktopColor $Attachment $Display $Points $true $before.header.capture_timestamp_100ns
    Tap-DesktopKey 135
    $evidence.combo_restored = Assert-DesktopColor $Attachment $Display $Points $false $evidence.combo.presented.header.capture_timestamp_100ns

    $mark = Fixture-Mark
    Tap-DesktopKey 116 # F5 gives native capture to a hidden fixture-owned helper.
    $hidden = Wait-Fixture { param($e) $e.event -eq 'fixture_desktop' -and $e.action -eq 'hidden_capture_ready' -and $e.hwnd -eq $Root } $mark
    $helper = [ulong]$hidden.details.helper
    if ($helper -eq 0 -or $hidden.capture -ne $helper -or $hidden.details.visible -or $hidden.details.minimized -or
        $hidden.focus -ne $Root -or $hidden.foreground -ne $Root -or $hidden.left_down -or $hidden.right_down) {
        throw 'Hidden capture test did not establish the exact native helper while retaining fixture foreground and no held buttons.'
    }
    $probePoint = @(([int]$Points[0][0] + 3), [int]$Points[0][1])
    $null = Reply @{ cmd='pointer'; point=$probePoint } 'InputResult'
    $null = Wait-Fixture { param($e) $e.event -eq 'fixture_input' -and $e.hwnd -eq $helper -and $e.message -eq 512 } $mark
    Click-DesktopPoint $probePoint
    $null = Wait-Fixture { param($e) $e.event -eq 'fixture_input' -and $e.hwnd -eq $helper -and $e.message -eq 513 } $mark
    $null = Wait-Fixture { param($e) $e.event -eq 'fixture_input' -and $e.hwnd -eq $helper -and $e.message -eq 514 } $mark
    $null = Wait-Fixture { param($e) $e.event -eq 'fixture_family' -and $e.hwnd -eq $helper -and $e.action -eq 'destroyed' -and $e.kind -eq 'hidden_capture' } $mark
    $evidence.hidden_capture = @{ helper=$helper; point=$probePoint; native=$hidden }

    $evidence.hidden_menu = [ordered]@{}
    foreach ($ending in @(@{ name='escape'; key=27; selected=0 }, @{ name='enter'; key=13; selected=4 })) {
        $mark = Fixture-Mark
        Tap-DesktopKey 115 # F4 opens a real native menu with a hidden fixture-owned owner.
        $menu = Wait-Fixture { param($e) $e.event -eq 'fixture_desktop' -and $e.action -eq 'hidden_menu_ready' -and $e.details.root -eq $Root } $mark
        if ($menu.details.visible -or -not $menu.menu_mode -or $menu.menu_owner -ne $menu.hwnd -or
            $menu.foreground -ne $menu.hwnd -or $menu.capture -eq 0 -or $menu.left_down -or $menu.right_down) {
            throw 'Native hidden-menu premise was not established; do not claim hidden-owner keyboard coverage.'
        }
        if ($ending.name -eq 'enter') { Tap-DesktopKey 40 } # Highlight its sole no-window item with Down.
        $down = Reply @{ cmd='key'; message=256; virtual_key=$ending.key; lparam=1 } 'InputResult'
        if ($down.attachment -ne $Attachment -or -not $down.state.keyboard.synchronized -or $down.state.keyboard.pressed.Count -ne 1) {
            throw 'Hidden-menu ending key DOWN did not retain synchronized ownership.'
        }
        $returned = Wait-Fixture { param($e) $e.event -eq 'fixture_desktop' -and $e.action -eq 'hidden_menu_returned' -and $e.hwnd -eq $menu.hwnd } $mark
        if ($returned.details.selected -ne $ending.selected -or $returned.details.visible -or $returned.menu_mode -or $returned.capture -ne 0 -or $returned.foreground -ne $menu.hwnd) {
            throw 'Native menu did not end on DOWN while leaving its hidden owner foreground for the separate UP.'
        }
        $up = Reply @{ cmd='key'; message=257; virtual_key=$ending.key; lparam=3221225473 } 'InputResult'
        if ($up.attachment -ne $Attachment -or -not $up.state.keyboard.synchronized -or $up.state.keyboard.pressed.Count -ne 0) {
            throw 'Hidden-menu ending key UP lost synchronization after the native menu ended.'
        }
        $nativeUp = Wait-Fixture { param($e) $e.event -eq 'fixture_desktop' -and $e.action -eq 'hidden_menu_key_up' -and $e.hwnd -eq $menu.hwnd -and $e.details.key -eq $ending.key } $mark
        if ($nativeUp.foreground -ne $menu.hwnd -or $nativeUp.menu_mode -or $nativeUp.capture -ne 0) {
            throw 'Fixture restored focus before the actual native menu-ending UP.'
        }
        $null = Wait-Fixture { param($e) $e.event -eq 'fixture_family' -and $e.hwnd -eq $menu.hwnd -and $e.action -eq 'destroyed' -and $e.kind -eq 'hidden_menu' } $mark
        $closed = Wait-Fixture { param($e) $e.event -eq 'fixture_desktop' -and $e.action -eq 'hidden_menu_closed' -and $e.hwnd -eq $Root } $mark
        if ($closed.details.selected -ne $ending.selected -or $closed.menu_mode -or $closed.capture -ne 0 -or $closed.focus -ne $Root -or $closed.foreground -ne $Root) { throw 'Native menu-ending UP did not complete deferred fixture recovery.' }
        $evidence.hidden_menu[$ending.name] = @{ native=$menu; returned=$returned; down=$down; up=$up; native_up=$nativeUp; closed=$closed }
    }
    Check 'Native menu/combo selection, hidden capture routing and hidden-owner Esc/Enter UP synchronization pass; reset without native focus succeeds and a real click restores F24 delivery and pixels.'
}

function Assert-DesktopSwitch($Window) {
    $nativeRoot = [ulong]0
    if ($LocalFixtureEvidence) {
        if ($Window.title -notmatch '^AnyRemote source (\d+)$') { throw 'Selected APP window is not a named native fixture source.' }
        $ordinal = [int]$Matches[1]
        $native = Wait-Fixture { param($e) $e.event -eq 'fixture_family' -and $e.action -eq 'created' -and $e.kind -eq 'top_level' -and $e.ordinal -eq $ordinal }
        $nativeRoot = [ulong]$native.hwnd
        $nativeSwitchMark = Fixture-Mark
    }
    $displays = @((Reply @{ cmd = 'list-displays' } 'Displays').displays)
    $display = $displays | Where-Object primary | Select-Object -First 1
    if (-not $display) { throw 'No desktop display is authorized; start this test host with --desktop.' }
    $appView = Reply @{ cmd = 'attach'; window_id = $Window.window_id } 'Attached'
    $appId = [ulong]$appView.attachment.id
    $appFrame = Wait-Client { param($event) $event.event -eq 'frame' -and $event.presented -and $event.attachment -eq $appId }
    $geometry = $appFrame.mapping.Window.geometry
    $points = ,@([int]($geometry.client[0] - $geometry.capture_origin[0] + 100), [int]($geometry.client[1] - $geometry.capture_origin[1] + 75))
    Focus-Fixture $appId $Window.window_id $points
    $shift = Reply @{ cmd = 'key'; message = 256; virtual_key = 160; lparam = 2752513 } 'InputResult'
    if ($shift.state.keyboard.pressed.Count -ne 1) { throw 'APP view did not own the test Shift key.' }
    $mark = $script:observed.Count
    $desktopView = Reply @{ cmd = 'desktop'; display_id = $display.display_id } 'Attached'
    $desktopId = [ulong]$desktopView.attachment.id
    if ($desktopId -eq $appId -or $desktopView.attachment.connection_id -ne $appView.attachment.connection_id -or
        $desktopView.attachment.target.Desktop.display_id -ne $display.display_id) { throw 'Desktop switch changed connection or reused the APP attachment.' }
    $frame = Wait-Client { param($event) $event.event -eq 'frame' -and $event.presented -and $event.attachment -eq $desktopId } $mark
    if ($frame.mapping.Desktop.display_id -ne $display.display_id -or $frame.mapping.Desktop.revision -ne $display.revision -or
        $frame.size[0] -ne ($display.bounds[2] - $display.bounds[0]) -or $frame.size[1] -ne ($display.bounds[3] - $display.bounds[1])) {
        throw 'Presented desktop is not bound to the selected display topology.'
    }
    Release-LocalShift
    $reset = Reply @{ cmd = 'inputreset' } 'InputResult'
    if (-not $reset.state.keyboard.synchronized -or $reset.state.keyboard.pressed.Count -ne 0 -or $reset.state.buttons.Count -ne 0) {
        throw 'Desktop input was granted before APP input was cleaned.'
    }
    # Reset acknowledgment does not arm desktop input until a newer matching
    # image has actually been presented. Observe that gate rather than sleeping.
    $null = Wait-DesktopReady $desktopId $frame.mapping_id
    # The fixture's black/white area is client y=32..110; y=0 is its fixed
    # colored status panel and intentionally never toggles on F24.
    $desktopPoints = ,@([int]($geometry.client[0] - $display.bounds[0] + 100), [int]($geometry.client[1] - $display.bounds[1] + 75))
    if ($desktopPoints[0][0] -lt 0 -or $desktopPoints[0][1] -lt 0 -or $desktopPoints[0][0] -ge $frame.size[0] -or $desktopPoints[0][1] -ge $frame.size[1]) {
        throw 'Fixture is outside the selected test display.'
    }
    $result.desktop_cursor = Park-DesktopProbe $desktopId $display $desktopPoints $geometry.client $nativeRoot
    $samples = [Collections.Generic.List[object]]::new()
    foreach ($white in @($true, $false)) {
        $null = Reply @{ cmd = 'key'; message = 256; virtual_key = 135; lparam = 1 } 'InputResult'
        $null = Reply @{ cmd = 'key'; message = 257; virtual_key = 135; lparam = 3221225473 } 'InputResult'
        $deadline = [DateTime]::UtcNow.AddSeconds(15)
        $matches = $false
        do {
            $decoded = Current-Pixels $desktopId $desktopPoints
            $pixel = $decoded.points[0].bgra
            $matches = if ($white) { $pixel[0] -gt 235 -and $pixel[1] -gt 235 -and $pixel[2] -gt 235 } else { $pixel[0] -lt 20 -and $pixel[1] -lt 20 -and $pixel[2] -lt 20 }
            if (-not $matches) { continue }
            $presented = Read-Pixels 'sample-presented' $desktopPoints
            $pixel = $presented.points[0].bgra
            $matches = if ($white) { $pixel[0] -gt 235 -and $pixel[1] -gt 235 -and $pixel[2] -gt 235 } else { $pixel[0] -lt 20 -and $pixel[1] -lt 20 -and $pixel[2] -lt 20 }
            $matches = $matches -and $presented.header.attachment -eq $desktopId -and $presented.header.mapping.Desktop.display_id -eq $display.display_id
        } while (-not $matches -and [DateTime]::UtcNow -lt $deadline)
        if (-not $matches) { throw 'Desktop F24 input did not change real decoded and presented fixture pixels.' }
        $samples.Add(@{ white = $white; decoded = $decoded; presented = $presented })
    }
    if ($LocalFixtureEvidence) { Assert-DesktopControls $desktopId $display $desktopPoints $nativeRoot $geometry.client }
    # A title-bar click exercises desktop nonclient routing, which APP view
    # intentionally filters. Only this test-created fixture receives the click.
    $title = @([int]($geometry.window[0] - $display.bounds[0] + 100), [int]($geometry.client[1] - $display.bounds[1] - 10))
    $down = Reply @{ cmd = 'button'; point = $title; button = 'left'; down = $true } 'InputResult'
    $up = Reply @{ cmd = 'button'; point = $title; button = 'left'; down = $false } 'InputResult'
    if ($down.state.buttons.Count -ne 1 -or $up.state.buttons.Count -ne 0) { throw 'Desktop title-bar input did not establish and release button ownership.' }
    if ($LocalFixtureEvidence) { $nativeReturnMark = Fixture-Mark }
    $null = Reply @{ cmd = 'key'; message = 256; virtual_key = 160; lparam = 2752513 } 'InputResult'
    $returned = Reply @{ cmd = 'attach'; window_id = $Window.window_id } 'Attached'
    if ($returned.attachment.id -in @($appId, $desktopId) -or $returned.attachment.connection_id -ne $appView.attachment.connection_id -or
        $returned.attachment.target.Window.window_id -ne $Window.window_id -or $returned.view.Window.process_id -ne $Window.process_id) {
        throw 'Returning from desktop did not preserve the original APP and connection with a fresh view.'
    }
    Release-LocalShift
    if ($LocalFixtureEvidence) {
        # WM_KEYDOWN/UP reports generic VK_SHIFT; the scan code preserves left Shift.
        $null = Wait-Fixture { param($e) $e.event -eq 'fixture_input' -and $e.hwnd -eq $nativeRoot -and $e.message -eq 257 -and $e.wparam -eq 16 -and (([ulong]$e.lparam -shr 16) -band 0xff) -eq 0x2a } $nativeReturnMark
        $shiftEvents = @($script:fixtureObserved | Select-Object -Skip $nativeSwitchMark | Where-Object { $_.event -eq 'fixture_input' -and $_.hwnd -eq $nativeRoot -and $_.wparam -eq 16 -and (([ulong]$_.lparam -shr 16) -band 0xff) -eq 0x2a })
        $downs = @($shiftEvents | Where-Object message -EQ 256).Count
        $ups = @($shiftEvents | Where-Object message -EQ 257).Count
        if ($downs -ne 2 -or $ups -ne 2) { throw 'Both APP/desktop switches must have exact native Shift DOWN/UP receipt pairs.' }
        $result.local_fixture.shift_ownership = @{ down=$downs; up=$ups; events=$shiftEvents }
    }
    $session = (Reply @{ cmd = 'windows-session' } 'WindowsSessionStatus').status
    $app = @((Reply @{ cmd = 'apps' } 'Apps').apps | Where-Object app_id -EQ $script:ownedApp.app_id)
    if ($session.session_identity -cne $initialSession.session_identity -or $session.generation -ne $initialSession.generation -or
        $app.Count -ne 1 -or $app[0].process_id -ne $Window.process_id) { throw 'View switching changed the Windows logon or APP process lifetime.' }
    $detached = Reply @{ cmd = 'detach' } 'Detached'
    if ($detached.cleanup -ne 'Complete') { throw 'APP/desktop round trip left input cleanup pending.' }
    $result.desktop = @{ display = $display; app_view = $appView; desktop_view = $desktopView; returned_view = $returned; pixels = $samples.ToArray() }
    Check 'Same-connection APP to desktop to APP preserves the login and APP; held input is cleaned, whole-display pixels/F24 and nonclient button ownership pass.'
}

function Prepare-DesktopReturn($Window) {
    $evidence = [ordered]@{ native_root = 0; native_mark = $null; native_return_mark = $null; native_down = $null; native_up = $null }
    $result.desktop_return = $evidence
    $result.retained_app = @{
        app = $script:ownedApp; windows = $result.windows
        windows_session_id = $initialSession.windows_session_id
        session_identity = $initialSession.session_identity; generation = $initialSession.generation
        local_process = $null; native_windows = @()
    }
    if ($LocalFixtureEvidence) {
        if ($Window.title -notmatch '^AnyRemote source (\d+)$') { throw 'Retained APP window is not a named native fixture source.' }
        $ordinal = [int]$Matches[1]
        $created = foreach ($source in @(1, 2)) {
            Wait-Fixture { param($e) $e.event -eq 'fixture_family' -and $e.action -eq 'created' -and $e.kind -eq 'top_level' -and $e.ordinal -eq $source }
        }
        $evidence.native_root = [ulong]($created | Where-Object ordinal -EQ $ordinal).hwnd
        if ($evidence.native_root -eq 0 -or $script:fixtureProcess.SessionId -ne $initialSession.windows_session_id) {
            throw 'Retained native fixture does not belong to the granted Windows session.'
        }
        $result.retained_app.local_process = @{
            process_id = $result.local_fixture.process_id; created_100ns = $result.local_fixture.created_100ns
            image = $result.local_fixture.image; log = $result.local_fixture.log; session_id = $result.local_fixture.session_id
        }
        $result.retained_app.native_windows = @($created | ForEach-Object hwnd)
    }

    $mark = $script:observed.Count
    $appView = Reply @{ cmd = 'attach'; window_id = $Window.window_id } 'Attached'
    $appId = [ulong]$appView.attachment.id
    if ($appView.attachment.target.Window.app_id -ne $script:ownedApp.app_id -or $appView.view.Window.process_id -ne $script:ownedApp.process_id) {
        throw 'Desktop return preparation selected another APP lifetime.'
    }
    $frame = Wait-Client { param($e) $e.event -eq 'frame' -and $e.presented -and $e.attachment -eq $appId -and $e.mapping.Window.window_id -eq $Window.window_id } $mark
    $geometry = $frame.mapping.Window.geometry
    $points = ,@([int]($geometry.client[0] - $geometry.capture_origin[0] + 100), [int]($geometry.client[1] - $geometry.capture_origin[1] + 75))
    Focus-Fixture $appId $Window.window_id $points
    $current = Current-Pixels $appId $points
    $geometry = $current.header.mapping.Window.geometry
    $display = (Reply @{ cmd = 'list-displays' } 'Displays').displays | Where-Object primary | Select-Object -First 1
    if (-not $display) { throw 'Desktop return requires an authorized primary display.' }
    $mark = $script:observed.Count
    $desktopView = Reply @{ cmd = 'desktop'; display_id = $display.display_id } 'Attached'
    $desktopId = [ulong]$desktopView.attachment.id
    if ($desktopId -eq $appId -or $desktopView.attachment.connection_id -ne $appView.attachment.connection_id -or
        $desktopView.attachment.target.Desktop.display_id -ne $display.display_id) { throw 'Desktop return changed connection or selected another display.' }
    $frame = Wait-Client { param($e) $e.event -eq 'frame' -and $e.presented -and $e.attachment -eq $desktopId } $mark
    if ($frame.mapping.Desktop.display_id -ne $display.display_id -or $frame.mapping.Desktop.revision -ne $display.revision -or
        $frame.size[0] -ne ($display.bounds[2] - $display.bounds[0]) -or $frame.size[1] -ne ($display.bounds[3] - $display.bounds[1])) {
        throw 'Desktop return frame does not match the selected topology.'
    }
    $reset = Reply @{ cmd = 'inputreset' } 'InputResult'
    if ($reset.attachment -ne $desktopId -or -not $reset.state.keyboard.synchronized -or $reset.state.keyboard.pressed.Count -ne 0 -or $reset.state.buttons.Count -ne 0) {
        throw 'Desktop return did not start with empty synchronized input ownership.'
    }
    $null = Wait-DesktopReady $desktopId $frame.mapping_id
    $points = ,@([int]($geometry.client[0] - $display.bounds[0] + 100), [int]($geometry.client[1] - $display.bounds[1] + 75))
    if (($geometry.client[2] - $geometry.client[0]) -le 144 -or ($geometry.client[3] - $geometry.client[1]) -le 75 -or
        $points[0][0] -lt 0 -or $points[0][1] -lt 0 -or $points[0][0] -ge $frame.size[0] -or $points[0][1] -ge $frame.size[1]) {
        throw 'Desktop return fixture click is outside its native client or selected display.'
    }
    $currentWindow = @((Reply @{ cmd = 'list' } 'Windows').windows | Where-Object window_id -EQ $Window.window_id)
    if ($currentWindow.Count -ne 1 -or $currentWindow[0].process_id -ne $script:ownedApp.process_id -or -not $currentWindow[0].foreground -or
        ($currentWindow[0].geometry.client -join ',') -cne ($geometry.client -join ',')) {
        throw 'Fixture foreground or client geometry changed before the desktop return click.'
    }
    if ($LocalFixtureEvidence) { $focusMark = Fixture-Mark }
    Click-DesktopPoint $points[0]
    if ($LocalFixtureEvidence) {
        $focus = Wait-Fixture { param($e) $e.event -eq 'fixture_desktop' -and $e.action -eq 'pointer_focus' -and $e.hwnd -eq $evidence.native_root } $focusMark
        if ($focus.foreground -ne $evidence.native_root -or $focus.focus -ne $evidence.native_root) { throw 'Desktop return click did not focus the exact native fixture.' }
        $evidence.native_focus = $focus
    }
    $focused = @((Reply @{ cmd = 'list' } 'Windows').windows | Where-Object window_id -EQ $Window.window_id)
    if ($focused.Count -ne 1 -or $focused[0].process_id -ne $script:ownedApp.process_id -or -not $focused[0].foreground) {
        throw 'Desktop return foreground is not the retained APP window.'
    }
    $evidence.cursor = Park-DesktopProbe $desktopId $display $points $geometry.client $evidence.native_root
    $before = Current-Pixels $desktopId $points
    Tap-DesktopKey 135
    $evidence.white = Assert-DesktopColor $desktopId $display $points $true $before.header.capture_timestamp_100ns
    Tap-DesktopKey 135
    $evidence.black = Assert-DesktopColor $desktopId $display $points $false $evidence.white.presented.header.capture_timestamp_100ns
    $evidence.display = $display
    $evidence.app_view = $appView
    $evidence.desktop_view = $desktopView
    if ($LocalFixtureEvidence) { $evidence.native_mark = Fixture-Mark }
    $evidence.held_shift_ack = Reply @{ cmd = 'key'; message = 256; virtual_key = 160; lparam = 2752513 } 'InputResult'
    $held = $evidence.held_shift_ack
    if ($held.attachment -ne $desktopId -or -not $held.state.keyboard.synchronized -or $held.state.keyboard.pressed.Count -ne 1 -or
        $held.state.keyboard.pressed[0].scan_code -ne 42 -or $held.state.buttons.Count -ne 0) { throw 'Desktop did not own exactly the return-test Shift key.' }
    if ($LocalFixtureEvidence) {
        $evidence.native_down = Wait-Fixture { param($e) $e.event -eq 'fixture_input' -and $e.hwnd -eq $evidence.native_root -and $e.message -eq 256 -and $e.wparam -eq 16 -and (([ulong]$e.lparam -shr 16) -band 0xff) -eq 0x2a } $evidence.native_mark
    }
}

function Get-DesktopReturnShiftReceipts {
    $evidence = $result.desktop_return
    $script:fixtureObserved | Select-Object -Skip $evidence.native_mark | Where-Object { $_.event -eq 'fixture_input' -and
        $_.hwnd -eq $evidence.native_root -and $_.wparam -eq 16 -and (([ulong]$_.lparam -shr 16) -band 0xff) -eq 0x2a -and $_.message -in @(256, 257) }
}

function Assert-DesktopReturnHeld {
    $evidence = $result.desktop_return
    $evidence.native_return_mark = Fixture-Mark
    $events = @(Get-DesktopReturnShiftReceipts)
    $downs = @($events | Where-Object message -EQ 256).Count
    $ups = @($events | Where-Object message -EQ 257).Count
    $evidence.pre_return_shift_ownership = @{ down = $downs; up = $ups; events = $events }
    if ($downs -ne 1 -or $ups -ne 0) { throw 'Desktop Shift was released or repeated before ReturnLocal was sent.' }
}

function Assert-DesktopReturn($Before, $Returned, [int]$After) {
    $evidence = $result.desktop_return
    $evidence.before = $Before
    $evidence.returned = $Returned
    # Never send the sender's physical Shift UP here: the native UP must be
    # caused by ReturnLocal cleanup before this client quits or detaches.
    if ($LocalFixtureEvidence) {
        $evidence.native_up = Wait-Fixture { param($e) $e.event -eq 'fixture_input' -and $e.hwnd -eq $evidence.native_root -and
            $e.message -eq 257 -and $e.wparam -eq 16 -and (([ulong]$e.lparam -shr 16) -band 0xff) -eq 0x2a -and $e.count -gt $evidence.native_down.count } $evidence.native_return_mark
    }
    $status = (Reply @{ cmd = 'windows-session' } 'WindowsSessionStatus').status
    if ($status.state -ne 'LocalOnly' -or $status.cleanup -ne 'Complete') {
        $changed = Wait-Client { param($e) $e.message.WindowsSessionChanged.status.state -eq 'LocalOnly' -and
            $e.message.WindowsSessionChanged.status.cleanup -eq 'Complete' -and $e.message.WindowsSessionChanged.status.revision -ge $status.revision } $After 60
        $status = $changed.message.WindowsSessionChanged.status
    }
    if ($status.generation -ne $initialSession.generation -or $status.session_identity -cne $initialSession.session_identity -or
        $status.windows_session_id -ne $initialSession.windows_session_id -or $status.revision -le $Before.revision) {
        throw 'Desktop return completed against another Windows session or authorization generation.'
    }
    $alive = @((Reply @{ cmd = 'apps' } 'Apps').apps | Where-Object app_id -EQ $script:ownedApp.app_id)
    if ($alive.Count -ne 1 -or $alive[0].process_id -ne $script:ownedApp.process_id -or $alive[0].state -ne 'Running') {
        throw 'Original APP did not remain Running after desktop return.'
    }
    if ($LocalFixtureEvidence) {
        $null = Fixture-Mark
        if ($script:fixtureProcess.HasExited) { throw 'The retained native APP process exited during return.' }
        $events = @(Get-DesktopReturnShiftReceipts)
        $downs = @($events | Where-Object message -EQ 256).Count
        $ups = @($events | Where-Object message -EQ 257).Count
        if ($downs -ne 1 -or $ups -ne 1) { throw 'Desktop return must produce exactly one native Shift DOWN/UP pair.' }
        $evidence.shift_ownership = @{ down = $downs; up = $ups; events = $events }
    }
    $evidence.status = $status
    $evidence.retained_app = $alive[0]
    $result.remote_app_cleanup = 'retained_after_desktop_return; external host-exit verification required'
}

function Close-OwnedApp {
    if ($null -eq $script:ownedApp -or $script:ownedAppExited) { return }
    if ($script:returnRequested) { throw 'Remote authority was already returned; leave this APP for local recovery.' }
    $mark = $script:observed.Count
    $close = Reply @{ cmd = 'close-app'; app_id = $script:ownedApp.app_id } 'AppCloseRequested'
    if ($close.app.app_id -ne $script:ownedApp.app_id -or $close.app.process_id -ne $script:ownedApp.process_id) {
        throw 'Close acknowledgment identifies a different APP lifetime.'
    }
    $appId = $script:ownedApp.app_id
    $exited = Wait-Client { param($event) $event.message.AppExited.app_id -eq $appId } $mark 30
    $script:ownedAppExited = $true
    $result.remote_app_cleanup = 'AppExited'
    if ($null -ne $exited.message.AppExited.exit_code -and $exited.message.AppExited.exit_code -ne 0) {
        throw "Owned APP exited with nonzero code $($exited.message.AppExited.exit_code)."
    }
}

try {
    $script:client = [RemoteAppsProcess]::new($executable,
        [string[]]@('--connect', $Endpoint, '--identity', $IdentityFile, '--stdio', '--no-activate', '--software'),
        (Join-Path $EvidenceDirectory 'client.jsonl'))
    $result.client_pid = $script:client.Process.Id
    $null = Wait-Client { param($event) $event.event -eq 'connected' }
    $welcome = Wait-Client { param($event) $null -ne $event.message.Welcome }
    $initialSession = (Reply @{ cmd = 'windows-session' } 'WindowsSessionStatus').status
    if ($initialSession.state -ne 'RemoteAllowed') { throw 'Host has no current local grant for remote APP operations.' }
    $launchers = (Reply @{ cmd = 'launchers' } 'Launchers').launchers
    if (@($launchers | Where-Object id -CEQ $LauncherId).Count -ne 1) { throw 'Configured LauncherId is not present exactly once.' }
    $before = (Reply @{ cmd = 'apps' } 'Apps').apps
    $beforeIds = @($before | ForEach-Object app_id)
    Check 'Configured launcher is visible under a current local Windows-session grant.'

    $launchMark = $script:observed.Count
    # A timeout after sending Launch is not proof that no APP was created. If
    # its identity is never returned, preserve that uncertainty for local recovery.
    $result.remote_app_cleanup = 'launch_outcome_unknown'
    $launched = Reply @{ cmd = 'launch'; launcher_id = $LauncherId } 'AppLaunched'
    $script:ownedApp = $launched.app
    $result.app = $script:ownedApp
    $result.remote_app_cleanup = 'pending'
    if ($script:ownedApp.app_id -le 0 -or $script:ownedApp.process_id -le 0 -or
        $script:ownedApp.launcher_id -cne $LauncherId -or $beforeIds -contains $script:ownedApp.app_id) {
        throw 'Launch did not return a new managed APP with its own process identity.'
    }
    $appId = $script:ownedApp.app_id
    $null = Wait-Client { param($event)
        ($event.message.WindowOpened.window.app_id -eq $appId -and $event.message.WindowOpened.window.role -eq 'Independent') -or
        ($event.message.WindowChanged.window.app_id -eq $appId -and $event.message.WindowChanged.window.role -eq 'Independent')
    } $launchMark
    $windows = @((Reply @{ cmd = 'list' } 'Windows').windows | Where-Object { $_.app_id -eq $appId -and $_.role -eq 'Independent' })
    if ($AppFixture -and $windows.Count -lt 2) {
        $firstIds = @($windows | ForEach-Object window_id)
        $null = Wait-Client { param($event)
            ($event.message.WindowOpened.window.app_id -eq $appId -and $event.message.WindowOpened.window.role -eq 'Independent' -and $firstIds -notcontains $event.message.WindowOpened.window.window_id) -or
            ($event.message.WindowChanged.window.app_id -eq $appId -and $event.message.WindowChanged.window.role -eq 'Independent' -and $firstIds -notcontains $event.message.WindowChanged.window.window_id)
        } $launchMark
        $windows = @((Reply @{ cmd = 'list' } 'Windows').windows | Where-Object { $_.app_id -eq $appId -and $_.role -eq 'Independent' })
    }
    $minimum = if ($AppFixture) { 2 } else { 1 }
    if ($windows.Count -lt $minimum) { throw 'Managed APP did not expose the expected independent windows.' }
    if ($AppFixture -and @($windows | Where-Object process_id -NE $script:ownedApp.process_id).Count -ne 0) {
        throw 'Fixture windows do not belong to the process launched for this APP.'
    }
    $result.windows = $windows
    if ($LocalFixtureEvidence) { Open-FixtureReceipts }
    $apps = (Reply @{ cmd = 'apps' } 'Apps').apps
    $listed = @($apps | Where-Object app_id -EQ $appId)
    if ($listed.Count -ne 1 -or $listed[0].process_id -ne $script:ownedApp.process_id -or $listed[0].state -ne 'Running') {
        throw 'APP directory does not reflect the launched running instance.'
    }
    Check 'Launch returned a new APP identity; APP directory and independent windows agree on its process.'
    $videoWindow = $windows | Sort-Object window_id | Select-Object -First 1
    Assert-PresentedWindow $videoWindow 'launched'
    Check 'New APP source pixels are decoded and independently captured from the viewer; source and presented timestamps, size and native geometry are recorded.'
    if ($Desktop) { Assert-DesktopSwitch $videoWindow }

    $disconnectMark = $script:observed.Count
    $id = Send-Client @{ cmd = 'disconnect' }
    $null = Wait-Client { param($event) $event.event -eq 'disconnected' -and $event.id -eq $id } $disconnectMark
    $reconnectMark = $script:observed.Count
    $id = Send-Client @{ cmd = 'reconnect' }
    $null = Wait-Client { param($event) $event.event -eq 'connected' -and $event.id -eq $id } $reconnectMark
    $reconnected = Wait-Client { param($event) $null -ne $event.message.Welcome } $reconnectMark
    if ($reconnected.message.Welcome.session_id -ne $welcome.message.Welcome.session_id -or
        $reconnected.message.Welcome.connection_id -eq $welcome.message.Welcome.connection_id) {
        throw 'Reconnect did not establish a new connection to the same host incarnation.'
    }
    $sessionAgain = (Reply @{ cmd = 'windows-session' } 'WindowsSessionStatus').status
    if ($sessionAgain.generation -ne $initialSession.generation -or
        $sessionAgain.session_identity -cne $initialSession.session_identity -or $sessionAgain.state -ne 'RemoteAllowed') {
        throw 'Disconnect/reconnect changed the Windows-session grant or lifetime.'
    }
    $listed = @((Reply @{ cmd = 'apps' } 'Apps').apps | Where-Object app_id -EQ $appId)
    $again = @((Reply @{ cmd = 'list' } 'Windows').windows | Where-Object app_id -EQ $appId)
    if ($listed.Count -ne 1 -or $listed[0].process_id -ne $script:ownedApp.process_id -or $listed[0].state -ne 'Running') {
        throw 'Reconnect lost or replaced the original APP process.'
    }
    foreach ($window in $windows) {
        $same = @($again | Where-Object window_id -EQ $window.window_id)
        if ($same.Count -ne 1 -or $same[0].process_id -ne $window.process_id) { throw 'Reconnect replaced an existing APP window lifetime.' }
    }
    Check 'Disconnect/reconnect preserves the same app_id, process_id and strong window IDs in the same Windows logon grant.'
    Assert-PresentedWindow $videoWindow 'reconnected'
    Check 'The same APP window produces a new attachment and actual presented pixels after reconnect.'

    if ($RetainAppOnReturn) {
        Prepare-DesktopReturn $videoWindow
    } else {
        Close-OwnedApp
        if (@((Reply @{ cmd = 'apps' } 'Apps').apps | Where-Object app_id -EQ $appId).Count -ne 0) { throw 'Exited APP remains in the live directory.' }
        Check 'CloseApp requested ordinary close and AppExited confirmed that this test-owned APP exited.'
    }

    if ($ReturnLocal) {
        $beforeReturn = (Reply @{ cmd = 'windows-session' } 'WindowsSessionStatus').status
        if ($beforeReturn.state -ne 'RemoteAllowed') { throw 'Authority was revoked before explicit return.' }
        if ($RetainAppOnReturn -and ($beforeReturn.generation -ne $initialSession.generation -or $beforeReturn.session_identity -cne $initialSession.session_identity)) {
            throw 'Windows session grant changed while desktop return held Shift.'
        }
        if ($RetainAppOnReturn -and $LocalFixtureEvidence) { Assert-DesktopReturnHeld }
        $returnMark = $script:observed.Count
        # A reply timeout cannot prove revocation was not accepted. Preserve the
        # APP from this point, including if a future caller reuses Close-OwnedApp.
        $script:returnRequested = $true
        $result.return_local_attempted = $true
        $returned = (Reply @{ cmd = 'return-local'; expected_revision = $beforeReturn.revision } 'LocalReturnRequested').status
        $result.return_reply = $returned
        if ($returned.generation -ne $beforeReturn.generation -or $returned.revision -le $beforeReturn.revision -or $returned.state -eq 'RemoteAllowed') {
            throw 'ReturnLocal did not revoke this exact grant with a newer revision.'
        }
        if ($RetainAppOnReturn) {
            Assert-DesktopReturn $beforeReturn $returned $returnMark
            $proof = if ($LocalFixtureEvidence) { 'received exactly one native Shift DOWN/UP pair' } else { 'reported held-input cleanup; native Shift UP was not independently observed' }
            Check "Desktop ReturnLocal $proof and reached LocalOnly/Complete in the same logon grant; the original APP remains Running for independent host-exit retention checks."
        }
        $status = (Reply @{ cmd = 'windows-session' } 'WindowsSessionStatus').status
        if ($status.generation -ne $beforeReturn.generation -or $status.state -eq 'RemoteAllowed') { throw 'Remote permission resumed without a new local grant.' }
        $result.post_return_launch_outcome = 'unconfirmed; an additional APP may exist; inspect the saved reply and host evidence'
        $id = Send-Client @{ cmd = 'launch'; launcher_id = $LauncherId }
        $denied = Wait-Client { param($event) $event.id -eq $id -and $event.event -in @('error', 'reply') }
        $result.post_return_launch_reply = $denied
        $localDenial = $denied.event -eq 'error' -and $denied.code -eq 'command' -and
            $denied.message -eq 'Windows session does not permit remote control; local authorization is required'
        $serverDenial = $denied.event -eq 'reply' -and $denied.message.Error.error.code -eq 'SessionUnavailable'
        if (-not ($localDenial -or $serverDenial)) {
            throw 'Launch remained admitted after authority was returned.'
        }
        $result.return_denial_source = if ($serverDenial) { 'host_reply' } else { 'client_admission' }
        $result.post_return_launch_outcome = "rejected_by_$($result.return_denial_source)"
        $stillDenied = (Reply @{ cmd = 'windows-session' } 'WindowsSessionStatus').status
        if ($stillDenied.generation -ne $beforeReturn.generation -or $stillDenied.state -eq 'RemoteAllowed') { throw 'Host did not retain the revoked generation after the denied request.' }
        if ($RetainAppOnReturn) {
            if ($stillDenied.state -ne 'LocalOnly' -or $stillDenied.cleanup -ne 'Complete' -or
                $stillDenied.session_identity -cne $initialSession.session_identity -or $stillDenied.windows_session_id -ne $initialSession.windows_session_id -or
                $stillDenied.revision -lt $result.desktop_return.status.revision) { throw 'Desktop return did not retain its confirmed cleanup barrier.' }
            $result.desktop_return.final_status = $stillDenied
        }
        Check "ReturnLocal revoked this grant at a newer revision; host status retained the revocation and launch was rejected by $($result.return_denial_source). Client admission alone does not prove a server rejection; native console/lock restoration is checked by the coordinator harness."
    }
    $result.passed = $true
} catch {
    $result.error = $_.Exception.Message
    $result.error_stack = $_.ScriptStackTrace
} finally {
    if ($null -ne $script:client) {
        if (-not $result.passed -and $null -ne $script:ownedApp -and -not $script:ownedAppExited) {
            if ($RetainAppOnReturn) {
                $result.remote_app_cleanup = 'retained_after_incomplete_acceptance; local recovery required; no close requested'
            } else {
                try {
                    if (-not $script:connected) {
                        $mark = $script:observed.Count
                        $id = Send-Client @{ cmd = 'reconnect' }
                        $null = Wait-Client { param($event) $event.event -eq 'connected' -and $event.id -eq $id } $mark
                        $null = Wait-Client { param($event) $null -ne $event.message.WindowsSessionStatus } $mark
                    }
                    Close-OwnedApp
                } catch { $result.cleanup_error = $_.Exception.Message; $result.remote_app_cleanup = 'unconfirmed; no process was killed' }
            }
        }
        try {
            if (-not $script:client.Process.HasExited) {
                $null = Send-Client @{ cmd = 'quit' }
                if (-not $script:client.WaitExited(5000)) { throw 'Owned debug client quit deadline elapsed.' }
            }
        } catch { $result.cleanup_error = (@($result.cleanup_error, $_.Exception.Message) | Where-Object { $_ }) -join '; ' }
        try { $script:client.Dispose() }
        catch { $result.cleanup_error = (@($result.cleanup_error, $_.Exception.Message) | Where-Object { $_ }) -join '; ' }
    }
    if ($null -ne $script:fixtureReceipts) {
        try { $script:fixtureReceipts.Dispose() }
        catch { $result.cleanup_error = (@($result.cleanup_error, $_.Exception.Message) | Where-Object { $_ }) -join '; ' }
    }
    if ($null -ne $script:fixtureProcess) { $script:fixtureProcess.Dispose() }
    if ($result.cleanup_error) { $result.passed = $false }
    $result | ConvertTo-Json -Depth 30 | Set-Content -LiteralPath (Join-Path $EvidenceDirectory 'result.json') -Encoding utf8
}
if (-not $result.passed) { throw "Remote APP acceptance failed: $($result.error); cleanup: $($result.cleanup_error)" }
$result | ConvertTo-Json -Depth 30
