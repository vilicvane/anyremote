[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)]
    [string] $OutDirectory,
    [switch] $UserConfirmedSequence
)

# This guard intentionally precedes filesystem operations and process creation.
if (-not $UserConfirmedSequence) {
    throw 'Explicit advance confirmation is required for the manual lock/unlock sequence and at most seven non-text F24 pairs, including at most three while locked.'
}
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

function Normalize-Path([string] $Path) {
    if ($Path.StartsWith('\\?\')) { $Path = $Path.Substring(4) }
    return [IO.Path]::GetFullPath($Path).TrimEnd('\', '/')
}

function Assert-NoReparsePoint([string] $Path, [string] $Boundary) {
    $current = [IO.DirectoryInfo]::new($Path)
    while ($null -ne $current) {
        if ($current.Exists -and ($current.Attributes -band [IO.FileAttributes]::ReparsePoint)) {
            throw "Reparse point is not allowed in the experiment output path: $($current.FullName)"
        }
        if ($current.FullName.Equals($Boundary, [StringComparison]::OrdinalIgnoreCase)) { return }
        $current = $current.Parent
    }
    throw 'Output path did not reach the expected artifacts directory.'
}

function Save-Report([string] $Path, $Value) {
    [IO.File]::WriteAllText($Path, ($Value | ConvertTo-Json -Depth 16), [Text.UTF8Encoding]::new($false))
}

function Exception-Evidence($Record) {
    return [ordered]@{
        type = $Record.Exception.GetType().FullName
        message = $Record.Exception.Message
        detail = $Record.Exception.ToString()
        fully_qualified_error_id = $Record.FullyQualifiedErrorId
    }
}

# Uses only the already retained Process object. Never resolves a PID or a name
# during cleanup, and never kills a process tree.
function Stop-OwnedProcess([Diagnostics.Process] $Process, $State) {
    try {
        $State.exited_before_cleanup = $Process.HasExited
        if (-not $Process.HasExited) {
            $State.kill_requested = $true
            $Process.Kill()
        }
        $State.exit_confirmed = $Process.WaitForExit(2000)
        if ($State.exit_confirmed) { $State.exit_code = $Process.ExitCode }
    } catch {
        $State.error = Exception-Evidence $_
    }
}

$repo = Normalize-Path (Join-Path $PSScriptRoot '..')
$artifacts = Normalize-Path (Join-Path $repo 'artifacts')
$out = if ([IO.Path]::IsPathRooted($OutDirectory)) {
    Normalize-Path $OutDirectory
} else {
    Normalize-Path (Join-Path $repo $OutDirectory)
}
if (-not $out.StartsWith($artifacts + '\', [StringComparison]::OrdinalIgnoreCase)) {
    throw 'OutDirectory must be a new child directory under this repository artifacts directory.'
}
if ($out.IndexOfAny([char[]]@('"', "`r", "`n", [char]0)) -ge 0) { throw 'Invalid output path characters.' }
Assert-NoReparsePoint $out $artifacts
if ([IO.Directory]::Exists($out) -or [IO.File]::Exists($out)) { throw "Output directory must never be reused: $out" }

$probeExe = Join-Path $repo 'target\debug\anyremote-probe.exe'
$fixtureExe = Join-Path $repo 'target\debug\anyremote-fixture.exe'
foreach ($binary in @($probeExe, $fixtureExe)) {
    if (-not [IO.File]::Exists($binary)) { throw "Build the experiment binaries first: $binary" }
}
$identity = [Security.Principal.WindowsIdentity]::GetCurrent()
try {
    $principal = [Security.Principal.WindowsPrincipal]::new($identity)
    if ($principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
        throw 'Run the lock-input experiment from the ordinary, unelevated user session.'
    }
} finally { $identity.Dispose() }
$caller = [Diagnostics.Process]::GetCurrentProcess()
try { $sessionId = $caller.SessionId } finally { $caller.Dispose() }
if ($sessionId -eq 0) { throw 'The experiment requires the interactive user session.' }

[void][IO.Directory]::CreateDirectory($out)
Assert-NoReparsePoint $out $artifacts
$evidence = Join-Path $out 'evidence'
$fixtureState = Join-Path $evidence 'fixture-state.json'
$stdout = Join-Path $out 'stdout.log'
$stderr = Join-Path $out 'stderr.log'
$reportPath = Join-Path $out 'orchestration.json'
$report = [ordered]@{
    started_utc = [DateTime]::UtcNow.ToString('o')
    user_confirmed_sequence = $true
    instructions = 'Click the fixture and wait for READY at the top. If Windows Hello face unlock is enabled, temporarily cover the camera before Win+L. Remain locked for at least 25 seconds; F24 may switch to the sign-in page. Unlock manually, then click the original fixture window. Relocking resumes only the remaining input budget.'
    input_limit = 'At most seven paired non-text F24 inputs in total, at most three while locked.'
    out_directory = $out
    evidence_directory = $evidence
    stdout_file = $stdout
    stderr_file = $stderr
    session_id = $sessionId
    rust_deadline_seconds = 120
    watchdog_seconds = 180
    termination_confirmation_seconds_per_process = 2
    watchdog_fired = $false
    fixture_handle_verified = $false
    fixture_state_read_errors = 0
    probe_cleanup = [ordered]@{ kill_requested = $false; exit_confirmed = $false }
    fixture_cleanup = [ordered]@{ kill_requested = $false; exit_confirmed = $false }
    cleanup_errors = @()
    automatic_input_verified = $false
}
$probe = $null
$fixture = $null
$fixtureOpenAttempted = $false
$failure = $null
$watch = [Diagnostics.Stopwatch]::StartNew()

try {
    Save-Report $reportPath $report
    Write-Host $report.instructions
    Write-Host 'The probe sends at most 7 paired, non-text F24 inputs in total, including at most 3 while locked. It does not lock, unlock, elevate, or change settings.'
    # Rust must create evidence itself. The wrapper writes only in the parent.
    if (Test-Path -LiteralPath $evidence) { throw 'Rust evidence directory unexpectedly already exists.' }
    $arguments = 'lock-input --seconds 120 --out "{0}" --allow-input' -f $evidence
    $report.arguments = $arguments
    $probe = Start-Process -FilePath $probeExe -ArgumentList $arguments -WorkingDirectory $repo -WindowStyle Hidden -PassThru -RedirectStandardOutput $stdout -RedirectStandardError $stderr
    $null = $probe.Handle
    $report.probe_pid = $probe.Id
    $report.probe_session_id = $probe.SessionId
    $report.probe_started_utc = $probe.StartTime.ToUniversalTime().ToString('o')
    if ($probe.SessionId -ne $sessionId) { throw 'The probe is not in the original user session.' }
    Save-Report $reportPath $report

    while ($true) {
        if (-not $fixtureOpenAttempted -and [IO.File]::Exists($fixtureState)) {
            $state = $null
            try {
                $state = [IO.File]::ReadAllText($fixtureState) | ConvertFrom-Json
            } catch {
                $report.fixture_state_read_errors++
                $report.last_fixture_state_read_error = Exception-Evidence $_
            }
            if ($null -ne $state) {
                $fixtureOpenAttempted = $true
                if ($null -eq $state.PSObject.Properties['pid'] -or [long]$state.pid -le 0 -or [long]$state.pid -gt [int]::MaxValue) {
                    throw 'Fixture state has no valid process ID; no fixture process will be guessed.'
                }
                $fixturePid = [int]$state.pid
                $report.fixture_state_pid = $fixturePid
                $candidate = $null
                try {
                    $candidate = [Diagnostics.Process]::GetProcessById($fixturePid)
                    # Open and keep the handle before identity queries, so this
                    # object cannot silently become a later process with that PID.
                    $null = $candidate.Handle
                    if ($candidate.HasExited) { throw 'The fixture exited before its identity could be verified.' }
                    if ($candidate.ProcessName -cne 'anyremote-fixture') { throw 'Fixture PID has an unexpected process name.' }
                    if ($candidate.SessionId -ne $probe.SessionId) { throw 'Fixture and probe sessions do not match.' }
                    if ((Normalize-Path $candidate.MainModule.FileName) -ne (Normalize-Path $fixtureExe)) { throw 'Fixture executable path does not match this checkout.' }
                    if ($candidate.StartTime -lt $probe.StartTime) { throw 'Fixture process predates this probe.' }
                    $report.fixture_identity = [ordered]@{
                        pid = $candidate.Id
                        name = $candidate.ProcessName
                        session_id = $candidate.SessionId
                        executable = $candidate.MainModule.FileName
                        started_utc = $candidate.StartTime.ToUniversalTime().ToString('o')
                    }
                    $fixture = $candidate
                    $candidate = $null
                    $report.fixture_handle_verified = $true
                    Save-Report $reportPath $report
                } catch {
                    $report.fixture_verification_error = Exception-Evidence $_
                    throw
                } finally {
                    if ($null -ne $candidate) { $candidate.Dispose() }
                }
            }
        }

        if ($probe.HasExited) {
            $report.probe_exit_code = $probe.ExitCode
            $report.probe_exit_observed_utc = [DateTime]::UtcNow.ToString('o')
            break
        }
        if ($watch.Elapsed.TotalSeconds -ge 180) {
            $report.watchdog_fired = $true
            throw 'The 180-second watchdog expired; cleanup will terminate only retained, verified process handles.'
        }
        Start-Sleep -Milliseconds 200
    }

    if ($null -ne $fixture) {
        $remainingMs = [Math]::Max(0, [Math]::Min(5000, 180000 - [int]$watch.Elapsed.TotalMilliseconds))
        $report.fixture_exited_after_probe = $fixture.WaitForExit($remainingMs)
        if (-not $report.fixture_exited_after_probe) { throw 'Fixture did not exit after the probe; cleanup will terminate the retained fixture handle.' }
    } else {
        $report.fixture_exit_unverified = $true
        throw 'No verified fixture process handle was obtained; fixture exit cannot be confirmed and no process will be guessed.'
    }
    if ($report.probe_exit_code -ne 0) { throw "The Rust probe exited with code $($report.probe_exit_code)." }
} catch {
    $failure = $_
    $report.error = Exception-Evidence $_
} finally {
    if ($null -ne $probe) { Stop-OwnedProcess $probe $report.probe_cleanup }
    if ($null -ne $fixture) {
        Stop-OwnedProcess $fixture $report.fixture_cleanup
    } else {
        $report.fixture_cleanup.reason = 'No verified retained fixture handle; did not search for or kill a process.'
    }
    if ($null -ne $probe -and -not $report.probe_cleanup.exit_confirmed) { $report.cleanup_errors += 'Probe exit was not confirmed.' }
    if ($null -ne $fixture -and -not $report.fixture_cleanup.exit_confirmed) { $report.cleanup_errors += 'Fixture exit was not confirmed.' }
    $report.finished_utc = [DateTime]::UtcNow.ToString('o')
    $report.elapsed_ms = [Math]::Round($watch.Elapsed.TotalMilliseconds)
    $watch.Stop()
    try { Save-Report $reportPath $report } finally {
        if ($null -ne $fixture) { $fixture.Dispose() }
        if ($null -ne $probe) { $probe.Dispose() }
    }
}

Write-Output $reportPath
if ($null -ne $failure) { throw $failure }
if ($report.cleanup_errors.Count -gt 0) { throw 'Process cleanup was incomplete; inspect orchestration.json.' }
