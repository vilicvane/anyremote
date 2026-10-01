#Requires -Version 7.0
[CmdletBinding(DefaultParameterSetName = 'Controller')]
param(
    [Parameter(ParameterSetName = 'Controller')]
    [switch] $UserConfirmedSequence,
    [Parameter(ParameterSetName = 'Controller')]
    [switch] $AllowFixedProbeApproval,
    [Parameter(ParameterSetName = 'Controller')]
    [ValidateRange(10,90)][int] $ExternalCancelGraceSeconds = 45,
    [Parameter(Mandatory, ParameterSetName = 'Target')]
    [switch] $InternalTarget,
    [Parameter(Mandatory, ParameterSetName = 'Target')]
    [string] $RunDirectory
)

# New guest-only wrapper: the already authorized administrator management channel
# starts bootstrap directly. Only the temporary Limited task requests elevation.
# A host controller may cancel the VM's prompt after result.json requests it, but
# must first write external-cancel.json in this run directory. Such a run never
# counts as helper-verified control. No host keyboard or desktop API is used here.
if ($PSCmdlet.ParameterSetName -eq 'Controller' -and -not $UserConfirmedSequence) {
    throw 'Confirm this guest UAC sequence before passing -UserConfirmedSequence.'
}
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$LabRoot = 'C:\AnyRemoteLab'
$script:PrivilegedWriter = $false

function Assert-NoReparse([string] $Path) {
    $item = [IO.FileInfo]::new($Path)
    if (-not $item.Exists) { $item = [IO.DirectoryInfo]::new($Path) }
    while ($null -ne $item) {
        if ($item.Exists -and ($item.Attributes -band [IO.FileAttributes]::ReparsePoint)) { throw "Reparse point refused: $($item.FullName)" }
        if ($item -is [IO.FileInfo]) { $item = $item.Directory } else { $item = $item.Parent }
    }
}

function Assert-Protected([string] $Path) {
    Assert-NoReparse $Path
    $acl = Get-Acl -LiteralPath $Path
    $trusted = @('S-1-5-18', 'S-1-5-32-544')
    if ($acl.GetOwner([Security.Principal.SecurityIdentifier]).Value -notin $trusted) { throw "Untrusted owner: $Path" }
    $descriptor = [Security.AccessControl.RawSecurityDescriptor]::new($acl.GetSecurityDescriptorBinaryForm(), 0)
    if ($null -eq $descriptor.DiscretionaryAcl) { throw "Null DACL: $Path" }
    foreach ($rule in $acl.GetAccessRules($true, $true, [Security.Principal.SecurityIdentifier])) {
        if ($rule.AccessControlType -eq 'Allow' -and $rule.IdentityReference.Value -notin $trusted -and
            (([int64]$rule.FileSystemRights -band [int64]0x500D0156) -ne 0)) { throw "Untrusted write access: $Path" }
    }
}

function New-RunDirectory([string] $Path, [switch] $WorkerWritable) {
    Assert-NoReparse $Path
    if (Test-Path -LiteralPath $Path) { throw "Refuse existing run directory: $Path" }
    $acl = [Security.AccessControl.DirectorySecurity]::new()
    $acl.SetOwner([Security.Principal.SecurityIdentifier]::new('S-1-5-32-544'))
    $acl.SetAccessRuleProtection($true, $false)
    $inherit = [Security.AccessControl.InheritanceFlags]'ContainerInherit, ObjectInherit'
    foreach ($sid in @('S-1-5-18', 'S-1-5-32-544')) {
        $acl.AddAccessRule([Security.AccessControl.FileSystemAccessRule]::new(
            [Security.Principal.SecurityIdentifier]::new($sid), [Security.AccessControl.FileSystemRights]::FullControl,
            $inherit, [Security.AccessControl.PropagationFlags]::None, [Security.AccessControl.AccessControlType]::Allow))
    }
    $rights = if ($WorkerWritable) { [Security.AccessControl.FileSystemRights]::Modify } else { [Security.AccessControl.FileSystemRights]::ReadAndExecute }
    $acl.AddAccessRule([Security.AccessControl.FileSystemAccessRule]::new($script:LabUserSid, $rights,
        $inherit, [Security.AccessControl.PropagationFlags]::None, [Security.AccessControl.AccessControlType]::Allow))
    [IO.FileSystemAclExtensions]::Create([IO.DirectoryInfo]::new($Path), $acl)
    if (-not $WorkerWritable) { Assert-Protected $Path }
}

