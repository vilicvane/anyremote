[CmdletBinding()]
param([switch] $Worker)

# Exercise AST-selected functions and the final cleanup restart branch.
# The source script's parameter block, guards, registration, and native interop are
# never evaluated. All service, registry, WTS, and evidence operations below
# are in-memory fakes. The default invocation uses a fresh PowerShell process.
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
if ($PSVersionTable.PSEdition -ne 'Core') { throw 'Run these isolated tests with PowerShell 7.' }

if (-not $Worker) {
    $executable = [Diagnostics.Process]::GetCurrentProcess().MainModule.FileName
    & $executable -NoLogo -NoProfile -NonInteractive -File $PSCommandPath -Worker
    if ($LASTEXITCODE -ne 0) { throw "Isolated recovery tests failed with exit code $LASTEXITCODE." }
    return
}

class FakeRdsProcess {
    [bool] $HasExited = $false
    [bool] $Disposed = $false
    [void] Dispose() { $this.Disposed = $true }
}

class FakeRdsService {
    static [hashtable] $All = @{}
    static [Collections.Generic.List[string]] $Calls = [Collections.Generic.List[string]]::new()
    static [uint32] $HostProcessId = 98765
    static [FakeRdsProcess] $HeldProcess
    static [uint32] $UmRdpStartType = 3
    [string] $Name
    [string] $Status
    [FakeRdsService[]] $DependentServices = @()
    [int] $StartFailures = 0
    [int] $StopFailures = 0
    [bool] $AutomaticReplacement = $false
    [bool] $AutomaticReplacementOnStartRace = $false

    FakeRdsService([string] $Name, [string] $Status) {
        $this.Name = $Name
        $this.Status = $Status
    }
    [void] Start() {
        [FakeRdsService]::Calls.Add("start:$($this.Name)")
        if ($this.Name -eq 'UmRdpService' -and [FakeRdsService]::UmRdpStartType -eq 4) { throw 'Simulated ERROR_SERVICE_DISABLED.' }
        if ($this.StartFailures -gt 0) {
            $this.StartFailures--
            $this.Status = 'Stopped'
            throw "Simulated Start failure: $($this.Name)"
        }
        if ($this.Name -eq 'TermService' -and $this.AutomaticReplacementOnStartRace) {
            [FakeRdsService]::HostProcessId++
            $this.Status = 'Running'
            throw [ComponentModel.Win32Exception]::new(1056)
        }
        $this.Status = 'Running'
    }
    [void] Stop([bool] $StopDependents) {
        [FakeRdsService]::Calls.Add("stop:$($this.Name)")
        if ($StopDependents) { throw 'Implicit recursive Stop is forbidden in this test.' }
        if ($this.StopFailures -gt 0) { $this.StopFailures--; throw "Simulated Stop failure: $($this.Name)" }
        foreach ($dependent in $this.DependentServices) {
            if ($dependent.Status -ne 'Stopped') { throw "Dependent still running: $($dependent.Name)" }
        }
        if ($this.Name -eq 'TermService' -and $null -ne [FakeRdsService]::HeldProcess) { [FakeRdsService]::HeldProcess.HasExited = $true }
        if ($this.AutomaticReplacement -and ($this.Name -ne 'UmRdpService' -or [FakeRdsService]::UmRdpStartType -ne 4)) {
            if ($this.Name -eq 'TermService') { [FakeRdsService]::HostProcessId++ }
            $this.Status = 'Running'
        } else { $this.Status = 'Stopped' }
    }
    [void] Refresh() {}
    [void] WaitForStatus([object] $Expected, [TimeSpan] $Timeout) {
        if ($Timeout.TotalSeconds -le 0 -or $Timeout.TotalSeconds -gt 30) { throw 'Unexpected wait bound.' }
        if ($this.Status -ne [string]$Expected) { throw "Simulated wait failure: $($this.Name)" }
    }
}

