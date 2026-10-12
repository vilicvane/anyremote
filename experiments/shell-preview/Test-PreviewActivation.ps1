#Requires -Version 7.0
<#
Run after Start-IntegratedDemo.ps1 -NoClient, with the three-tab fixture alive.
Only a headless QUIC probe runs on Host; all input and inspection target the VM.
No source, APP, session, display setting or Host window is restarted by this test.
The fixed hit points apply only to the explicitly checked 1300 x 315/316 panel.
Use -AnalyzeOnly -Out <previous output directory> to rebuild its report offline.
#>
[CmdletBinding()]
param(
    [string]$Record,
    [string]$FixtureRecord,
    [string]$Out,
    [switch]$AnalyzeOnly
)

$ErrorActionPreference = 'Stop'
$repo = (Resolve-Path "$PSScriptRoot/../..").Path
if (-not $Record) { $Record = "$repo/artifacts/shell-preview-integrated-20261012/demo.json" }
if (-not $FixtureRecord) { $FixtureRecord = "$repo/artifacts/shell-preview-20261011/fixture.json" }
if (-not $Out) {
    if ($AnalyzeOnly) { throw '-AnalyzeOnly requires the previous -Out directory' }
    $Out = "$repo/artifacts/preview-activation-20261012/replay-$([Guid]::NewGuid().ToString('N'))"
}
$Out = [IO.Path]::GetFullPath($Out)

function Save-Json([string]$Path, $Value) {
    [IO.File]::WriteAllText($Path, ($Value | ConvertTo-Json -Depth 30))
}

function Read-Rows([string]$Text) {
    # Get-Content may race an append. A final incomplete line is not evidence.
    $lines = $Text -split "`n"
    for ($i = 0; $i -lt $lines.Count; $i++) {
        if (-not $lines[$i].Trim()) { continue }
        try { $lines[$i] | ConvertFrom-Json -ErrorAction Stop }
        catch { if ($i -lt $lines.Count - 1) { throw } }
    }
}