function Write-Json([string] $Path, $Value, [switch] $CreateNew) {
    Assert-NoReparse $Path
    $temporary = Join-Path (Split-Path -Parent $Path) ('.uac-' + [Guid]::NewGuid().ToString('N') + '.tmp')
    $stream = $null
    try {
        $bytes = [Text.UTF8Encoding]::new($false).GetBytes(($Value | ConvertTo-Json -Depth 48))
        $stream = [IO.FileStream]::new($temporary, [IO.FileMode]::CreateNew, [IO.FileAccess]::Write, [IO.FileShare]::None)
        $stream.Write($bytes, 0, $bytes.Length)
        $stream.Flush($true)
        $stream.Dispose()
        $stream = $null
        if ($script:PrivilegedWriter) {
            $acl = Get-Acl -LiteralPath $temporary
            $acl.SetOwner([Security.Principal.SecurityIdentifier]::new('S-1-5-32-544'))
            Set-Acl -LiteralPath $temporary -AclObject $acl
            Assert-Protected $temporary
        }
        # Pass a real null backup name; PowerShell converts ordinary $null to an empty string.
        if (-not $CreateNew -and [IO.File]::Exists($Path)) { [IO.File]::Replace($temporary, $Path, [System.Management.Automation.Language.NullString]::Value) }
        else { [IO.File]::Move($temporary, $Path) }
    } finally {
        if ($null -ne $stream) { $stream.Dispose() }
        if ([IO.File]::Exists($temporary)) { [IO.File]::Delete($temporary) }
    }
}

function Read-Json([string] $Path) {
    Assert-NoReparse $Path
    if (-not [IO.File]::Exists($Path)) { return $null }
    return (Get-Content -LiteralPath $Path -Raw | ConvertFrom-Json -AsHashtable)
}

function Get-ErrorEvidence($Record) {
    $chain = @()
    $exception = $Record.Exception
    for ($depth = 0; $null -ne $exception -and $depth -lt 16; $depth++) {
        $native = if ($null -ne $exception.PSObject.Properties['NativeErrorCode']) { $exception.NativeErrorCode } else { $null }
        $chain += @{ type = $exception.GetType().FullName; message = $exception.Message; hresult = ('0x{0:X8}' -f $exception.HResult); native_error_code = $native }
        $exception = $exception.InnerException
    }
    return @{ chain = $chain; native_error_1223_observed = @($chain | Where-Object native_error_code -eq 1223).Count -gt 0 }
}

function Start-FixedProcess([string] $Path, [string[]] $Arguments, [switch] $RedirectOutput) {
    $info = [Diagnostics.ProcessStartInfo]::new()
    $info.FileName = $Path
    $info.WorkingDirectory = $LabRoot
    $info.UseShellExecute = $false
    $info.CreateNoWindow = $true
    $info.RedirectStandardOutput = $RedirectOutput
    $info.RedirectStandardError = $RedirectOutput
    foreach ($argument in $Arguments) { $info.ArgumentList.Add($argument) }
    $process = [Diagnostics.Process]::new()
    $process.StartInfo = $info
    if (-not $process.Start()) { $process.Dispose(); throw "Failed to start fixed lab executable: $Path" }
    return $process
}

function Get-Doctor([string] $Directory) {
    $process = Start-FixedProcess (Join-Path $LabRoot 'target\debug\anyremote-probe.exe') @('doctor') -RedirectOutput
    try {
        $stdout = $process.StandardOutput.ReadToEndAsync()
        $stderr = $process.StandardError.ReadToEndAsync()
        if (-not $process.WaitForExit(15000)) { $process.Kill(); $null = $process.WaitForExit(5000); throw 'Read-only doctor timed out.' }
        $text = $stdout.GetAwaiter().GetResult()
        [IO.File]::WriteAllText((Join-Path $Directory 'doctor.stdout.json'), $text)
        [IO.File]::WriteAllText((Join-Path $Directory 'doctor.stderr.txt'), $stderr.GetAwaiter().GetResult())
        if ($process.ExitCode -ne 0) { throw "Doctor exit code $($process.ExitCode)." }
        return ($text | ConvertFrom-Json -AsHashtable)
    } finally { $process.Dispose() }
}

function Get-ProgramNames($Node) {
    if ($null -eq $Node) { return }
    if ($Node['automation_id'] -ceq 'ProgramName') { [string]$Node['name'] }
    foreach ($child in @($Node['children'])) { Get-ProgramNames $child }
}