# This type deliberately has no P/Invoke declarations or operating-system calls.
class AnyRemoteRdsProbeNative {
    static [int] $ConsoleSessionId
    static [int] $WtsQueries = 0
    static [int] $WtsQueriesWhileStopped = 0
    static [uint32] WTSGetActiveConsoleSessionId() {
        return [uint32][AnyRemoteRdsProbeNative]::ConsoleSessionId
    }
    static [object] Service() {
        $states = @{ Stopped = 1; Running = 4; Paused = 7 }
        $status = [FakeRdsService]::All['TermService'].Status
        return [pscustomobject]@{
            State = $states[$status]
            ProcessId = $(if ($status -eq 'Stopped') { 0 } else { [FakeRdsService]::HostProcessId })
            Win32Exit = 0
        }
    }
    static [object[]] Sessions() {
        [AnyRemoteRdsProbeNative]::WtsQueries++
        [FakeRdsService]::Calls.Add('wts:sessions')
        if ([FakeRdsService]::All['TermService'].Status -ne 'Running') {
            [AnyRemoteRdsProbeNative]::WtsQueriesWhileStopped++
            throw 'Simulated WTS failure: TermService is stopped.'
        }
        return @([pscustomobject]@{
            Id = [AnyRemoteRdsProbeNative]::ConsoleSessionId
            State = 0; Protocol = 0; HasUser = $true
        })
    }
}

function Get-Service([string] $Name) {
    if (-not [FakeRdsService]::All.ContainsKey($Name)) { throw "Unknown fake service: $Name" }
    return [FakeRdsService]::All[$Name]
}
function Open-ProbeServiceProcess([int] $ProcessId) {
    if ($ProcessId -ne [FakeRdsService]::HostProcessId) { throw 'Unexpected fake process ID.' }
    [FakeRdsService]::HeldProcess = [FakeRdsProcess]::new()
    return [FakeRdsService]::HeldProcess
}
function Get-ItemProperty([string] $LiteralPath) {
    if ($LiteralPath -ne 'HKLM:\SYSTEM\CurrentControlSet\Services\TermService') {
        throw "Unexpected fake registry query: $LiteralPath"
    }
    return [pscustomobject]@{ Start = 3; ServiceSidType = 1 }
}
function Save-Manifest { $script:ManifestSaves++ }
function Assert-LabServiceScope {
    if (-not $script:FakeLabAllowed) { throw 'Simulated non-lab guest refusal.' }
}
function Get-LabUmRdpConfig {
    [FakeRdsService]::Calls.Add('config:read:UmRdpService')
    return [pscustomobject]@{ StartType = [FakeRdsService]::UmRdpStartType; DelayedAutoStart = $script:FakeDelayedAuto }
}
function Set-LabUmRdpStartType([uint32] $StartType) {
    [FakeRdsService]::Calls.Add("config:set:UmRdpService:$StartType")
    if ($StartType -eq 4 -and (-not $script:Manifest.lab_umrdp_restore.pending -or $script:ManifestSaves -lt 2)) {
        throw 'Configuration mutation preceded saved restoration intent.'
    }
    if ($StartType -ne 4 -and $script:FakeRestoreFailures -gt 0) { $script:FakeRestoreFailures--; throw 'Simulated configuration restore failure.' }
    [FakeRdsService]::UmRdpStartType = $StartType
}
function Write-Evidence([string] $Event, $Detail) {
    $script:Events.Add([pscustomobject]@{ event = $Event; detail = $Detail })
}
function Assert-Test([bool] $Condition, [string] $Message) {
    if (-not $Condition) { throw $Message }
}
function Reset-Fakes([string] $TermStatus, [string[]] $DependentNames) {
    [FakeRdsService]::All = @{}
    [FakeRdsService]::Calls = [Collections.Generic.List[string]]::new()
    [FakeRdsService]::HostProcessId = 98765
    [FakeRdsService]::HeldProcess = $null
    [FakeRdsService]::UmRdpStartType = 3
    $script:FakeLabAllowed = $true
    $script:FakeDelayedAuto = $false
    $script:FakeRestoreFailures = 0
    $service = [FakeRdsService]::new('TermService', $TermStatus)
    [FakeRdsService]::All['TermService'] = $service
    foreach ($name in $DependentNames) {
        $dependent = [FakeRdsService]::new($name, $TermStatus)
        [FakeRdsService]::All[$name] = $dependent
        $service.DependentServices += $dependent
    }
    [AnyRemoteRdsProbeNative]::ConsoleSessionId = [Diagnostics.Process]::GetCurrentProcess().SessionId
    Assert-Test ([AnyRemoteRdsProbeNative]::ConsoleSessionId -gt 0) 'Tests require a nonzero process session ID for the production console check.'
    [AnyRemoteRdsProbeNative]::WtsQueries = 0
    [AnyRemoteRdsProbeNative]::WtsQueriesWhileStopped = 0
    $script:ManifestSaves = 0
    $script:Events = [Collections.Generic.List[object]]::new()
    $script:Manifest = [ordered]@{
        host_pids = @(); running_dependents = @()
        registration_removed = $false; original_termservice_state = 'Running'
        activation_restart_attempted = $false; cleanup_restart_complete = $false
        lab_umrdp_suppression = $false; lab_umrdp_restore = $null
    }
}