function New-CaseReport([string]$Directory) {
    $case = Get-Content -LiteralPath "$Directory/case.json" -Raw | ConvertFrom-Json
    $before = Get-Content -LiteralPath "$Directory/before.json" -Raw | ConvertFrom-Json
    $after = Get-Content -LiteralPath "$Directory/after.json" -Raw | ConvertFrom-Json
    $source = @(Read-Rows (Get-Content -LiteralPath "$Directory/source.jsonl" -Raw))
    $fixture = @(Read-Rows (Get-Content -LiteralPath "$Directory/fixture.jsonl" -Raw))
    $failures = [Collections.Generic.List[string]]::new()
    if ($case.exit_code -ne 0) { $failures.Add('Headless probe failed; inspect probe.stderr') }
    $downs = @($source | Where-Object { $_.event -eq 'pointer_button' -and $_.down -eq $true })
    $ups = @($source | Where-Object { $_.event -eq 'pointer_button' -and $_.down -eq $false })
    $detaches = @($source | Where-Object event -eq 'detach_complete')
    $restores = @($source | Where-Object { $_.event -eq 'session_restore' -and $_.complete -eq $true })
    $acquires = @($source | Where-Object { $_.event -eq 'panel_activation_lease' -and $_.action -eq 'acquire' })
    $closes = @($source | Where-Object { $_.event -eq 'panel_activation_lease' -and $_.action -eq 'close' })
    if ($downs.Count -ne 1) { $failures.Add("Expected one submitted DOWN, observed $($downs.Count)") }
    if (-not $detaches.Count -or -not $restores.Count) { $failures.Add('Full detach restoration is missing') }
    foreach ($restore in $restores) {
        if ($restore.activation_pending -ne $false -or $restore.preview_restored -ne $true -or
            $restore.app_restored -ne $true -or $restore.dpi_pending -ne $false -or $restore.errors.Count) {
            $failures.Add('A complete restoration contains pending or failed resources')
        }
    }
    if (-not $acquires.Count) { $failures.Add('No activation lease acquired') }
    foreach ($acquire in $acquires) {
        $closed = @($closes | Where-Object { $_.lease_cookie -ceq $acquire.lease_cookie -and
            $_.detail.success -eq $true -and $_.detail.closed -eq $true -and $_.marker_owned -eq $false })
        if ($acquire.detail.success -ne $true -or $closed.Count -ne 1) {
            $failures.Add("Lease $($acquire.lease_cookie) did not acquire and close exactly once")
        }
    }
    $sourceErrors = @($source | Where-Object {
        $_.event -in @('activation_cleanup_error', 'input_rejected', 'open_rejected', 'cancel_incomplete',
            'detach_incomplete', 'detach_snapshot_error', 'frame_error', 'release_pending') -or
        ($_.event -eq 'panel_activation_lease' -and ($_.detail.success -eq $false -or $_.action -eq 'drop_cleanup_incomplete'))
    })
    if ($sourceErrors.Count) { $failures.Add('Source reported input or resource errors') }
    if ($after.left_down -ne $false) { $failures.Add('The VM left mouse button is still down') }
    if ($after.foreground -ne $before.foreground) { $failures.Add('Disconnect did not restore the original foreground window') }
    if ($after.panel_checks.Count -ne $acquires.Count) { $failures.Add('Missing native panel cleanup observations') }
    foreach ($panel in $after.panel_checks) {
        if ($panel.marker -ne 0 -or ($panel.exists -and -not $panel.style_restored)) {
            $failures.Add('A native panel retained our marker or NOACTIVATE modification')
        }
    }
    $holdMs = $null
    if ($case.mode -ne 'disconnect') {
        if ($ups.Count -ne 1) { $failures.Add('Expected one submitted UP') }
        elseif ($downs.Count -eq 1) {
            $holdMs = ($ups[0].timestamp_us - $downs[0].timestamp_us) / 1000.0
            if ($holdMs -lt 240) { $failures.Add('The source did not observe the requested 250 ms diagnostic hold') }
            if ($case.mode -eq 'close-cancel' -and ($ups[0].x -ne -20 -or $ups[0].y -ne -20)) {
                $failures.Add('Close cancellation did not release outside the panel')
            }
        }
    } elseif ($ups.Count) { $failures.Add('Held disconnect unexpectedly submitted a normal UP') }
    $activation = @()
    $paints = @()
    $windowActivation = @()
    if ($downs.Count -eq 1 -and $detaches.Count) {
        $start = $downs[0].timestamp_us
        $end = $detaches[-1].timestamp_us
        $interval = @($fixture | Where-Object { $_.timestamp_us -ge $start -and $_.timestamp_us -le $end })
        $activation = @($interval | Where-Object kind -eq 'source_activate')
        $paints = @($interval | Where-Object kind -eq 'window_paint')
        $windowActivation = @($interval | Where-Object kind -eq 'window_activation')
        if (@($paints | Where-Object active -eq $false).Count) { $failures.Add('The APP painted inactive during the input-to-detach interval') }
        if ($case.mode -eq 'select') {
            if ($activation.Count -ne 1 -or $activation[0].index -ne $case.expected_index -or
                $activation[0].tab -ne $case.expected_tab) { $failures.Add('The real Shell did not select the expected fixture tab') }
            elseif (-not @($paints | Where-Object { $_.active -eq $true -and $_.sequence -gt $activation[0].sequence }).Count) {
                $failures.Add('No active APP paint followed the actual tab selection')
            }
        } elseif ($activation.Count) { $failures.Add('A cancelled gesture unexpectedly selected a tab') }
    }
    if (@($fixture | Where-Object kind -eq 'source_close').Count) { $failures.Add('A cancellation or selection closed a fixture tab') }
    $report = [ordered]@{
        name = $case.name; passed = ($failures.Count -eq 0); failures = @($failures)
        probe_exit = $case.exit_code; expected_index = $case.expected_index; hold_ms_source = $holdMs
        source_activations = $activation; paints_in_interval = $paints; activation_events_in_interval = $windowActivation
        leases = $acquires.Count; closed_leases = $closes.Count; detach_count = $detaches.Count
        source_errors = $sourceErrors; native_cleanup = $after.panel_checks
        evidence_boundary = 'Fixture-specific native Shell input and actual WM_PAINT values; not proof for every APP or displayed WGC frame.'
    }
    Save-Json "$Directory/report.json" $report
    return [pscustomobject]$report
}

