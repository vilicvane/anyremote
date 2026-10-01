[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)]
    [string] $OutDirectory,
    [ValidateSet('InspectThenCancel', 'ApproveFixedProbe')]
    [string] $Action = 'InspectThenCancel',
    [switch] $UserConfirmedSequence
)

# Do not run until the user has confirmed the complete sequence for this Action.
# First prompt: approve the bootstrap. Second prompt: do not touch it; the helper
# performs only the selected action. If still visible after 45 seconds, choose No.
if (-not $UserConfirmedSequence) {
    throw "Explicit advance confirmation is required for $Action. Pass -UserConfirmedSequence only after the user confirms this action's two-prompt sequence."
}
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

function Get-ProbePlan {
    param([ValidateSet('InspectThenCancel', 'ApproveFixedProbe')][string] $Mode)
    if ($Mode -eq 'ApproveFixedProbe') {
        return [pscustomobject]@{
            action = 'ApproveFixedProbe'
            helper_command = 'approve_fixed_probe'
            approval_expected = $true
            second_prompt = 'Do not touch target prompt; helper verifies and approves only the fixed read-only diagnostic target, which records its token and exits.'
        }
    }
    return [pscustomobject]@{
        action = 'InspectThenCancel'
        helper_command = 'inspect_then_cancel'
        approval_expected = $false
        second_prompt = 'Do not touch target prompt; helper inspects details and attempts one cancellation.'
    }
}

function Write-JsonFile([string] $Path, $Value) {
    [IO.File]::WriteAllText($Path, ($Value | ConvertTo-Json -Depth 32), [Text.UTF8Encoding]::new($false))
}

function Get-ExceptionEvidence($Record) {
    $chain = @()
    $exception = $Record.Exception
    for ($depth = 0; $null -ne $exception -and $depth -lt 16; $depth++) {
        $native = $null
        if ($null -ne $exception.PSObject.Properties['NativeErrorCode']) {
            $native = $exception.NativeErrorCode
        }
        $chain += [ordered]@{
            type = $exception.GetType().FullName
            message = $exception.Message
            hresult = ('0x{0:X8}' -f $exception.HResult)
            native_error_code = $native
        }
        $exception = $exception.InnerException
    }
    return [ordered]@{
        fully_qualified_error_id = $Record.FullyQualifiedErrorId
        category = [string]$Record.CategoryInfo
        exception_chain = $chain
        native_error_1223_observed = @($chain | Where-Object { $_.native_error_code -eq 1223 }).Count -gt 0
    }
}

function Read-JsonFile([string] $Path) {
    if (-not [IO.File]::Exists($Path)) { return $null }
    return ([IO.File]::ReadAllText($Path) | ConvertFrom-Json)
}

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

$bootstrapExe = Join-Path $repo 'target\debug\anyremote-uac.exe'
$sourceTarget = Join-Path $repo 'target\debug\anyremote-uac-target.exe'
foreach ($binary in @($bootstrapExe, $sourceTarget)) {
    if (-not [IO.File]::Exists($binary)) { throw "Build the experiment binaries first: $binary" }
}
$identity = [Security.Principal.WindowsIdentity]::GetCurrent()
try {
    $principal = [Security.Principal.WindowsPrincipal]::new($identity)
    if ($principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
        throw 'Run this orchestration script from the ordinary, unelevated user session so both UAC prompts are meaningful.'
    }
} finally { $identity.Dispose() }
$sessionId = [Diagnostics.Process]::GetCurrentProcess().SessionId
if ($sessionId -eq 0) { throw 'The experiment requires the interactive user session.' }
$targetHash = (Get-FileHash -LiteralPath $sourceTarget -Algorithm SHA256).Hash
[void][IO.Directory]::CreateDirectory($out)
Assert-NoReparsePoint $out $artifacts