$source = Join-Path $PSScriptRoot 'Invoke-RdsProviderProbe.ps1'
$parseTokens = $null
$parseErrors = $null
$ast = [Management.Automation.Language.Parser]::ParseFile($source, [ref]$parseTokens, [ref]$parseErrors)
if ($parseErrors.Count -gt 0) { throw ($parseErrors | Out-String) }
$names = @('Assert-ConsoleAndSessions', 'Get-DependentStates', 'Remember-ServiceHost', 'Wait-ProbeServiceStop', 'Restart-ProbeTermService', 'Restart-ProbeTermServiceCore', 'Suspend-LabTriggerDependent', 'Restore-LabTriggerDependent')
$allowedCommands = $names + @('Get-Service', 'Get-ItemProperty', 'Save-Manifest', 'Write-Evidence', 'Where-Object', 'ForEach-Object', 'Sort-Object', 'Select-Object', 'Open-ProbeServiceProcess', 'Start-Sleep', 'Assert-LabServiceScope', 'Get-LabUmRdpConfig', 'Set-LabUmRdpStartType')
$allowedMethods = @('WTSGetActiveConsoleSessionId', 'GetCurrentProcess', 'Sessions', 'Service', 'Reverse', 'Stop', 'Start', 'Refresh', 'WaitForStatus', 'FromSeconds', 'StartNew', 'Min', 'Max', 'Dispose', 'Contains')
$allowedTypes = @('switch', 'string', 'string[]', 'int', 'uint32', 'bool', 'pscustomobject', 'AnyRemoteRdsProbeNative', 'Diagnostics.Process', 'Diagnostics.Stopwatch', 'Math', 'Array', 'TimeSpan', 'ServiceProcess.ServiceControllerStatus')
foreach ($name in $names) {
    $definitions = @($ast.FindAll({ param($node)
        $node -is [Management.Automation.Language.FunctionDefinitionAst] -and $node.Name -eq $name
    }, $true))
    Assert-Test ($definitions.Count -eq 1) "Expected exactly one production function: $name"
    $definition = $definitions[0]
    foreach ($command in $definition.FindAll({ param($node) $node -is [Management.Automation.Language.CommandAst] }, $true)) {
        Assert-Test ($command.GetCommandName() -in $allowedCommands) "Unmocked command in ${name}: $($command.Extent.Text)"
    }
    foreach ($method in $definition.FindAll({ param($node) $node -is [Management.Automation.Language.InvokeMemberExpressionAst] }, $true)) {
        Assert-Test ($method.Member.Value -in $allowedMethods) "Unmocked method in ${name}: $($method.Extent.Text)"
    }
    foreach ($type in $definition.FindAll({ param($node) $node -is [Management.Automation.Language.TypeExpressionAst] -or $node -is [Management.Automation.Language.TypeConstraintAst] }, $true)) {
        Assert-Test ($type.TypeName.FullName -in $allowedTypes) "Unexpected type in ${name}: $($type.Extent.Text)"
    }
    # Only a reviewed function definition is evaluated, never the source script.
    . ([scriptblock]::Create($definition.Extent.Text))
}

$results = [Collections.Generic.List[object]]::new()

