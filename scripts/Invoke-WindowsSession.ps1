#Requires -Version 7.2
<#
.SYNOPSIS
Requests Return, Stop or Recover for a recorded SYSTEM Windows session coordinator.
.DESCRIPTION
Return waits for the original coordinator's confirmed returned event. Stop requires
complete restoration and waits for its exit. Recover invokes the coordinator's
identity-checked journal recovery. No command unregisters a provider or kills an APP.
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory)][ValidateSet('Return', 'Stop', 'Recover')][string]$Action,
    [Parameter(Mandatory)][string]$ControlRecord
)
$ErrorActionPreference = 'Stop'
. "$PSScriptRoot/WindowsSessionRunner.ps1"
Assert-SessionInstallerAdministrator
Initialize-SessionRunnerNative
$recordPath = Get-SessionInstallerPath $ControlRecord
Assert-SessionInstallerProtected $recordPath
$record = Get-Content -LiteralPath $recordPath -Raw | ConvertFrom-Json
$control = Split-Path $recordPath -Parent
$operation = New-SessionRunnerDirectory (Join-Path $control ($Action.ToLowerInvariant() + '-' + [Guid]::NewGuid().ToString('N')))
$watcher = [AnyRemoteSessionWatcher]::new($control)
try {
    $task = Start-SessionRunnerTask $operation $record.coordinator @($Action.ToLowerInvariant(), '--run-directory', $record.run_directory)
    $deadline = [DateTime]::UtcNow.AddSeconds(120)
    while (!(Test-Path -LiteralPath $task.exit)) {
        $remaining = ($deadline - [DateTime]::UtcNow).TotalMilliseconds
        if ($remaining -le 0) { throw "Operation has not completed; evidence retained in $operation" }
        $watcher.Wait([int][Math]::Ceiling($remaining))
    }
    $exit = Get-Content -LiteralPath $task.exit -Raw | ConvertFrom-Json
    if ($null -ne $exit.error -or $exit.exit_code -ne 0) { throw "Operation failed; inspect $operation" }
    Unregister-ScheduledTask -TaskName $task.task -Confirm:$false
    if ($Action -eq 'Return') {
        $null = Wait-SessionRunnerEvent $watcher $record.task 'returned' $deadline
    } elseif ($Action -eq 'Stop') {
        while (!(Test-Path -LiteralPath $record.task.exit)) {
            $remaining = ($deadline - [DateTime]::UtcNow).TotalMilliseconds
            if ($remaining -le 0) { throw 'Stop was requested but original coordinator exit was not observed.' }
            $watcher.Wait([int][Math]::Ceiling($remaining))
        }
        $originalExit = Get-Content -LiteralPath $record.task.exit -Raw | ConvertFrom-Json
        $journal = Get-Content -LiteralPath (Join-Path $record.run_directory 'journal.json') -Raw | ConvertFrom-Json
        if ($journal.phase -ne 'Complete') { throw 'Stop did not preserve complete restoration proofs; inspect the journal.' }
        # After Recover, the helper independently waits for the exact surviving
        # host to exit. The old coordinator's error is historical evidence.
        $confirmed = @(Read-SessionRunnerEvents $task.stdout | Where-Object {
            $_.event -eq 'requested' -and $_.data.operation -eq 'stop' -and $_.data.host_exit_confirmed -eq $true
        }).Count -gt 0
        if (($null -ne $originalExit.error -or $originalExit.exit_code -ne 0) -and !$confirmed) {
            throw 'Neither the coordinator nor this helper confirmed host exit; inspect both operation logs.'
        }
        if (Get-ScheduledTask -TaskName $record.task.task -ErrorAction SilentlyContinue) {
            Unregister-ScheduledTask -TaskName $record.task.task -Confirm:$false
        }
    }
    @{ event = 'completed'; operation = $Action; evidence = $operation;
        original_exit = $(if ($Action -eq 'Stop') { $originalExit } else { $null });
        journal = (Join-Path $record.run_directory 'journal.json') } | ConvertTo-Json
} finally { $watcher.Dispose() }