function Assert-Stage([string] $Stage, [int] $BootstrapPid) {
    $full = [IO.Path]::GetFullPath($Stage).TrimEnd('\')
    $programData = [Environment]::GetFolderPath([Environment+SpecialFolder]::CommonApplicationData)
    if ((Split-Path -Parent $full) -ne $programData -or (Split-Path -Leaf $full) -notmatch "^AnyRemoteUacProbe-$BootstrapPid-[0-9]+$") {
        throw 'Stage does not belong to this bootstrap PID.'
    }
    Assert-Protected $full
}

function Publish-Result {
    $script:Report.external_cancel_observed = [IO.File]::Exists((Join-Path $script:RunPath 'external-cancel.json'))
    Write-Json (Join-Path $script:RunPath 'result.json') $script:Report
}

function Request-ExternalCancel([string] $Reason) {
    $script:Report.external_cancel_required = $true
    $script:Report.external_cancel_was_requested = $true
    $script:Report.external_cancel_reason = $Reason
    $script:Report.phase = 'awaiting_external_cancel'
    $script:Report.external_cancel_deadline_utc = [DateTime]::UtcNow.AddSeconds($ExternalCancelGraceSeconds).ToString('o')
    Publish-Result
}

# Every entry point is restricted to the initialized guest and protected code.
$computer = Get-CimInstance Win32_ComputerSystem
$os = Get-CimInstance Win32_OperatingSystem
if ($env:COMPUTERNAME -ne 'ANYREMOTE-LAB' -or $computer.Manufacturer -ne 'Microsoft Corporation' -or
    $computer.Model -ne 'Virtual Machine' -or $os.ProductType -ne 1 -or $os.OperatingSystemSKU -ne 48 -or
    [int]$os.BuildNumber -lt 22000 -or -not [Environment]::Is64BitProcess) { throw 'Only the dedicated Windows 11 Pro Hyper-V guest is accepted.' }
if ([IO.Path]::GetFullPath((Join-Path $PSScriptRoot '..')).TrimEnd('\') -ne $LabRoot) { throw 'Deploy this script under the protected guest scripts directory.' }
foreach ($path in @($LabRoot, $PSScriptRoot, $PSCommandPath, (Join-Path $LabRoot 'payload-manifest.json'), (Join-Path $LabRoot 'bundle-files.json'))) { Assert-Protected $path }
$manifest = Read-Json (Join-Path $LabRoot 'payload-manifest.json')
$bundle = Read-Json (Join-Path $LabRoot 'bundle-files.json')
$identity = [Security.Principal.WindowsIdentity]::GetCurrent()
$elevated = [Security.Principal.WindowsPrincipal]::new($identity).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
$script:PrivilegedWriter = $elevated
if ($manifest.lab_root -ne $LabRoot -or $manifest.computer_name -ne 'ANYREMOTE-LAB' -or
    $manifest.user -ne 'AnyRemoteLab' -or $identity.User.Value -ne $manifest.user_sid) { throw 'Initialized lab identity does not match.' }
$script:LabUserSid = [Security.Principal.SecurityIdentifier]::new($manifest.user_sid)
$hashes = @{}
foreach ($relative in @('target\debug\anyremote-uac.exe', 'target\debug\anyremote-uac-target.exe', 'target\debug\anyremote-probe.exe', 'pwsh\pwsh.exe')) {
    $entries = @($bundle.files | Where-Object { $_.path.Replace('/', '\') -eq $relative })
    if ($entries.Count -ne 1 -or $entries[0].sha256 -notmatch '^[a-fA-F0-9]{64}$') { throw "Missing unique pinned hash: $relative" }
    $path = Join-Path $LabRoot $relative
    Assert-Protected $path
    $hash = (Get-FileHash -LiteralPath $path -Algorithm SHA256).Hash
    if ($hash -ne $entries[0].sha256) { throw "Fixed payload hash mismatch: $relative" }
    $hashes[$relative] = $hash
}
$policy = Get-ItemProperty -LiteralPath 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\System'
if ($policy.EnableLUA -ne 1 -or $policy.PromptOnSecureDesktop -ne 1 -or $policy.ConsentPromptBehaviorAdmin -ne 5) { throw 'Guest default secure-desktop UAC policy changed.' }
$artifacts = Join-Path $LabRoot 'artifacts'
Assert-NoReparse $artifacts

if ($InternalTarget) {
    if ($elevated) { throw 'The target entry point requires the filtered administrator token.' }
    $RunDirectory = [IO.Path]::GetFullPath($RunDirectory).TrimEnd('\')
    if ((Split-Path -Parent $RunDirectory) -ne $artifacts -or
        (Split-Path -Leaf $RunDirectory) -notmatch '^uac-[0-9TZ]+-[a-f0-9]{32}$') { throw 'Invalid run directory.' }
    Assert-Protected $RunDirectory
    $configPath = Join-Path $RunDirectory 'request.json'
    Assert-Protected $configPath
    $config = Read-Json $configPath
    if ($config.user_confirmed_sequence -ne $true -or $config.run_directory -ne $RunDirectory -or
        $config.user_sid -ne $identity.User.Value -or [DateTime]::UtcNow -ge [DateTime]::Parse($config.expires_utc).ToUniversalTime() -or
        $config.runner_sha256 -ne (Get-FileHash -LiteralPath $PSCommandPath -Algorithm SHA256).Hash) { throw 'Invalid or expired protected target request.' }
    $worker = Join-Path $RunDirectory 'worker'
    Assert-NoReparse $worker
    $result = [ordered]@{ schema_version = 1; worker_pid = $PID; process_session_id = [Diagnostics.Process]::GetCurrentProcess().SessionId;
        started_utc = [DateTime]::UtcNow.ToString('o'); completed = $false; launch_requested = $false; launch_returned_process = $false;
        target_pid = $null; target_exit_code = $null; target_exited = $false; launch_error = $null; error = $null }
    # A scheduled task has no automatic retries; CreateNew also rejects an accidental rerun.
    Write-Json (Join-Path $worker 'started.json') @{ pid = $PID; utc = $result.started_utc } -CreateNew
    $target = $null
    try {
        $doctor = Get-Doctor $worker
        $result.doctor = $doctor
        if ($doctor.process_token.elevated -ne $false -or $doctor.process_token.elevation_type.value -ne 3 -or
            $doctor.process_session.id -ne $config.console_session_id -or $doctor.active_console_session_id -ne $config.console_session_id -or
            $result.process_session_id -ne $config.console_session_id -or $doctor.process_session.connection.protocol.value -ne 0 -or
            $doctor.process_session.connection.state.value -ne 0 -or $doctor.process_session.lock.locked -ne $false) {
            throw 'Target task is not the unlocked, active console session with a filtered token.'
        }
        Assert-Stage $config.protected_stage $config.bootstrap_pid
        $protectedTarget = Join-Path $config.protected_stage 'anyremote-uac-target.exe'
        Assert-Protected $protectedTarget
        if ($config.target_sha256 -ne $hashes['target\debug\anyremote-uac-target.exe'] -or
            (Get-FileHash -LiteralPath $protectedTarget -Algorithm SHA256).Hash -ne $config.target_sha256) { throw 'Staged fixed target hash differs.' }
        $ready = Read-Json (Join-Path $config.protected_stage 'helper-ready.json')
        if ($ready.ready -ne $true -or $ready.environment.process_session.id -ne $config.console_session_id -or
            $ready.environment.process_token.integrity.name -ne 'system' -or $ready.environment.thread_desktop.name -ne 'Winlogon') { throw 'Same-session SYSTEM helper was not ready.' }
        $result.launch_requested = $true
        $result.launch_requested_utc = [DateTime]::UtcNow.ToString('o')
        Write-Json (Join-Path $worker 'result.json') $result
        try {
            $info = [Diagnostics.ProcessStartInfo]::new()
            $info.FileName = $protectedTarget
            $info.WorkingDirectory = $config.protected_stage
            $info.UseShellExecute = $true
            $info.Verb = 'runas'
            $info.WindowStyle = [Diagnostics.ProcessWindowStyle]::Hidden
            $target = [Diagnostics.Process]::new()
            $target.StartInfo = $info
            if (-not $target.Start()) { throw 'Shell elevation did not return a process.' }
            $result.launch_returned_process = $true
            $result.target_pid = $target.Id
            $result.target_exited = $target.WaitForExit(5000)
            if ($result.target_exited) { $result.target_exit_code = $target.ExitCode }
            else { $target.Kill(); $result.target_terminated_after_timeout = $true; $null = $target.WaitForExit(5000) }
        } catch { $result.launch_error = Get-ErrorEvidence $_ }
    } catch { $result.error = Get-ErrorEvidence $_ }
    finally {
        $result.completed = $true
        $result.finished_utc = [DateTime]::UtcNow.ToString('o')
        Write-Json (Join-Path $worker 'result.json') $result
        if ($null -ne $target) { $target.Dispose() }
    }
    if ($null -ne $result.error) { exit 1 }
    exit 0
}

if (-not $elevated) { throw 'Use the already authorized guest administrator management channel; this script never requests bootstrap elevation.' }
$runId = [DateTime]::UtcNow.ToString('yyyyMMddTHHmmssfffZ') + '-' + [Guid]::NewGuid().ToString('N')
$script:RunPath = Join-Path $artifacts ('uac-' + $runId)
New-RunDirectory $script:RunPath
$inbox = Join-Path $script:RunPath 'inbox'
New-RunDirectory $inbox
New-RunDirectory (Join-Path $script:RunPath 'worker') -WorkerWritable
$action = if ($AllowFixedProbeApproval) { 'approve_fixed_probe' } else { 'inspect_then_cancel' }
$taskPath = '\AnyRemoteLab\'
$taskName = 'UacTarget-' + [Guid]::NewGuid().ToString('N')
$script:Report = [ordered]@{
    schema_version = 1; run_directory = $script:RunPath; started_utc = [DateTime]::UtcNow.ToString('o'); phase = 'preflight';
    user_confirmed_sequence = $true; action = $action; allow_fixed_probe_approval = [bool]$AllowFixedProbeApproval;
    controller_pid = $PID; controller_session_id = [Diagnostics.Process]::GetCurrentProcess().SessionId;
    helper_maximum_seconds = 180; bootstrap_service_wait_maximum_seconds = 200; bootstrap_export_wait_maximum_seconds = 90;
    console_session_id = $null; bootstrap_pid = $null; protected_stage = $null; task_path = $taskPath; task_name = $taskName;
    helper_action = $null; expected_consent_pid = $null; worker_result = $null; external_cancel_required = $false;
    external_cancel_was_requested = $false; external_inspection_required = $false; unresolved_prompt_possible = $false;
    external_cancel_observed = $false; helper_control_verified = $false; outcome_verified = $false; success = $false; completed = $false; error = $null;
    cleanup_errors = @(); cleanup = [ordered]@{ task_removed = $false; service_stopped = $false; service_registration_absent = $false;
        bootstrap_exited = $false; bootstrap_exit_code = $null; protected_stage_removed = $false }; evidence_files = @();
    host_fallback = 'Only during awaiting_external_cancel, before its deadline, and after verifying this VM still shows the test prompt: record external-cancel.json before a VM-only Escape. Such a run never verifies helper control.'
}
$bootstrap = $null
$stage = $null
$state = $null
$taskRegistered = $false
$bootstrapStdout = $null
$bootstrapStderr = $null
$helperAttemptFailed = $false
Publish-Result
Write-Output $script:RunPath
try {
    $doctor = Get-Doctor $script:RunPath
    $script:Report.controller_doctor = $doctor
    $consoleSessionId = [uint32]$doctor.active_console_session_id
    if ($consoleSessionId -eq 0 -or $consoleSessionId -eq [uint32]::MaxValue) { throw 'No nonzero active console session.' }
    $script:Report.console_session_id = $consoleSessionId
    if ((Get-Service TermService).Status -ne 'Running') { throw 'TermService must already be running for session evidence.' }
    $bootstrapArgs = @('bootstrap', '--out', $inbox, '--session', [string]$consoleSessionId, '--seconds', '180', '--target-sha256', $hashes['target\debug\anyremote-uac-target.exe'])
    if ($AllowFixedProbeApproval) { $bootstrapArgs += '--allow-fixed-probe-approval' }
    $bootstrap = Start-FixedProcess (Join-Path $LabRoot 'target\debug\anyremote-uac.exe') $bootstrapArgs -RedirectOutput
    $bootstrapStdout = $bootstrap.StandardOutput.ReadToEndAsync()
    $bootstrapStderr = $bootstrap.StandardError.ReadToEndAsync()
    $script:Report.bootstrap_pid = $bootstrap.Id
    $script:Report.phase = 'waiting_for_helper'
    Publish-Result
    $readyDeadline = [DateTime]::UtcNow.AddSeconds(30)
    $programData = [Environment]::GetFolderPath([Environment+SpecialFolder]::CommonApplicationData)
    $ready = $null
    do {
        foreach ($candidate in @(Get-ChildItem -LiteralPath $programData -Directory -Filter "AnyRemoteUacProbe-$($bootstrap.Id)-*")) {
            Assert-Stage $candidate.FullName $bootstrap.Id
            $candidateState = Read-Json (Join-Path $candidate.FullName 'bootstrap.json')
            if ($null -eq $candidateState -or $candidateState.inbox -ne $inbox -and $candidateState.inbox -ne ('\\?\' + $inbox)) { continue }
            if ($candidateState.target_session -ne $consoleSessionId -or $candidateState.expected_target_sha256 -ne $hashes['target\debug\anyremote-uac-target.exe']) { throw 'Bootstrap request binding differs.' }
            $stage = $candidate.FullName
            $state = $candidateState
            $script:Report.protected_stage = $stage
            $ready = Read-Json (Join-Path $stage 'helper-ready.json')
        }
        if ($null -ne $ready) { break }
        if ($bootstrap.HasExited) { throw 'Bootstrap exited before helper readiness.' }
        Start-Sleep -Milliseconds 100
    } while ([DateTime]::UtcNow -lt $readyDeadline)
    if ($null -eq $ready -or $ready.ready -ne $true -or $ready.environment.process_session.id -ne $consoleSessionId -or
        $ready.environment.process_token.integrity.name -ne 'system' -or $ready.environment.thread_desktop.name -ne 'Winlogon') { throw 'Helper readiness did not prove the intended SYSTEM/session/desktop context.' }
    if ($state.allow_fixed_probe_approval -ne [bool]$AllowFixedProbeApproval) { throw 'Protected approval permission differs from the confirmed action.' }
    $script:Report.helper_ready = $ready
    $baseline = @(Get-ChildItem -LiteralPath $stage -Directory -Filter 'consent-*' | ForEach-Object Name)
    $request = [ordered]@{ schema_version = 1; run_directory = $script:RunPath; user_confirmed_sequence = $true;
        user_sid = $identity.User.Value; console_session_id = $consoleSessionId; bootstrap_pid = $bootstrap.Id; protected_stage = $stage;
        target_sha256 = $hashes['target\debug\anyremote-uac-target.exe']; runner_sha256 = (Get-FileHash -LiteralPath $PSCommandPath -Algorithm SHA256).Hash;
        action = $action; expires_utc = [DateTime]::UtcNow.AddSeconds(160).ToString('o') }
    Write-Json (Join-Path $script:RunPath 'request.json') $request -CreateNew
    Assert-Protected (Join-Path $script:RunPath 'request.json')
    $scheduler = New-Object -ComObject Schedule.Service
    $scheduler.Connect()
    $folder = $scheduler.GetFolder($taskPath.TrimEnd('\'))
    $taskSddl = "O:BAG:BAD:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;GRGX;;;$($identity.User.Value))"
    if ($null -ne (Get-ScheduledTask -TaskPath $taskPath -TaskName $taskName -ErrorAction SilentlyContinue)) { throw 'Unique task already exists.' }
    # Only this fixed task's PowerShell process bypasses script policy. No
    # LocalMachine/CurrentUser policy is changed in the new guest.
    $arguments = '-NoLogo -NoProfile -NonInteractive -ExecutionPolicy Bypass -WindowStyle Hidden -File "{0}" -InternalTarget -RunDirectory "{1}"' -f $PSCommandPath,$script:RunPath
    $taskAction = New-ScheduledTaskAction -Execute (Join-Path $LabRoot 'pwsh\pwsh.exe') -Argument $arguments -WorkingDirectory $LabRoot
    $principal = New-ScheduledTaskPrincipal -UserId ($env:COMPUTERNAME + '\AnyRemoteLab') -LogonType Interactive -RunLevel Limited
    $settings = New-ScheduledTaskSettingsSet -ExecutionTimeLimit ([TimeSpan]::FromMinutes(4)) -MultipleInstances IgnoreNew -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries
    $null = Register-ScheduledTask -TaskPath $taskPath -TaskName $taskName -Action $taskAction -Principal $principal -Settings $settings -Description ('One authorized fixed UAC target for run ' + $runId)
    $taskRegistered = $true
    $registered = $folder.GetTask($taskName)
    $registered.SetSecurityDescriptor($taskSddl, 0x10)
    $taskAcl = [Security.AccessControl.RawSecurityDescriptor]::new($registered.GetSecurityDescriptor(7))
    if ($taskAcl.Owner.Value -ne 'S-1-5-32-544' -or $null -eq $taskAcl.DiscretionaryAcl) { throw 'Temporary task ACL verification failed.' }
    foreach ($ace in $taskAcl.DiscretionaryAcl) {
        if ($ace.AceQualifier -eq 'AccessAllowed' -and $ace.SecurityIdentifier.Value -notin @('S-1-5-18','S-1-5-32-544') -and
            (($ace.AccessMask -band 0x500D0156) -ne 0)) { throw 'Temporary task permits untrusted changes.' }
    }
    $script:Report.phase = 'watching_for_fixed_target'
    Publish-Result
    Start-ScheduledTask -TaskPath $taskPath -TaskName $taskName
    $watchDeadline = [DateTime]::UtcNow.AddSeconds(45)
    $selected = $null
    do {
        $candidatePrompts = @()
        foreach ($directory in @(Get-ChildItem -LiteralPath $stage -Directory -Filter 'consent-*')) {
            if ($baseline -contains $directory.Name) { continue }
            $prompt = Read-Json (Join-Path $directory.FullName 'prompt.json')
            if ($null -eq $prompt -or $prompt.uia['complete'] -ne $true -or $prompt.uia['truncated'] -eq $true -or
                $prompt.uia.process_image -ne (Join-Path $env:windir 'System32\consent.exe') -or
                $prompt.expected_consent_pid -ne $prompt.uia.expected_pid -or $prompt.expected_consent_pid -ne $prompt.uia.root.process_id) { continue }
            $names = @(Get-ProgramNames $prompt.uia.root)
            if ($names.Count -eq 1 -and $names[0] -ceq 'anyremote-uac-target.exe') { $candidatePrompts += $prompt }
        }
        if ($candidatePrompts.Count -gt 1) { throw 'Multiple matching new consent prompts; no command was published.' }
        if ($candidatePrompts.Count -eq 1) { $selected = $candidatePrompts[0]; break }
        $workerResult = Read-Json (Join-Path $script:RunPath 'worker\result.json')
        if ($null -ne $workerResult -and $workerResult.completed) { throw 'Target task ended before a uniquely attributable consent prompt.' }
        Start-Sleep -Milliseconds 100
    } while ([DateTime]::UtcNow -lt $watchDeadline)
    if ($null -eq $selected) { throw 'No unique fixed target prompt within 45 seconds.' }
    $consentPid = [uint32]$selected.expected_consent_pid
    $script:Report.expected_consent_pid = $consentPid
    $script:Report.initial_prompt = $selected
    # The helper repeats same-session, unlocked-WTS, foreground and image checks.
    Write-Json (Join-Path $inbox 'command.json') @{ action = $action; expected_pid = $consentPid } -CreateNew
    $script:Report.command_published_utc = [DateTime]::UtcNow.ToString('o')
    $script:Report.phase = 'waiting_for_helper_action'
    Publish-Result
    $actionDeadline = [DateTime]::UtcNow.AddSeconds(30)
    do {
        $response = Read-Json (Join-Path $stage 'action-00.json')
        if ($null -ne $response) { break }
        Start-Sleep -Milliseconds 100
    } while ([DateTime]::UtcNow -lt $actionDeadline)
    $script:Report.helper_action = $response
    if ($null -eq $response -or $response.command.expected_pid -ne $consentPid -or
        $response.command.action -cne $action -or $response.response.success -ne $true) {
        $helperAttemptFailed = $true
        throw 'The helper did not report a successful guarded action.'
    }
    $finishDeadline = [DateTime]::UtcNow.AddSeconds(10)
    do {
        $workerResult = Read-Json (Join-Path $script:RunPath 'worker\result.json')
        if ($null -ne $workerResult -and $workerResult.completed) { break }
        Start-Sleep -Milliseconds 100
    } while ([DateTime]::UtcNow -lt $finishDeadline)
    if ($null -eq $workerResult -or -not $workerResult.completed) { throw 'Target launcher did not complete after helper input.' }
    $script:Report.worker_result = $workerResult
    $script:Report.consent_process_exited = $null -eq (Get-Process -Id $consentPid -ErrorAction SilentlyContinue)
    $targetResult = Read-Json (Join-Path $stage 'target-result.json')
    $script:Report.target_result = $targetResult
    if ($AllowFixedProbeApproval) {
        $outcomeVerified = $workerResult.launch_returned_process -eq $true -and $workerResult.target_exited -eq $true -and
            $workerResult.target_exit_code -eq 0 -and $null -ne $targetResult -and $targetResult.ran -eq $true -and
            $targetResult.environment.process_token.elevated -eq $true -and $targetResult.environment.process_session.id -eq $consoleSessionId -and
            $targetResult.executable -eq (Join-Path $stage 'anyremote-uac-target.exe')
    } else {
        $outcomeVerified = $workerResult.launch_requested -eq $true -and $workerResult.launch_returned_process -eq $false -and
            $null -ne $workerResult.launch_error -and $workerResult.launch_error.native_error_1223_observed -eq $true -and
            $null -eq $workerResult.error -and $null -eq $targetResult
    }
    $script:Report.outcome_verified = [bool]($outcomeVerified -and $script:Report.consent_process_exited)
    $script:Report.capture_has_nonuniform_output = $selected.capture['captured_outputs'] -gt 0
    $script:Report.capture_scope = 'Nonuniform pixels are not automatic recognition of prompt contents; inspect exported PNGs.'
    if (-not $script:Report.outcome_verified) { throw 'Target outcome did not corroborate helper input.' }
} catch {
    $script:Report.error = Get-ErrorEvidence $_
    $script:Report.helper_attempt_failed = $helperAttemptFailed
    $workerResult = Read-Json (Join-Path $script:RunPath 'worker\result.json')
    $script:Report.worker_result = $workerResult
    if ($taskRegistered -and $null -ne $workerResult -and $workerResult.launch_requested -eq $true -and -not $workerResult.completed) {
        Request-ExternalCancel $_.Exception.Message
        $graceDeadline = [DateTime]::UtcNow.AddSeconds($ExternalCancelGraceSeconds)
        do {
            $workerResult = Read-Json (Join-Path $script:RunPath 'worker\result.json')
            if ($null -ne $workerResult -and $workerResult.completed) { break }
            Start-Sleep -Milliseconds 200
        } while ([DateTime]::UtcNow -lt $graceDeadline)
        $script:Report.worker_result = $workerResult
    }
    $script:Report.unresolved_prompt_possible = $null -ne $workerResult -and $workerResult.launch_requested -eq $true -and -not $workerResult.completed
    $script:Report.external_inspection_required = $script:Report.unresolved_prompt_possible
} finally {
    # The cancellation window is over. A late controller must inspect current VM
    # state instead of sending Escape to a desktop that may already have changed.
    $script:Report.external_cancel_required = $false
    $script:Report.phase = 'cleanup'
    try { Publish-Result } catch { $script:Report.cleanup_errors += "Publish cleanup state: $($_.Exception.Message)" }
    if ($taskRegistered) {
        try {
            $task = Get-ScheduledTask -TaskPath $taskPath -TaskName $taskName
            if ($task.Actions.Count -ne 1 -or $task.Actions[0].Arguments -ne $arguments -or $task.Actions[0].Execute -ne (Join-Path $LabRoot 'pwsh\pwsh.exe')) { throw 'Temporary task definition changed; refusing to stop another action.' }
            $taskWaitDeadline = [DateTime]::UtcNow.AddSeconds(3)
            # Let a worker that has just published its final result finish naturally.
            while ([string]$task.State -in @('Running','Queued') -and $null -ne $script:Report.worker_result -and
                $script:Report.worker_result.completed -and [DateTime]::UtcNow -lt $taskWaitDeadline) {
                Start-Sleep -Milliseconds 100
                $task = Get-ScheduledTask -TaskPath $taskPath -TaskName $taskName
            }
            $script:Report.task_stop_requested = [string]$task.State -in @('Running','Queued')
            if ($script:Report.task_stop_requested) {
                Stop-ScheduledTask -TaskPath $taskPath -TaskName $taskName
                $taskWaitDeadline = [DateTime]::UtcNow.AddSeconds(5)
                do {
                    $task = Get-ScheduledTask -TaskPath $taskPath -TaskName $taskName
                    if ([string]$task.State -notin @('Running','Queued')) { break }
                    Start-Sleep -Milliseconds 100
                } while ([DateTime]::UtcNow -lt $taskWaitDeadline)
            }
            $script:Report.task_state_before_removal = [string]$task.State
            $script:Report.task_last_result = (Get-ScheduledTaskInfo -TaskPath $taskPath -TaskName $taskName).LastTaskResult
            if ([string]$task.State -in @('Running','Queued')) { throw 'Own task did not stop within five seconds; retain its registration for recovery.' }
            Unregister-ScheduledTask -TaskPath $taskPath -TaskName $taskName -Confirm:$false
            $script:Report.cleanup.task_removed = $null -eq (Get-ScheduledTask -TaskPath $taskPath -TaskName $taskName -ErrorAction SilentlyContinue)
        } catch { $script:Report.cleanup_errors += "Temporary task cleanup: $($_.Exception.Message)" }
    }
    try { Write-Json (Join-Path $inbox 'stop') @{ utc = [DateTime]::UtcNow.ToString('o') } } catch { $script:Report.cleanup_errors += "Signal own helper: $($_.Exception.Message)" }
    if ($null -ne $stage -and $null -ne $bootstrap) {
        try {
            Assert-Stage $stage $bootstrap.Id
            $stopDeadline = [DateTime]::UtcNow.AddSeconds(30)
            do {
                $state = Read-Json (Join-Path $stage 'bootstrap.json')
                if ($null -ne $state -and $state['service_stopped'] -eq $true -and $state['finished_unix_ms']) { break }
                Start-Sleep -Milliseconds 200
            } while ([DateTime]::UtcNow -lt $stopDeadline)
            $script:Report.cleanup.service_stopped = $null -ne $state -and $state['service_stopped'] -eq $true
            if (-not $script:Report.cleanup.service_stopped) { throw 'Bootstrap has not confirmed service stop; stage retained for this run.' }
            if ($state.service_name -notmatch "^AnyRemoteUacProbe-$($bootstrap.Id)-[0-9]+$") { throw 'Unexpected service name in protected bootstrap evidence.' }
            $script:Report.bootstrap_final = $state
            $evidence = Join-Path $script:RunPath 'evidence'
            New-RunDirectory $evidence
            $queue = [Collections.Generic.Stack[string]]::new()
            $queue.Push($stage)
            while ($queue.Count -gt 0) {
                $directory = $queue.Pop()
                foreach ($entry in [IO.DirectoryInfo]::new($directory).GetFileSystemInfos()) {
                    if ($entry.Attributes -band [IO.FileAttributes]::ReparsePoint) { throw 'Evidence reparse point refused.' }
                    $relative = $entry.FullName.Substring($stage.Length).TrimStart('\')
                    $destination = Join-Path $evidence $relative
                    if ($entry.Attributes -band [IO.FileAttributes]::Directory) { $null = [IO.Directory]::CreateDirectory($destination); $queue.Push($entry.FullName) }
                    elseif ($entry.Extension -ine '.exe') {
                        [IO.File]::Copy($entry.FullName, $destination, $false)
                        $hash = (Get-FileHash -LiteralPath $entry.FullName -Algorithm SHA256).Hash
                        if ((Get-FileHash -LiteralPath $destination -Algorithm SHA256).Hash -ne $hash) { throw "Evidence export hash mismatch: $relative" }
                        $script:Report.evidence_files += @{ path = $relative; bytes = $entry.Length; sha256 = $hash }
                    }
                }
            }
            Publish-Result
            Write-Json (Join-Path $inbox 'exported') @{ utc = [DateTime]::UtcNow.ToString('o') }
            $script:Report.cleanup.bootstrap_exited = $bootstrap.WaitForExit(15000)
            if ($script:Report.cleanup.bootstrap_exited) { $script:Report.cleanup.bootstrap_exit_code = $bootstrap.ExitCode }
            $script:Report.cleanup.protected_stage_removed = -not [IO.Directory]::Exists($stage)
            $script:Report.cleanup.service_registration_absent = $null -eq (Get-Service -Name $state.service_name -ErrorAction SilentlyContinue)
            if (-not $script:Report.cleanup.bootstrap_exited -or -not $script:Report.cleanup.protected_stage_removed -or
                -not $script:Report.cleanup.service_registration_absent) { throw 'This run did not fully finish bootstrap/service/stage cleanup.' }
        } catch { $script:Report.cleanup_errors += "Bootstrap/evidence cleanup: $($_.Exception.Message)" }
    }
    if ($null -ne $bootstrap) {
        try {
            if ($bootstrap.HasExited) {
                $script:Report.cleanup.bootstrap_exited = $true
                $script:Report.cleanup.bootstrap_exit_code = $bootstrap.ExitCode
                [IO.File]::WriteAllText((Join-Path $script:RunPath 'bootstrap.stdout.txt'), $bootstrapStdout.GetAwaiter().GetResult())
                [IO.File]::WriteAllText((Join-Path $script:RunPath 'bootstrap.stderr.txt'), $bootstrapStderr.GetAwaiter().GetResult())
            } else { $script:Report.cleanup_errors += 'Owned bootstrap remains bounded by its 200-second service wait and subsequent 90-second export wait; inspect retained stage.' }
        } catch { $script:Report.cleanup_errors += "Bootstrap process evidence: $($_.Exception.Message)" }
        $bootstrap.Dispose()
    }
    $script:Report.external_cancel_observed = [IO.File]::Exists((Join-Path $script:RunPath 'external-cancel.json'))
    $script:Report.helper_control_verified = $null -eq $script:Report.error -and -not $script:Report.external_cancel_observed -and
        $null -ne $script:Report.helper_action -and $script:Report.helper_action.response.success -eq $true -and $script:Report.outcome_verified -eq $true
    $script:Report.success = $script:Report.helper_control_verified -and $script:Report.cleanup_errors.Count -eq 0 -and $script:Report.cleanup.task_removed -and
        $script:Report.cleanup.service_stopped -and $script:Report.cleanup.service_registration_absent -and $script:Report.cleanup.bootstrap_exited -and
        $script:Report.cleanup.bootstrap_exit_code -eq 0 -and $script:Report.cleanup.protected_stage_removed
    $script:Report.completed = $true
    $script:Report.controller_exit_code = if ($script:Report.success) { 0 } else { 1 }
    $script:Report.phase = if ($script:Report.success) { 'complete' } else { 'failed' }
    $script:Report.finished_utc = [DateTime]::UtcNow.ToString('o')
    Publish-Result
}
Write-Output (Join-Path $script:RunPath 'result.json')
if (-not $script:Report.success) { exit 1 }
exit 0