Reset-Fakes 'Running' @('DependentOne')
[FakeRdsService]::All['TermService'].StartFailures = 1
$activationError = $null
try { $null = Restart-ProbeTermService 'activate_probe' } catch { $activationError = $_.Exception.Message }
Assert-Test ($activationError -like '*Simulated Start failure: TermService*') 'Activation did not reach the injected TermService Start failure.'
Assert-Test ([FakeRdsService]::All['TermService'].Status -eq 'Stopped') 'Injected startup failure must leave TermService stopped.'
Assert-Test ([FakeRdsService]::All['DependentOne'].Status -eq 'Stopped') 'Activation must have stopped the original dependency.'
$script:Manifest.registration_removed = $true
$null = Restart-ProbeTermService 'remove_probe'
Assert-Test ([FakeRdsService]::All['TermService'].Status -eq 'Running') 'Stopped-service recovery did not start TermService.'
Assert-Test ([FakeRdsService]::All['DependentOne'].Status -eq 'Running') 'Stopped-service recovery did not restore the original dependency.'
Assert-Test ([AnyRemoteRdsProbeNative]::WtsQueriesWhileStopped -eq 0) 'Recovery attempted WTS queries while TermService was stopped.'
Assert-Test ([AnyRemoteRdsProbeNative]::WtsQueries -ge 2) 'Recovery skipped the complete WTS validation after startup.'
Assert-Test (@([FakeRdsService]::Calls | Where-Object { $_ -eq 'stop:TermService' }).Count -eq 1) 'Stopped-service recovery performed another Stop.'
$results.Add([pscustomobject]@{ case = 'termservice_start_failure_then_stopped_recovery'; passed = $true; calls = @([FakeRdsService]::Calls); wts_queries_while_stopped = [AnyRemoteRdsProbeNative]::WtsQueriesWhileStopped })

Reset-Fakes 'Stopped' @('DependentBad', 'DependentGood')
$script:Manifest.registration_removed = $true
$script:Manifest.running_dependents = @('DependentBad', 'DependentGood')
[FakeRdsService]::All['DependentBad'].StartFailures = 1
$restoreError = $null
try { $null = Restart-ProbeTermService 'remove_probe' } catch { $restoreError = $_.Exception.Message }
Assert-Test ($restoreError -like '*DependentBad*Simulated Start failure*') 'Dependent startup failure was not reported.'
Assert-Test ([FakeRdsService]::All['DependentGood'].Status -eq 'Running') 'One failed dependency prevented restoring the next dependency.'
Assert-Test ([FakeRdsService]::All['TermService'].Status -eq 'Running') 'Dependent failure must not leave TermService stopped.'
$restoreEvents = @($script:Events | Where-Object { $_.event -eq 'service_restart_result' })
Assert-Test ($restoreEvents.Count -eq 1) 'Missing final dependency restoration evidence.'
Assert-Test ($restoreEvents[0].detail.dependents.Count -eq 2) 'Result omitted a dependency status.'
Assert-Test (@($restoreEvents[0].detail.dependents | Where-Object { $_.name -eq 'DependentBad' -and $_.state -eq 'Stopped' -and $_.error }).Count -eq 1) 'Result lost the failing dependency state/error.'
Assert-Test (@($restoreEvents[0].detail.dependents | Where-Object { $_.name -eq 'DependentGood' -and $_.state -eq 'Running' }).Count -eq 1) 'Result lost the successfully restored dependency.'
$results.Add([pscustomobject]@{ case = 'dependent_failure_does_not_skip_remaining'; passed = $true; calls = @([FakeRdsService]::Calls); reported_error = $restoreError })

Reset-Fakes 'Running' @('DependentPaused')
[FakeRdsService]::All['DependentPaused'].Status = 'Paused'
$pausedError = $null
try { $null = Restart-ProbeTermService 'activate_probe' } catch { $pausedError = $_.Exception.Message }
Assert-Test ($pausedError -like '*dependent is paused or transitioning*') 'Paused dependency was not rejected.'
Assert-Test (@([FakeRdsService]::Calls | Where-Object { $_ -like 'stop:*' -or $_ -like 'start:*' }).Count -eq 0) 'Paused-dependency rejection happened after a service mutation.'
$results.Add([pscustomobject]@{ case = 'paused_dependency_rejected_before_any_stop'; passed = $true; calls = @([FakeRdsService]::Calls) })