$reportPath = Join-Path $out 'orchestration.json'
$plan = Get-ProbePlan $Action
$report = [ordered]@{
    started_utc = [DateTime]::UtcNow.ToString('o')
    user_confirmed_sequence = $true
    action = $plan.action
    helper_command = $plan.helper_command
    target_approval_expected = $plan.approval_expected
    sequence = @('Approve bootstrap prompt manually.', $plan.second_prompt, 'If target prompt remains after 45 seconds, choose No manually.')
    inbox = $out
    session_id = $sessionId
    expected_target_sha256 = $targetHash
    bootstrap_maximum_seconds = 240
    watcher_maximum_seconds = 90
    automatic_control_verified = $false
    cleanup_errors = @()
}
$bootstrapProcess = $null
$targetProcess = $null
$watcher = $null
$stage = $null
$failure = $null

try {
    Write-Host ("Prompt 1: approve only the anyremote-uac bootstrap setup. Prompt 2: {0} If still visible after 45 seconds, choose No." -f $plan.second_prompt)
    $arguments = 'bootstrap --out "{0}" --session {1} --seconds 240 --target-sha256 {2}' -f $out, $sessionId, $targetHash
    if ($plan.approval_expected) { $arguments += ' --allow-fixed-probe-approval' }
    try {
        $bootstrapProcess = Start-Process -FilePath $bootstrapExe -ArgumentList $arguments -Verb RunAs -PassThru -WindowStyle Hidden
        $report.bootstrap_pid = $bootstrapProcess.Id
    } catch {
        $report.bootstrap_launch_error = Get-ExceptionEvidence $_
        throw
    }
    $readyDeadline = [DateTime]::UtcNow.AddSeconds(30)
    $programData = Normalize-Path ([Environment]::GetFolderPath([Environment+SpecialFolder]::CommonApplicationData))
    while ([DateTime]::UtcNow -lt $readyDeadline) {
        foreach ($candidate in @(Get-ChildItem -LiteralPath $programData -Directory -Filter "AnyRemoteUacProbe-$($bootstrapProcess.Id)-*")) {
            if ($candidate.Attributes -band [IO.FileAttributes]::ReparsePoint) { continue }
            $state = Read-JsonFile (Join-Path $candidate.FullName 'bootstrap.json')
            if ($null -eq $state -or (Normalize-Path $state.inbox) -ne $out) { continue }
            if ($state.expected_target_sha256 -ne $targetHash) { throw 'Staged experiment has an unexpected target hash.' }
            $stage = $candidate.FullName
            $report.protected_stage = $stage
            $ready = Read-JsonFile (Join-Path $stage 'helper-ready.json')
            if ($null -ne $ready -and $ready.ready -eq $true) { break }
        }
        if ($null -ne $stage -and [IO.File]::Exists((Join-Path $stage 'helper-ready.json'))) { break }
        if ($bootstrapProcess.HasExited) { throw 'Bootstrap exited before helper readiness.' }
        Start-Sleep -Milliseconds 100
    }
    if ($null -eq $stage -or -not [IO.File]::Exists((Join-Path $stage 'helper-ready.json'))) { throw 'Helper did not become ready within 30 seconds.' }
    $ready = Read-JsonFile (Join-Path $stage 'helper-ready.json')
    if ($ready.ready -ne $true -or $ready.environment.process_session.id -ne $sessionId -or $ready.environment.process_token.integrity.name -ne 'system' -or $ready.environment.thread_desktop.name -ne 'Winlogon') {
        throw 'Helper readiness did not confirm the intended session, SYSTEM integrity and Winlogon desktop.'
    }
    $state = Read-JsonFile (Join-Path $stage 'bootstrap.json')
    if ($null -eq $state -or -not $state.PSObject.Properties['allow_fixed_probe_approval'] -or $state.allow_fixed_probe_approval -isnot [bool] -or $state.allow_fixed_probe_approval -ne $plan.approval_expected) {
        throw 'Protected bootstrap approval permission does not match the user-confirmed action.'
    }
    $report.protected_bootstrap_approval_permission = $state.allow_fixed_probe_approval
    $protectedTarget = Join-Path $stage 'anyremote-uac-target.exe'
    if ((Get-FileHash -LiteralPath $protectedTarget -Algorithm SHA256).Hash -ne $targetHash) { throw 'Protected target hash does not match.' }
    # Bootstrap requires an empty inbox. Even Start-Process returning does not
    # prove that check has run; publish our first file only after helper readiness.
    Write-JsonFile $reportPath $report
    $baseline = @(Get-ChildItem -LiteralPath $stage -Directory -Filter 'consent-*' | ForEach-Object Name)

    $watcherConfig = [pscustomobject]@{ Stage = $stage; Inbox = $out; Baseline = $baseline; HelperCommand = $plan.helper_command }
    $watcher = Start-Job -Name ('AnyRemoteUac-' + [Guid]::NewGuid().ToString('N')) -ArgumentList $watcherConfig -ScriptBlock {
        param($Config)
        $Stage = $Config.Stage
        $Inbox = $Config.Inbox
        $Baseline = @($Config.Baseline)
        $HelperCommand = $Config.HelperCommand
        $ErrorActionPreference = 'Stop'
        function Publish-Json([string] $Name, $Value) {
            $destination = Join-Path $Inbox $Name
            $temporary = Join-Path $Inbox ($Name + '.' + [Guid]::NewGuid().ToString('N') + '.tmp')
            try {
                [IO.File]::WriteAllText($temporary, ($Value | ConvertTo-Json -Depth 16), [Text.UTF8Encoding]::new($false))
                [IO.File]::Move($temporary, $destination)
            } finally {
                if ([IO.File]::Exists($temporary)) { [IO.File]::Delete($temporary) }
            }
        }
        function Program-Names($Node) {
            if ($null -eq $Node) { return }
            if ($Node.automation_id -ceq 'ProgramName') { [string]$Node.name }
            foreach ($child in @($Node.children)) { Program-Names $child }
        }
        try {
            if ($HelperCommand -cnotin @('inspect_then_cancel', 'approve_fixed_probe')) { throw 'Unsupported fixed helper command.' }
            Publish-Json 'watcher-ready.json' ([ordered]@{ ready = $true; process_id = $PID; action = $HelperCommand; utc = [DateTime]::UtcNow.ToString('o'); maximum_seconds = 90 })
            $deadline = [DateTime]::UtcNow.AddSeconds(90)
            while ([DateTime]::UtcNow -lt $deadline -and -not [IO.File]::Exists((Join-Path $Inbox 'stop'))) {
                $matches = @()
                foreach ($directory in @(Get-ChildItem -LiteralPath $Stage -Directory -Filter 'consent-*')) {
                    if ($Baseline -contains $directory.Name) { continue }
                    $path = Join-Path $directory.FullName 'prompt.json'
                    if (-not [IO.File]::Exists($path)) { continue }
                    $prompt = [IO.File]::ReadAllText($path) | ConvertFrom-Json
                    if ($prompt.uia.complete -ne $true -or $prompt.uia.truncated -eq $true) { continue }
                    if ($prompt.uia.process_image -ne (Join-Path $env:windir 'System32\consent.exe')) { continue }
                    if ($prompt.expected_consent_pid -ne $prompt.uia.expected_pid -or $prompt.expected_consent_pid -ne $prompt.uia.root.process_id) { continue }
                    $names = @(Program-Names $prompt.uia.root)
                    if ($names.Count -ne 1 -or $names[0] -cne 'anyremote-uac-target.exe') { continue }
                    $matches += $prompt
                }
                if ($matches.Count -gt 1) { throw 'Multiple matching new prompts appeared; no input was requested.' }
                if ($matches.Count -eq 1) {
                    $consentPid = [uint32]$matches[0].expected_consent_pid
                    Publish-Json 'command.json' ([ordered]@{ action = $HelperCommand; expected_pid = $consentPid })
                    Publish-Json 'watcher-result.json' ([ordered]@{ command_published = $true; expected_pid = $consentPid; action = $HelperCommand; utc = [DateTime]::UtcNow.ToString('o') })
                    return
                }
                Start-Sleep -Milliseconds 100
            }
            Publish-Json 'watcher-result.json' ([ordered]@{ command_published = $false; reason = 'deadline_or_stop'; utc = [DateTime]::UtcNow.ToString('o') })
        } catch {
            Publish-Json 'watcher-result.json' ([ordered]@{ command_published = $false; error = $_.Exception.ToString(); utc = [DateTime]::UtcNow.ToString('o') })
            throw
        }
    }
    $watcherReadyDeadline = [DateTime]::UtcNow.AddSeconds(15)
    while (-not [IO.File]::Exists((Join-Path $out 'watcher-ready.json')) -and [DateTime]::UtcNow -lt $watcherReadyDeadline) {
        if ($watcher.State -in @('Failed', 'Stopped', 'Completed')) { throw 'Watcher exited before it was armed.' }
        Start-Sleep -Milliseconds 100
    }
    if (-not [IO.File]::Exists((Join-Path $out 'watcher-ready.json')) -or $watcher.State -ne 'Running') { throw 'Watcher did not arm within 15 seconds.' }
    $report.watcher_armed_utc = [DateTime]::UtcNow.ToString('o')
    Write-JsonFile $reportPath $report

    # RunAs can block until the secure-desktop prompt is answered. The independent
    # watcher is already armed; no subsequent chat/tool call is needed for input.
    $report.target_launch_started_utc = [DateTime]::UtcNow.ToString('o')
    Write-JsonFile $reportPath $report
    try {
        $targetProcess = Start-Process -FilePath $protectedTarget -WorkingDirectory $stage -Verb RunAs -PassThru -WindowStyle Hidden
        $report.target_launch_returned_process = $true
        $report.target_pid = $targetProcess.Id
        if (-not $plan.approval_expected) { $report.unexpected_target_approval = $true }
    } catch {
        $report.target_launch_returned_process = $false
        $report.target_launch_error = Get-ExceptionEvidence $_
    }
    if ($null -ne $targetProcess) {
        try {
            $report.target_exited_within_5_seconds = $targetProcess.WaitForExit(5000)
            if ($targetProcess.HasExited) { $report.target_exit_code = $targetProcess.ExitCode }
        } catch {
            # A later observation failure must not erase evidence that launch succeeded.
            $report.target_observation_error = Get-ExceptionEvidence $_
        }
    }
    $report.target_launch_finished_utc = [DateTime]::UtcNow.ToString('o')
    $actionDeadline = [DateTime]::UtcNow.AddSeconds(10)
    while ([DateTime]::UtcNow -lt $actionDeadline -and -not [IO.File]::Exists((Join-Path $stage 'action-00.json'))) {
        Start-Sleep -Milliseconds 100
    }
    $report.helper_action = Read-JsonFile (Join-Path $stage 'action-00.json')
    $report.watcher_result = Read-JsonFile (Join-Path $out 'watcher-result.json')
} catch {
    $failure = $_
    $report.error = Get-ExceptionEvidence $_
} finally {
    # Signal only this experiment's helper and stop only the Job object created here.
    try { [IO.File]::WriteAllText((Join-Path $out 'stop'), [DateTime]::UtcNow.ToString('o')) } catch { $report.cleanup_errors += $_.Exception.Message }
    if ($null -ne $watcher) {
        try {
            if ($watcher.State -notin @('Completed', 'Failed', 'Stopped')) { Stop-Job -Job $watcher }
            $report.watcher_job_state = [string]$watcher.State
            $jobErrors = @()
            $jobOutput = @(Receive-Job -Job $watcher -ErrorAction SilentlyContinue -ErrorVariable jobErrors)
            $report.watcher_job_errors = @($jobErrors | ForEach-Object { $_.ToString() })
            $report.watcher_job_output = @($jobOutput | ForEach-Object { $_.ToString() })
            Remove-Job -Job $watcher
        } catch { $report.cleanup_errors += $_.Exception.Message }
    }
    try {
        if ($null -ne $stage) {
            # finished_unix_ms means bootstrap has finished the service phase. Do
            # not wait for bootstrap process exit: it waits for our export marker.
            $finishDeadline = [DateTime]::UtcNow.AddSeconds(60)
            $finished = $false
            do {
                $state = Read-JsonFile (Join-Path $stage 'bootstrap.json')
                if ($null -ne $state -and $state.PSObject.Properties['finished_unix_ms'] -and $state.PSObject.Properties['service_stopped'] -and $state.service_stopped -eq $true) {
                    $finished = $true
                    break
                }
                Start-Sleep -Milliseconds 200
            } while ([DateTime]::UtcNow -lt $finishDeadline)
            $report.service_stop_and_bootstrap_finish_confirmed = $finished
            if (-not $finished) { throw 'Service stop and bootstrap finish were not both confirmed; preserve protected stage and do not publish exported.' }

            $evidence = Join-Path $out 'evidence'
            [void][IO.Directory]::CreateDirectory($evidence)
            $queue = [Collections.Generic.Stack[string]]::new()
            $queue.Push($stage)
            $exported = @()
            while ($queue.Count -gt 0) {
                $directory = $queue.Pop()
                foreach ($entry in [IO.DirectoryInfo]::new($directory).GetFileSystemInfos()) {
                    if ($entry.Attributes -band [IO.FileAttributes]::ReparsePoint) { throw "Refuse evidence reparse point: $($entry.FullName)" }
                    $relative = $entry.FullName.Substring($stage.Length).TrimStart('\')
                    $destination = Join-Path $evidence $relative
                    if ($entry.Attributes -band [IO.FileAttributes]::Directory) {
                        [void][IO.Directory]::CreateDirectory($destination)
                        $queue.Push($entry.FullName)
                    } elseif ($entry.Extension -ine '.exe') {
                        [IO.File]::Copy($entry.FullName, $destination, $false)
                        $hash = (Get-FileHash -LiteralPath $entry.FullName -Algorithm SHA256).Hash
                        if ((Get-FileHash -LiteralPath $destination -Algorithm SHA256).Hash -ne $hash) { throw "Evidence copy hash mismatch: $relative" }
                        $exported += [ordered]@{ path = $relative; bytes = $entry.Length; sha256 = $hash }
                    }
                }
            }
            $report.evidence_directory = $evidence
            $report.exported_files = $exported
            Write-JsonFile $reportPath $report
            [IO.File]::WriteAllText((Join-Path $out 'exported'), [DateTime]::UtcNow.ToString('o'))
            $report.export_acknowledged_utc = [DateTime]::UtcNow.ToString('o')
            $cleanupDeadline = [DateTime]::UtcNow.AddSeconds(15)
            while ([IO.Directory]::Exists($stage) -and [DateTime]::UtcNow -lt $cleanupDeadline) { Start-Sleep -Milliseconds 200 }
            $report.protected_stage_removed = -not [IO.Directory]::Exists($stage)
            if ($null -ne $bootstrapProcess) {
                $report.bootstrap_exited_after_export = $bootstrapProcess.WaitForExit(5000)
                if ($bootstrapProcess.HasExited) { $report.bootstrap_exit_code = $bootstrapProcess.ExitCode }
            }
            $service = Get-Service -Name $state.service_name -ErrorAction SilentlyContinue
            $report.service_registration_absent = $null -eq $service
            if (-not $report.protected_stage_removed) { $report.cleanup_errors += 'Protected stage still exists after export acknowledgment.' }
            if (-not $report.bootstrap_exited_after_export) { $report.cleanup_errors += 'Bootstrap did not exit after export acknowledgment.' }
            if (-not $report.service_registration_absent) { $report.cleanup_errors += 'The temporary service registration is still present.' }
        }
    } catch { $report.cleanup_errors += $_.Exception.Message }
    $report.finished_utc = [DateTime]::UtcNow.ToString('o')
    Write-JsonFile $reportPath $report
    if ($null -ne $targetProcess) { $targetProcess.Dispose() }
    if ($null -ne $bootstrapProcess) { $bootstrapProcess.Dispose() }
}

Write-Output $reportPath
if ($null -ne $failure) { throw $failure }
if ($report.cleanup_errors.Count -gt 0) { throw 'Experiment ended with cleanup errors; inspect orchestration.json and retain the protected evidence directory.' }
