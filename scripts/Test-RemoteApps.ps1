#requires -Version 7.0
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$BinaryDirectory,
    [Parameter(Mandatory)][string]$Endpoint,
    [Parameter(Mandatory)][string]$IdentityFile,
    [Parameter(Mandatory)][string]$EvidenceDirectory,
    [string]$LauncherId = 'fixture',
    [switch]$AppFixture,
    [switch]$ReturnLocal
)

$ErrorActionPreference = 'Stop'
$BinaryDirectory = [IO.Path]::GetFullPath($BinaryDirectory)
$IdentityFile = [IO.Path]::GetFullPath($IdentityFile)
$EvidenceDirectory = [IO.Path]::GetFullPath($EvidenceDirectory)
$executable = Join-Path $BinaryDirectory 'anyremote-debug-client.exe'
if (-not (Test-Path -LiteralPath $executable -PathType Leaf)) { throw 'Missing anyremote-debug-client.exe.' }
if (-not (Test-Path -LiteralPath $IdentityFile -PathType Leaf)) { throw 'IdentityFile must exist.' }
if ([string]::IsNullOrWhiteSpace($LauncherId)) { throw 'LauncherId is required.' }
if (Test-Path -LiteralPath $EvidenceDirectory) { throw 'EvidenceDirectory must be new.' }
$null = New-Item -ItemType Directory -Path $EvidenceDirectory

