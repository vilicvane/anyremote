#Requires -Version 7.2
<#
.SYNOPSIS
Starts one explicitly selected login under a SYSTEM coordinator and loads its provider.
.DESCRIPTION
Requires elevation, protected inputs and an installed, trusted remote display package.
AllowTermServiceRestart explicitly permits the service reload needed for this provider.
Refuses other logged-on users. Does not change RDP policy or service startup types.
Keeps its protected control record and scheduled task for Return/Stop/Recover.
.PARAMETER WorkspaceDrag
Used with Desktop for an exclusively controlled workspace. A drag that began in a
mapped app may reach other windows on the remote workspace, including unmapped ones.
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$Coordinator,
    [Parameter(Mandatory)][uint32]$SessionId,
    [Parameter(Mandatory)][string]$RunDirectory,
    [Parameter(Mandatory)][string]$Provider,
    [Parameter(Mandatory)][string]$HostExecutable,
    [Parameter(Mandatory)][string]$IdentityFile,
    [Parameter(Mandatory)][string]$Launchers,
    [Parameter(Mandatory)][string]$CredentialFile,
    [Parameter(Mandatory)][string]$UserName,
    [Parameter(Mandatory)][string]$Domain,
    [string]$TextService,
    [string]$InputBroker,
    [string]$StateDirectory,
    [string]$ServerName,
    [string]$Listen = '0.0.0.0:47990',
    [switch]$Software,
    [switch]$Desktop,
    [switch]$WorkspaceDrag,
    [switch]$AllowAppSearch,
    [switch]$AllowLaunchByPath,
    [switch]$AllowAppAudio,
    [switch]$AllowClipboardExchange,
    [switch]$AllowPasskey,
    [ValidateNotNullOrEmpty()][string]$VirtualMicrophoneEndpoint,
    [switch]$AllowTermServiceRestart
)
$ErrorActionPreference = 'Stop'
. "$PSScriptRoot/WindowsSessionRunner.ps1"
if ($WorkspaceDrag -and !$Desktop) { throw '-WorkspaceDrag requires explicit -Desktop.' }
Assert-SessionInstallerAdministrator
Initialize-SessionRunnerNative
if (!$AllowTermServiceRestart) { throw 'This entry requires explicit -AllowTermServiceRestart.' }
$terminalSettings = Get-CimInstance -Namespace root/cimv2/TerminalServices -ClassName Win32_TerminalServiceSetting
if ($terminalSettings.AllowTSConnections -ne 1) {
    throw 'Custom RDS listeners require the machine to explicitly allow Remote Desktop Services connections. Configure this prerequisite separately; ordinary RDP-Tcp may remain disabled. This command does not change machine policy or firewall rules.'
}
$run = Get-SessionInstallerPath $RunDirectory
if (Test-Path -LiteralPath $run) { throw 'RunDirectory must not already exist.' }
foreach ($inputPath in @($Coordinator, $Provider, $HostExecutable, $IdentityFile, $Launchers, $CredentialFile)) {
    $absolute = Get-SessionInstallerPath $inputPath
    if (!(Test-Path -LiteralPath $absolute -PathType Leaf)) { throw "Missing input: $absolute" }
    Assert-SessionInstallerProtected $absolute
}
if ($TextService) {
    $TextService = Get-SessionInstallerPath $TextService
    Assert-SessionInstallerProtected $TextService
}
if ($InputBroker) {
    if (!$Desktop) { throw '-InputBroker requires explicit -Desktop.' }
    $InputBroker = Get-SessionInstallerPath $InputBroker
    if (!(Test-Path -LiteralPath $InputBroker -PathType Leaf)) { throw 'Installed input broker does not exist.' }
    Assert-SessionInstallerProtected $InputBroker
}
$sessions = @([AnyRemoteSessionRunner]::LoggedOnSessions())
if ($SessionId -notin $sessions -or @($sessions | Where-Object { $_ -ne $SessionId }).Count) {
    throw "Service reload requires the selected session to be the only logged-on session. Present: $sessions"
}
$service = Get-Service TermService
if ($service.Status -ne 'Running') { throw 'TermService must already be running; its initial state is preserved.' }
$dependents = @($service.DependentServices | Where-Object Status -eq Running | ForEach-Object Name)
if (@($dependents | Where-Object { $_ -ne 'UmRdpService' }).Count) { throw 'An unrecognized running service depends on TermService.' }
$control = New-SessionRunnerDirectory ($run + '.control')
$state = [ordered]@{ run_directory = $run; coordinator = (Get-SessionInstallerPath $Coordinator);
    session_id = $SessionId; listen = $Listen; task = $null; phase = 'starting'; failure = $null;
    running_dependents = $dependents; provider_record = $null; service_before = $null; service_after = $null; service_stop = $null;
    service_restore = @(); cancellation = $null; input_backend = $(if ($InputBroker) { 'DesktopHigh' } else { 'MediumOnly' }) }