Reset-Fakes 'Running' @('DependentOne')
[FakeRdsService]::All['TermService'].AutomaticReplacement = $true
$null = Restart-ProbeTermService 'activate_probe'
$stopEvents = @($script:Events | Where-Object { $_.event -eq 'service_stop_outcome' })
Assert-Test ($stopEvents.Count -eq 1 -and $stopEvents[0].detail.outcome.process_replacement_observed -and -not $stopEvents[0].detail.outcome.stopped_observed) 'Fast replacement incorrectly claimed a Stopped observation.'
Assert-Test ($stopEvents[0].detail.outcome.original_process_exit_observed -and $stopEvents[0].detail.outcome.process_exit_cause -eq 'not_determined') 'Replacement lost process-exit evidence or invented its cause.'
Assert-Test (@([FakeRdsService]::Calls | Where-Object { $_ -eq 'start:TermService' }).Count -eq 0) 'Already Running replacement was started again.'
Assert-Test ([FakeRdsService]::All['DependentOne'].Status -eq 'Running') 'Fast replacement skipped dependency restoration.'
Assert-Test ([FakeRdsService]::HeldProcess.Disposed) 'Original process handle was not released.'
Assert-Test ($script:Manifest.host_pids -contains 98765 -and $script:Manifest.host_pids -contains 98766) 'Replacement host PID was not recorded.'
$results.Add([pscustomobject]@{ case='fast_automatic_replacement_restores_dependents_without_start'; passed=$true; calls=@([FakeRdsService]::Calls); stop_outcome=$stopEvents[0].detail.outcome })

Reset-Fakes 'Running' @()
$null = Restart-ProbeTermService 'activate_probe'
$stopEvents = @($script:Events | Where-Object { $_.event -eq 'service_stop_outcome' })
Assert-Test ($stopEvents.Count -eq 1 -and $stopEvents[0].detail.outcome.stopped_observed -and -not $stopEvents[0].detail.outcome.process_replacement_observed) 'Actual Stopped sample was not preserved.'
Assert-Test (@([FakeRdsService]::Calls | Where-Object { $_ -eq 'start:TermService' }).Count -eq 1) 'Actual stopped service was not started exactly once.'
$results.Add([pscustomobject]@{ case='actual_stopped_state_uses_explicit_start'; passed=$true; calls=@([FakeRdsService]::Calls) })

Reset-Fakes 'Running' @('DependentOne')
[FakeRdsService]::All['TermService'].AutomaticReplacementOnStartRace = $true
$null = Restart-ProbeTermService 'activate_probe'
$raceEvents = @($script:Events | Where-Object { $_.event -eq 'service_start_raced_with_process_replacement' })
Assert-Test ($raceEvents.Count -eq 1 -and $raceEvents[0].detail.native_error_code -eq 1056) 'Start race did not retain its specific already-running error evidence.'
Assert-Test ($raceEvents[0].detail.original_process_exit_observed -and $raceEvents[0].detail.process_exit_cause -eq 'not_determined') 'Start race lost original process-exit proof or invented its cause.'
Assert-Test (@([FakeRdsService]::Calls | Where-Object { $_ -eq 'start:TermService' }).Count -eq 1) 'Start race caused an additional Start attempt.'
Assert-Test ([FakeRdsService]::All['TermService'].Status -eq 'Running' -and [FakeRdsService]::All['DependentOne'].Status -eq 'Running') 'Start race skipped service/dependent recovery.'
Assert-Test ([FakeRdsService]::HeldProcess.Disposed) 'Start race leaked the retained process handle.'
Assert-Test ($script:Manifest.host_pids -contains 98765 -and $script:Manifest.host_pids -contains 98766) 'Start race did not retain both host PIDs.'
$results.Add([pscustomobject]@{ case='automatic_replacement_racing_start_accepts_only_1056_with_exit_proof'; passed=$true; calls=@([FakeRdsService]::Calls) })