function Write-Report {
    $reports = @(Get-ChildItem -LiteralPath $Out -Directory | Sort-Object Name | ForEach-Object {
        if (Test-Path -LiteralPath "$($_.FullName)/case.json") { New-CaseReport $_.FullName }
    })
    $complete = $reports.Count -eq 5 -and @($reports | Where-Object passed -eq $false).Count -eq 0
    $report = [ordered]@{ passed = $complete; case_count = $reports.Count; cases = $reports }
    Save-Json "$Out/report.json" $report
    [pscustomobject]@{ passed = $complete; cases = $reports.Count; report = "$Out/report.json" }
    if (-not $complete) { throw "Activation validation incomplete or failed; see $Out/report.json" }
}

if ($AnalyzeOnly) { Write-Report; return }
if (Test-Path -LiteralPath $Out) { throw 'Use a fresh output directory; prior evidence is never overwritten' }
$null = New-Item -ItemType Directory -Path $Out
$run = Get-Content -LiteralPath $Record -Raw | ConvertFrom-Json
$fixture = Get-Content -LiteralPath $FixtureRecord -Raw | ConvertFrom-Json
$preview = Get-Content -LiteralPath $run.preview_record -Raw | ConvertFrom-Json
if ($run.kind -cne 'anyremote-shell-preview-integrated' -or $run.state -ne 'sources-started' -or
    $run.session_id -ne 1 -or $run.target_pid -ne $fixture.pid -or $run.target_window -ne $fixture.hwnd -or
    $run.expected_executable -cne $fixture.exe -or $preview.kind -cne 'anyremote-shell-preview-lab' -or
    -not $preview.external_app -or $preview.state -eq 'stopped' -or $fixture.tabs.Count -ne 3 -or
    $fixture.exe -cnotmatch '^C:\\AnyRemoteLab\\shell-preview-fixture\\[0-9a-f]{32}\\tabs-fixture\.exe$') {
    throw 'Requires a current Start-IntegratedDemo -NoClient run bound to the three-tab lab fixture'
}
foreach ($client in @($run.clients) + @($preview.client)) {
    if ($client -and (Get-Process -Id $client.pid -ErrorAction SilentlyContinue)) {
        throw 'An associated Host client is still running; this runner never closes Host windows'
    }
}
$binary = "$PSScriptRoot/target/release/shell-preview.exe"
$interactive = "$repo/research/scripts/Invoke-LabInteractiveTask.ps1"
$configuration = (Resolve-Path "$repo/artifacts/appsandbox-migration/lab-config.json").Path
$previousConfiguration = $env:ANYREMOTE_LAB_CONFIG
$env:ANYREMOTE_LAB_CONFIG = $configuration
$scope = @{
    fixture = $fixture; source = $preview.source; source_exe = $preview.guest_exe
    source_log = "$($preview.guest_directory)\source.jsonl"; app_host = $run.app_host
}
# Paths and process identities are recorded, never the token or private key.
Save-Json "$Out/run.json" @{ record = [IO.Path]::GetFullPath($Record); fixture_record = [IO.Path]::GetFullPath($FixtureRecord)
    source = $scope.source; fixture = $fixture; binary_sha256 = (Get-FileHash -LiteralPath $binary).Hash }