$record = Join-Path $control 'control.json'
New-SessionInstallRecord $record $state
$watcher = [AnyRemoteSessionWatcher]::new($control)
try {
    $arguments = @('start', '--session-id', [string]$SessionId, '--run-directory', $run,
        '--provider', (Get-SessionInstallerPath $Provider), '--host', (Get-SessionInstallerPath $HostExecutable),
        '--identity', (Get-SessionInstallerPath $IdentityFile), '--launchers', (Get-SessionInstallerPath $Launchers),
        '--credential-file', (Get-SessionInstallerPath $CredentialFile), '--user', $UserName, '--domain', $Domain, '--listen', $Listen)
    if ($Software) { $arguments += '--software' }
    if ($Desktop) { $arguments += '--desktop' }
    if ($WorkspaceDrag) { $arguments += '--workspace-drag' }
    if ($AllowAppSearch) { $arguments += '--allow-app-search' }
    if ($AllowLaunchByPath) { $arguments += '--allow-launch-by-path' }
    if ($AllowAppAudio) { $arguments += '--allow-app-audio' }
    if ($AllowClipboardExchange) { $arguments += '--allow-clipboard-exchange' }
    if ($AllowPasskey) { $arguments += '--allow-passkey' }
    if ($VirtualMicrophoneEndpoint) { $arguments += @('--virtual-microphone-endpoint', $VirtualMicrophoneEndpoint) }
    if ($TextService) { $arguments += @('--text-service', $TextService) }
    if ($InputBroker) { $arguments += @('--input-broker', $InputBroker) }
    if ($StateDirectory) { $arguments += @('--state-directory', (Get-SessionInstallerPath $StateDirectory)) }
    if ($ServerName) { $arguments += @('--server-name', $ServerName) }
    $task = Start-SessionRunnerTask $control $state.coordinator $arguments
    $state.task = $task
    Save-SessionInstallRecord $record $state
    $deadline = [DateTime]::UtcNow.AddSeconds(120)
    $prepared = Wait-SessionRunnerEvent $watcher $task 'prepared' $deadline
    if ([IO.Path]::GetFullPath($prepared.data.directory) -cne $run -or $prepared.data.session_id -ne $SessionId) { throw 'Prepared response does not match the requested run.' }
    $installationDeadline = [DateTime]::FromFileTimeUtc([long]$prepared.data.installation_deadline_100ns)
    $installationEvent = 'Global\AnyRemote.Session.' + $prepared.data.run_id + '.InstallationReady'
    if ($prepared.data.installation_ready_event -cne $installationEvent) { throw 'Installation event does not match this prepared run.' }
    # The service operations may consume 180 seconds; leave a separate install margin.
    Assert-SessionRunnerBudget $task $installationDeadline 210
    $state.provider_record = [string]$prepared.data.provider_record
    $state.service_before = Get-CimInstance Win32_Service -Filter "Name='TermService'" | Select-Object Name, State, StartMode, ProcessId
    $state.phase = 'reloading_service'
    Save-SessionInstallRecord $record $state
    # Repeat the admission check immediately before the disruptive operation.
    if (@([AnyRemoteSessionRunner]::LoggedOnSessions() | Where-Object { $_ -ne $SessionId }).Count) { throw 'Another user logged on during preparation; refusing service reload.' }
    foreach ($name in $dependents) {
        Assert-SessionRunnerBudget $task $installationDeadline
        $dependent = Get-Service $name
        $dependent.Stop()
        $dependent.WaitForStatus('Stopped', [TimeSpan]::FromSeconds(30))
    }
    Assert-SessionRunnerBudget $task $installationDeadline
    $state.service_stop = Stop-SessionRunnerService 'TermService'
    Save-SessionInstallRecord $record $state
    # Windows hot-loads enabled listener registrations in a running service.
    # Register only after the old service instance has retired. A trigger may
    # already have restarted it; do not stop that new instance after registration.
    $state.phase = 'installing_provider'
    Save-SessionInstallRecord $record $state
    Assert-SessionRunnerBudget $task $installationDeadline
    & "$PSScriptRoot/Install-WindowsSessionProvider.ps1" -DllPath $prepared.data.provider_dll -Record $state.provider_record | Out-Null
    Assert-SessionRunnerBudget $task $installationDeadline
    Start-SessionRunnerService 'TermService'
    foreach ($name in $dependents) {
        Assert-SessionRunnerBudget $task $installationDeadline
        Start-SessionRunnerService $name
    }
    $state.service_after = Get-CimInstance Win32_Service -Filter "Name='TermService'" | Select-Object Name, State, StartMode, ProcessId
    Assert-SessionRunnerBudget $task $installationDeadline
    $go = [AnyRemoteSessionSignal]::Open($installationEvent)
    try {
        Assert-SessionRunnerBudget $task $installationDeadline
        $go.Set()
    } finally { $go.Dispose() }
    $state.phase = $(if ($InputBroker) { 'waiting_local_consent' } else { 'connecting' })
    Save-SessionInstallRecord $record $state
    # Consent, handoff and listener readiness have independent absolute budgets.
    $deadline = [DateTime]::UtcNow.AddSeconds(60)
    if ($InputBroker) {
        $preparing = Wait-SessionRunnerEvent $watcher $task 'input_preparing' $deadline
        $deadline = [DateTime]::FromFileTimeUtc([long]$preparing.data.input_prepared_deadline_100ns)
    }
    $connecting = Wait-SessionRunnerEvent $watcher $task 'connecting' $deadline
    $deadline = [DateTime]::FromFileTimeUtc([long]$connecting.data.handoff_deadline_100ns)
    $state.phase = 'connecting'
    Save-SessionInstallRecord $record $state
    $starting = Wait-SessionRunnerEvent $watcher $task 'agent_starting' $deadline
    $deadline = [DateTime]::FromFileTimeUtc([long]$starting.data.ready_deadline_100ns)
    $state.phase = 'waiting_ready'
    Save-SessionInstallRecord $record $state
    $ready = Wait-SessionRunnerEvent $watcher $task 'ready' $deadline
    $state.phase = 'ready'
    Save-SessionInstallRecord $record $state
    @{ event = 'ready'; control_record = $record; coordinator = $ready.data } | ConvertTo-Json -Depth 8
} catch {
    $originalError = $_
    $state.phase = 'pending'
    $state.failure = $originalError.Exception.Message
    if ($null -ne $state.task) {
        # Cancel first: restoring services must never leave a late UAC approval
        # able to activate a run this wrapper already reported as failed.
        try { $state.cancellation = Request-SessionRunnerReturn $control $state.coordinator $run }
        catch { $state.cancellation = @{ requested = $false; error = $_.Exception.Message } }
    }
    if ($null -ne $state.service_before) {
        foreach ($name in @('TermService') + $dependents) {
            try {
                Start-SessionRunnerService $name
                $state.service_restore += @{ name = $name; status = 'Running'; error = $null }
            } catch {
                $state.service_restore += @{ name = $name; status = [string](Get-Service $name).Status; error = $_.Exception.Message }
            }
        }
    }
    Save-SessionInstallRecord $record $state
    throw $originalError
} finally { $watcher.Dispose() }