foreach ($case in @(
    @{ name='same_running_pid_with_live_original_is_rejected'; pid=98765; exited=$false },
    @{ name='same_running_pid_even_with_exited_original_is_rejected'; pid=98765; exited=$true },
    @{ name='different_running_pid_without_original_exit_is_rejected'; pid=98766; exited=$false }
)) {
    Reset-Fakes 'Running' @()
    [FakeRdsService]::HostProcessId = $case.pid
    $held = [FakeRdsProcess]::new()
    $held.HasExited = $case.exited
    $waitError = $null
    try { $null = Wait-ProbeServiceStop -OriginalProcessId 98765 -OriginalProcess $held -TimeoutMilliseconds 1 } catch { $waitError = $_.Exception.Message }
    Assert-Test ($waitError -like '*stop was not verified within*') "Unproven replacement was accepted: $($case.name)"
    Assert-Test ([FakeRdsService]::Calls.Count -eq 0) 'Wait-only rejection changed service state.'
    $results.Add([pscustomobject]@{ case=$case.name; passed=$true; error=$waitError })
}

# Execute the exact production conditional in real parameter-set contexts. The
# restart function above still uses only the reviewed in-memory service fakes.
$cleanupBranches = @($ast.FindAll({ param($node)
    $node -is [Management.Automation.Language.IfStatementAst] -and
    $node.Clauses[0].Item1.Extent.Text -match 'activation_restart_attempted'
}, $true))
Assert-Test ($cleanupBranches.Count -eq 1) 'Expected one production cleanup restart branch.'
$cleanupBranch = $cleanupBranches[0]
foreach ($command in $cleanupBranch.FindAll({ param($node) $node -is [Management.Automation.Language.CommandAst] }, $true)) {
    Assert-Test ($command.GetCommandName() -in @('Restart-ProbeTermService','Save-Manifest')) 'Unexpected command in cleanup restart branch.'
}
foreach ($method in $cleanupBranch.FindAll({ param($node) $node -is [Management.Automation.Language.InvokeMemberExpressionAst] }, $true)) {
    Assert-Test ($method.Member.Value -eq 'ToString') 'Unexpected method in cleanup restart branch.'
}
$cleanupHarness = @'
function Invoke-ProductionCleanupBranch {
    [CmdletBinding(DefaultParameterSetName = 'Probe')]
    param([Parameter(ParameterSetName = 'Recover')][switch] $Recover)
    $cleanupErrors = @()
    __PRODUCTION_BRANCH__
    return [pscustomobject]@{ parameter_set = $PSCmdlet.ParameterSetName; errors = $cleanupErrors }
}
'@
. ([scriptblock]::Create($cleanupHarness.Replace('__PRODUCTION_BRANCH__', $cleanupBranch.Extent.Text)))
foreach ($case in @(
    @{ name='explicit_recovery_without_recorded_activation'; recover=$true; removed=$true; activated=$false; restarts=1; errors=0 },
    @{ name='recovery_refuses_unverified_registration_removal'; recover=$true; removed=$false; activated=$false; restarts=0; errors=1 },
    @{ name='ordinary_probe_without_activation_does_not_restart'; recover=$false; removed=$true; activated=$false; restarts=0; errors=0 },
    @{ name='ordinary_probe_after_activation_still_restarts'; recover=$false; removed=$true; activated=$true; restarts=1; errors=0 }
)) {
    Reset-Fakes 'Running' @()
    $script:Manifest.registration_removed = $case.removed
    $script:Manifest.activation_restart_attempted = $case.activated
    $branchResult = if ($case.recover) { Invoke-ProductionCleanupBranch -Recover } else { Invoke-ProductionCleanupBranch }
    Assert-Test ($branchResult.errors.Count -eq $case.errors) "Unexpected cleanup errors: $($case.name)"
    Assert-Test (@([FakeRdsService]::Calls | Where-Object { $_ -eq 'stop:TermService' }).Count -eq $case.restarts) "Unexpected Stop count: $($case.name)"
    Assert-Test (@([FakeRdsService]::Calls | Where-Object { $_ -eq 'start:TermService' }).Count -eq $case.restarts) "Unexpected Start count: $($case.name)"
    Assert-Test ($script:Manifest.activation_restart_attempted -eq $case.activated) 'Cleanup falsified the historical activation flag.'
    Assert-Test ($script:Manifest.cleanup_restart_complete -eq ($case.restarts -eq 1)) "Wrong cleanup completion: $($case.name)"
    if ($case.restarts -eq 1) { Assert-Test ($script:Manifest.host_pids -contains 98765) 'Recovery omitted the currently loaded service host PID.' }
    $results.Add([pscustomobject]@{ case=$case.name; passed=$true; parameter_set=$branchResult.parameter_set; calls=@([FakeRdsService]::Calls); cleanup_errors=$branchResult.errors })
}