# The helper owns only the debug client it creates. Pipes are drained concurrently
# with bounded line, queue and total-log sizes; stdout and stderr stay distinguishable.
# No window automation, remote process termination or password handling is used.
if (-not ('RemoteAppsProcess' -as [type])) {
    Add-Type -TypeDefinition @'
using System;
using System.Collections.Concurrent;
using System.Diagnostics;
using System.IO;
using System.Text;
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
$result = [ordered]@{
    passed = $false; endpoint = $Endpoint; launcher_id = $LauncherId; checks = $checks
    app_fixture = [bool]$AppFixture
    app = $null; windows = @(); client_pid = $null; return_local_requested = [bool]$ReturnLocal
    video_samples = $videoSamples; return_denial_source = $null
    error = $null; cleanup_error = $null; remote_app_cleanup = 'not_started'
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

function Read-Pixels([string]$Command, [object[]]$Points) {
    $id = Send-Client @{ cmd = $Command; points = $Points }
    $sample = Wait-Client { param($event) $event.id -eq $id -and $event.event -in @('sample', 'error') }
    if ($sample.event -ne 'sample') { throw ('Pixel sample failed: ' + ($sample | ConvertTo-Json -Depth 30 -Compress)) }
    return $sample
}

function Source-Capture($Header, [ulong]$WindowId) {
    $surface = @($Header.surfaces | Where-Object window_id -EQ $WindowId)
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
            $surface = @($sample.header.surfaces | Where-Object window_id -EQ $WindowId)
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
            $presented.header.window_id -eq $WindowId -and $presented.capture_timestamp_100ns -gt 0 -and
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
    if ($attached.attachment.window_id -ne $Window.window_id -or $attached.attachment.app_id -ne $script:ownedApp.app_id) {
        throw 'Video attachment selected another APP or window lifetime.'
    }
    $frame = Wait-Client { param($event)
        $event.event -eq 'frame' -and $event.presented -and $event.attachment -eq $attachment -and $event.window_id -eq $Window.window_id
    } $mark 30
    $surface = @($frame.surfaces | Where-Object window_id -EQ $Window.window_id)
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
        if ($sample.header.window_id -ne $Window.window_id -or $sample.header.attachment -ne $attachment -or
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
    $apps = (Reply @{ cmd = 'apps' } 'Apps').apps
    $listed = @($apps | Where-Object app_id -EQ $appId)
    if ($listed.Count -ne 1 -or $listed[0].process_id -ne $script:ownedApp.process_id -or $listed[0].state -ne 'Running') {
        throw 'APP directory does not reflect the launched running instance.'
    }
    Check 'Launch returned a new APP identity; APP directory and independent windows agree on its process.'
    $videoWindow = $windows | Sort-Object window_id | Select-Object -First 1
    Assert-PresentedWindow $videoWindow 'launched'
    Check 'New APP source pixels are decoded and independently captured from the viewer; source and presented timestamps, size and native geometry are recorded.'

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

    Close-OwnedApp
    if (@((Reply @{ cmd = 'apps' } 'Apps').apps | Where-Object app_id -EQ $appId).Count -ne 0) { throw 'Exited APP remains in the live directory.' }
    Check 'CloseApp requested ordinary close and AppExited confirmed that this test-owned APP exited.'

    if ($ReturnLocal) {
        $beforeReturn = (Reply @{ cmd = 'windows-session' } 'WindowsSessionStatus').status
        if ($beforeReturn.state -ne 'RemoteAllowed') { throw 'Authority was revoked before explicit return.' }
        $returned = (Reply @{ cmd = 'return-local'; expected_revision = $beforeReturn.revision } 'LocalReturnRequested').status
        $script:returnRequested = $true
        if ($returned.generation -ne $beforeReturn.generation -or $returned.revision -le $beforeReturn.revision -or $returned.state -eq 'RemoteAllowed') {
            throw 'ReturnLocal did not revoke this exact grant with a newer revision.'
        }
        $status = (Reply @{ cmd = 'windows-session' } 'WindowsSessionStatus').status
        if ($status.generation -ne $beforeReturn.generation -or $status.state -eq 'RemoteAllowed') { throw 'Remote permission resumed without a new local grant.' }
        $id = Send-Client @{ cmd = 'launch'; launcher_id = $LauncherId }
        $denied = Wait-Client { param($event) $event.id -eq $id -and $event.event -in @('error', 'reply') }
        $localDenial = $denied.event -eq 'error' -and $denied.code -eq 'command' -and
            $denied.message -eq 'Windows session does not permit remote control; local authorization is required'
        $serverDenial = $denied.event -eq 'reply' -and $denied.message.Error.error.code -eq 'SessionUnavailable'
        if (-not ($localDenial -or $serverDenial)) {
            throw 'Launch remained admitted after authority was returned.'
        }
        $result.return_denial_source = if ($serverDenial) { 'host_reply' } else { 'client_admission' }
        $stillDenied = (Reply @{ cmd = 'windows-session' } 'WindowsSessionStatus').status
        if ($stillDenied.generation -ne $beforeReturn.generation -or $stillDenied.state -eq 'RemoteAllowed') { throw 'Host did not retain the revoked generation after the denied request.' }
        Check "ReturnLocal revoked this grant at a newer revision; host status retained the revocation and launch was rejected by $($result.return_denial_source). Client admission alone does not prove a server rejection; native console/lock restoration is checked by the coordinator harness."
    }
    $result.passed = $true
} catch {
    $result.error = $_.Exception.Message
} finally {
    if ($null -ne $script:client) {
        if (-not $result.passed -and $null -ne $script:ownedApp -and -not $script:ownedAppExited) {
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
        try {
            if (-not $script:client.Process.HasExited) {
                $null = Send-Client @{ cmd = 'quit' }
                if (-not $script:client.WaitExited(5000)) { throw 'Owned debug client quit deadline elapsed.' }
            }
        } catch { $result.cleanup_error = (@($result.cleanup_error, $_.Exception.Message) | Where-Object { $_ }) -join '; ' }
        try { $script:client.Dispose() }
        catch { $result.cleanup_error = (@($result.cleanup_error, $_.Exception.Message) | Where-Object { $_ }) -join '; ' }
    }
    if ($result.cleanup_error) { $result.passed = $false }
    $result | ConvertTo-Json -Depth 30 | Set-Content -LiteralPath (Join-Path $EvidenceDirectory 'result.json') -Encoding utf8
}
if (-not $result.passed) { throw "Remote APP acceptance failed: $($result.error); cleanup: $($result.cleanup_error)" }
$result | ConvertTo-Json -Depth 30