function Get-GuestSnapshot([switch]$Restore, [int]$AfterSourceRows = -1) {
    $payload = [Convert]::ToBase64String([Text.Encoding]::UTF8.GetBytes((@{
        scope = $scope; restore = [bool]$Restore; after_rows = $AfterSourceRows
    } | ConvertTo-Json -Depth 15 -Compress)))
    $script = @'
$ErrorActionPreference='Stop'
if($env:COMPUTERNAME-cne'ANYREMOTE-LAB'-or(Get-Process -Id $PID).SessionId-ne1){throw 'Dedicated VM Session 1 only'}
$config=[Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('__PAYLOAD__'))|ConvertFrom-Json
$s=$config.scope
foreach($item in @(@{pid=$s.fixture.pid;start_ticks=$s.fixture.start_ticks;exe=$s.fixture.exe},
    @{pid=$s.source.pid;start_ticks=$s.source.start_ticks;exe=$s.source_exe},$s.app_host)){
 $p=Get-Process -Id $item.pid
 if($p.SessionId-ne1-or$p.Path-cne$item.exe-or$p.StartTime.ToUniversalTime().Ticks-ne$item.start_ticks){throw 'Recorded VM process identity changed'}
}
Add-Type -TypeDefinition @"
using System; using System.Runtime.InteropServices;
public static class ActivationTestNative {
 [DllImport("user32.dll")] public static extern IntPtr GetForegroundWindow();
 [DllImport("user32.dll")] public static extern short GetAsyncKeyState(int key);
 [DllImport("user32.dll")] public static extern bool IsWindow(IntPtr window);
 [DllImport("user32.dll")] public static extern uint GetWindowThreadProcessId(IntPtr window, out uint process);
 [DllImport("user32.dll")] public static extern IntPtr GetWindowLongPtrW(IntPtr window, int index);
 [DllImport("user32.dll", CharSet=CharSet.Unicode)] public static extern IntPtr GetPropW(IntPtr window, string name);
}
"@
[uint32]$owner=0
$null=[ActivationTestNative]::GetWindowThreadProcessId([IntPtr][long]$s.fixture.hwnd,[ref]$owner)
if($owner-ne$s.fixture.pid){throw 'Fixture HWND was reused'}
if($config.restore){
 $control=Join-Path (Split-Path $s.fixture.exe) 'tabs-control.exe'
 $null=& $control restore $s.fixture.hwnd
 if($LASTEXITCODE-ne0){throw 'Fixture restore failed'}
 if([ActivationTestNative]::GetForegroundWindow().ToInt64()-ne$s.fixture.hwnd){throw 'Fixture is not foreground before the test'}
}
function Read-Log([string]$Path){return (Get-Content -LiteralPath $Path -Raw).ToString()}
function Rows([string]$Text){$lines=$Text-split"`n";for($i=0;$i-lt$lines.Count;$i++){if(-not$lines[$i].Trim()){continue};try{$lines[$i]|ConvertFrom-Json -ErrorAction Stop}catch{if($i-lt$lines.Count-1){throw}}}}
$watcher=[IO.FileSystemWatcher]::new((Split-Path $s.source_log),(Split-Path $s.source_log -Leaf));$watcher.EnableRaisingEvents=$true
try{
 $deadline=[DateTime]::UtcNow.AddSeconds(15)
 while($true){
  $sourceText=Read-Log $s.source_log;$sourceRows=@(Rows $sourceText)
  if($config.after_rows-lt0-or@($sourceRows|Select-Object -Skip $config.after_rows|Where-Object event -eq 'detach_complete').Count){break}
  $left=[int]($deadline-[DateTime]::UtcNow).TotalMilliseconds
  if($left-le0){throw 'No fresh detach_complete; sources retained for inspection'}
  $null=$watcher.WaitForChanged([IO.WatcherChangeTypes]::All,$left)
 }
}finally{$watcher.Dispose()}
$panelChecks=@()
if($config.after_rows-ge0){
 foreach($a in @($sourceRows|Select-Object -Skip $config.after_rows|Where-Object{$_.event-eq'panel_activation_lease'-and$_.action-eq'acquire'})){
  $h=[IntPtr][long]$a.panel.hwnd;$exists=[ActivationTestNative]::IsWindow($h)
  $marker=if($exists){[ActivationTestNative]::GetPropW($h,'AnyRemote.ShellPreview.NoActivateLease.{53E523D2-45D3-41CD-93AC-140F4C30F188}').ToInt64()}else{0}
  $style=if($exists){[ActivationTestNative]::GetWindowLongPtrW($h,-20).ToInt64()}else{0}
  $panelChecks+=@{hwnd=$a.panel.hwnd;cookie=$a.lease_cookie;exists=$exists;marker=$marker;style=$style
    style_restored=((-not$exists)-or(($style-band0x08000000)-eq([long]$a.detail.original_style-band0x08000000)))}
 }
}
@{source=$sourceText;fixture=(Read-Log $s.fixture.log);source_rows=$sourceRows.Count;panel_checks=$panelChecks
 foreground=[ActivationTestNative]::GetForegroundWindow().ToInt64();left_down=([ActivationTestNative]::GetAsyncKeyState(1)-band0x8000)-ne0}|ConvertTo-Json -Depth 15 -Compress
'@
    $result = & $interactive -SessionId 1 -Script $script.Replace('__PAYLOAD__', $payload) -TimeoutSeconds 40
    return $result | ConvertFrom-Json
}