foreach ($configCase in @(
    @{ name='manual_trigger_dependent'; start=3; delayed=$false },
    @{ name='automatic_delayed_dependent'; start=2; delayed=$true }
)) {
    Reset-Fakes 'Running' @('UmRdpService')
    $script:Manifest.lab_umrdp_suppression = $true
    [FakeRdsService]::UmRdpStartType = $configCase.start
    $script:FakeDelayedAuto = $configCase.delayed
    [FakeRdsService]::All['UmRdpService'].AutomaticReplacement = $true
    $null = Restart-ProbeTermService 'activate_probe'
    $calls = [FakeRdsService]::Calls
    Assert-Test ($calls.IndexOf('config:set:UmRdpService:4') -lt $calls.IndexOf('stop:UmRdpService')) 'Dependent was stopped before disabling trigger restarts.'
    Assert-Test ($calls.IndexOf("config:set:UmRdpService:$($configCase.start)") -lt $calls.IndexOf('start:UmRdpService')) 'Dependent started before original configuration was restored.'
    Assert-Test ([FakeRdsService]::UmRdpStartType -eq $configCase.start -and $script:FakeDelayedAuto -eq $configCase.delayed) 'Original startup configuration was not preserved.'
    Assert-Test (-not $script:Manifest.lab_umrdp_restore.pending) 'Successful suppression left restoration pending.'
    Assert-Test ([FakeRdsService]::All['TermService'].Status -eq 'Running' -and [FakeRdsService]::All['UmRdpService'].Status -eq 'Running') 'Suppressed dependent was not restored to Running.'
    $results.Add([pscustomobject]@{ case="suppression_restores_$($configCase.name)"; passed=$true; calls=@($calls) })
}

Reset-Fakes 'Running' @('UmRdpService')
$script:Manifest.lab_umrdp_suppression = $true
[FakeRdsService]::All['TermService'].StopFailures = 1
$stopError = $null
try { $null = Restart-ProbeTermService 'activate_probe' } catch { $stopError = $_.Exception.Message }
Assert-Test ($stopError -like '*Simulated Stop failure: TermService*') 'Injected TermService Stop failure was lost.'
Assert-Test ([FakeRdsService]::UmRdpStartType -eq 3 -and -not $script:Manifest.lab_umrdp_restore.pending) 'Failed Stop did not restore startup configuration.'
Assert-Test ([FakeRdsService]::All['UmRdpService'].Status -eq 'Running') 'Failed TermService Stop left the original dependent stopped.'
Assert-Test (@([FakeRdsService]::Calls | Where-Object { $_ -eq 'stop:TermService' }).Count -eq 1) 'Failed Stop was retried inside the bounded restart.'
$results.Add([pscustomobject]@{ case='termservice_stop_failure_restores_dependent_configuration_and_running'; passed=$true; calls=@([FakeRdsService]::Calls) })

Reset-Fakes 'Running' @('UmRdpService')
$script:Manifest.lab_umrdp_suppression = $true
$script:FakeRestoreFailures = 2
$configError = $null
try { $null = Restart-ProbeTermService 'activate_probe' } catch { $configError = $_.Exception.Message }
Assert-Test ($configError -like '*Simulated configuration restore failure*') 'Configuration restoration failure was hidden.'
Assert-Test ($script:Manifest.lab_umrdp_restore.pending -and [FakeRdsService]::UmRdpStartType -eq 4) 'Failed restoration lost its saved recovery intent.'
Assert-Test (-not [FakeRdsService]::Calls.Contains('start:UmRdpService')) 'Disabled dependent was started after restoration failed.'
Restore-LabTriggerDependent -RestoreRunning
Assert-Test ([FakeRdsService]::UmRdpStartType -eq 3 -and [FakeRdsService]::All['UmRdpService'].Status -eq 'Running' -and -not $script:Manifest.lab_umrdp_restore.pending) 'Later recovery did not restore saved configuration and runtime.'
$results.Add([pscustomobject]@{ case='restore_failure_retains_pending_record_for_recovery'; passed=$true; calls=@([FakeRdsService]::Calls) })

Reset-Fakes 'Running' @('UmRdpService')
$script:Manifest.lab_umrdp_suppression = $true
$script:FakeLabAllowed = $false
$scopeError = $null
try { $null = Restart-ProbeTermService 'activate_probe' } catch { $scopeError = $_.Exception.Message }
Assert-Test ($scopeError -like '*Simulated non-lab guest refusal*') 'Non-lab scope was not rejected.'
Assert-Test (@([FakeRdsService]::Calls | Where-Object { $_ -like 'stop:*' -or $_ -like 'start:*' -or $_ -like 'config:*' }).Count -eq 0) 'Non-lab suppression refusal occurred after a service/configuration call.'
$results.Add([pscustomobject]@{ case='suppression_rejects_non_lab_before_mutation'; passed=$true; calls=@([FakeRdsService]::Calls) })

Reset-Fakes 'Stopped' @('UmRdpService')
$script:Manifest.registration_removed = $true
$script:Manifest.running_dependents = @('UmRdpService')
$script:Manifest.lab_umrdp_suppression = $true
$script:Manifest.lab_umrdp_restore = @{ pending=$true; start_type=[uint32]3; delayed_auto=$false }
[FakeRdsService]::UmRdpStartType = 4
$null = Restart-ProbeTermService 'remove_probe'
Assert-Test ([FakeRdsService]::Calls.IndexOf('config:set:UmRdpService:3') -lt [FakeRdsService]::Calls.IndexOf('start:TermService')) 'Persisted configuration was not restored before stopped-service recovery.'
Assert-Test ([AnyRemoteRdsProbeNative]::WtsQueriesWhileStopped -eq 0) 'Pending-configuration recovery queried WTS before restoring TermService.'
Assert-Test ([FakeRdsService]::All['UmRdpService'].Status -eq 'Running' -and -not $script:Manifest.lab_umrdp_restore.pending) 'Stopped-service recovery omitted the suppressed dependent.'
$results.Add([pscustomobject]@{ case='persisted_suppression_recovers_before_stopped_service_preflight'; passed=$true; calls=@([FakeRdsService]::Calls) })

foreach ($historical in @($false, $true)) {
    Reset-Fakes 'Running' @('UmRdpService')
    if ($historical) {
        $script:Manifest.Remove('lab_umrdp_suppression')
        $script:Manifest.Remove('lab_umrdp_restore')
    }
    $null = Restart-ProbeTermService 'activate_probe'
    Assert-Test (@([FakeRdsService]::Calls | Where-Object { $_ -like 'config:*' }).Count -eq 0) 'Ordinary or historical manifest unexpectedly accessed service configuration.'
    Assert-Test ([FakeRdsService]::All['UmRdpService'].Status -eq 'Running') 'Ordinary restart did not restore its dependency.'
    $results.Add([pscustomobject]@{ case=$(if ($historical) { 'historical_manifest_has_no_suppression_behavior' } else { 'suppression_default_is_opt_out' }); passed=$true; calls=@([FakeRdsService]::Calls) })
}

[pscustomobject]@{
    source = $source
    source_sha256 = (Get-FileHash -LiteralPath $source -Algorithm SHA256).Hash.ToLowerInvariant()
    extracted_functions = $names
    operating_system_service_registry_or_wts_calls = $false
    tests = @($results)
} | ConvertTo-Json -Depth 10