function Invoke-Probe([string]$Directory, [string[]]$Extra = @()) {
    $null = New-Item -ItemType Directory -Path $Directory
    $start = [Diagnostics.ProcessStartInfo]::new($binary)
    $start.UseShellExecute = $false
    $start.CreateNoWindow = $true
    $start.RedirectStandardError = $true
    foreach ($argument in @('probe', '--connect', $preview.connect, '--cert', $preview.certificate,
        '--token-file', $preview.token_file, '--out', $Directory, '--observe-ms', '750') + $Extra) {
        $start.ArgumentList.Add($argument)
    }
    $process = [Diagnostics.Process]::Start($start)
    $stderr = $process.StandardError.ReadToEndAsync()
    try {
        if (-not $process.WaitForExit(30000)) {
            # Killing this headless diagnostic closes QUIC; source owns input release.
            $process.Kill(); $process.WaitForExit()
            throw 'Headless probe timed out; inspect source cleanup before another case'
        }
        return $process.ExitCode
    } finally {
        [IO.File]::WriteAllText("$Directory/probe.stderr", $stderr.GetAwaiter().GetResult())
        $process.Dispose()
    }
}

try {
    $beforeGeometry = Get-GuestSnapshot -Restore
    $geometryExit = Invoke-Probe "$Out/geometry"
    $null = Get-GuestSnapshot -AfterSourceRows $beforeGeometry.source_rows
    if ($geometryExit -ne 0) { throw "Geometry probe failed; see $Out/geometry/probe.stderr" }
    $geometry = Get-Content -LiteralPath "$Out/geometry/frame.json" -Raw | ConvertFrom-Json
    if ($geometry.width -ne 1300 -or $geometry.height -notin @(315,316) -or
        $geometry.surface.class_name -cne 'XamlExplorerHostIslandWindow') {
        throw "Unverified preview geometry $($geometry.width)x$($geometry.height); no click submitted"
    }
    $rows = @(Read-Rows $beforeGeometry.fixture)
    if (@($rows | Where-Object { $_.kind -in @('oracle_reorder','source_close') }).Count) {
        throw 'This coordinate fixture requires its original three-tab order; start a fresh fixture explicitly'
    }
    $cases = @(
        @{name='01-red';mode='select';x=215;y=190;expected_index=0;expected_tab=$fixture.tabs[0]},
        @{name='02-green';mode='select';x=650;y=190;expected_index=1;expected_tab=$fixture.tabs[1]},
        @{name='03-blue';mode='select';x=1080;y=190;expected_index=2;expected_tab=$fixture.tabs[2]},
        @{name='04-close-cancel';mode='close-cancel';x=1246;y=54},
        @{name='05-held-disconnect';mode='disconnect';x=650;y=190}
    )
    foreach ($case in $cases) {
        $before = Get-GuestSnapshot -Restore
        $directory = Join-Path $Out $case.name
        $extra = @('--click', [string]$case.x, [string]$case.y,
            '--expected-size', [string]$geometry.width, [string]$geometry.height, '--hold-ms', '250')
        if ($case.mode -eq 'close-cancel') { $extra += '--drag-out' }
        if ($case.mode -eq 'disconnect') { $extra += '--disconnect-held' }
        $case.exit_code = Invoke-Probe $directory $extra
        Save-Json "$directory/case.json" $case
        Save-Json "$directory/before.json" $before
        $after = Get-GuestSnapshot -AfterSourceRows $before.source_rows
        Save-Json "$directory/after.json" $after
        $oldSource = @(Read-Rows $before.source); $newSource = @(Read-Rows $after.source)
        $oldFixture = @(Read-Rows $before.fixture); $newFixture = @(Read-Rows $after.fixture)
        if ($newSource.Count -lt $oldSource.Count -or $newFixture.Count -lt $oldFixture.Count) { throw 'Evidence logs were truncated during this case' }
        $newSource | Select-Object -Skip $oldSource.Count | ForEach-Object { $_ | ConvertTo-Json -Depth 25 -Compress } | Set-Content "$directory/source.jsonl"
        $newFixture | Select-Object -Skip $oldFixture.Count | ForEach-Object { $_ | ConvertTo-Json -Depth 25 -Compress } | Set-Content "$directory/fixture.jsonl"
        $report = New-CaseReport $directory
        Write-Host "$($case.name): passed=$($report.passed); evidence=$directory"
        if (-not $report.passed) { throw "Case failed; sources retained for inspection. See $directory/report.json" }
    }
    Write-Report
} finally {
    $env:ANYREMOTE_LAB_CONFIG = $previousConfiguration
}
