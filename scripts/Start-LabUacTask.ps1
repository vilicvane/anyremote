#Requires -Version 7.0
[CmdletBinding()]
param(
    [switch] $UserConfirmedSequence,
    [switch] $AllowFixedProbeApproval
)

# Guest-only launcher. A scheduled task owns the UAC wrapper independently of
# this short PSDirect request. Task and launch evidence remain for verification;
# the operator unregisters this exact task after the wrapper has completed.
if (-not $UserConfirmedSequence) { throw 'Confirm this guest UAC sequence before passing -UserConfirmedSequence.' }
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$LabRoot = 'C:\AnyRemoteLab'
$Runner = 'C:\AnyRemoteLab\scripts\Invoke-LabUacProbe.ps1'
$RunnerSha256 = '1001d872767d3b8f76c12084372024470a2499750ef4c6f6fc6ce3b078cc8efa'
$Pwsh = 'C:\AnyRemoteLab\pwsh\pwsh.exe'
$TaskPath = '\AnyRemoteLab\'

function Assert-NoReparse([string] $Path) {
    $item = Get-Item -LiteralPath $Path -Force
    while ($null -ne $item) {
        if ($item.Attributes -band [IO.FileAttributes]::ReparsePoint) { throw "Reparse point refused: $($item.FullName)" }
        $item = if ($item -is [IO.FileInfo]) { $item.Directory } else { $item.Parent }
    }
}
function Assert-Protected([string] $Path) {
    Assert-NoReparse $Path
    $acl = Get-Acl -LiteralPath $Path
    $trusted = @('S-1-5-18','S-1-5-32-544')
    if ($acl.GetOwner([Security.Principal.SecurityIdentifier]).Value -notin $trusted) { throw "Untrusted owner: $Path" }
    $raw = [Security.AccessControl.RawSecurityDescriptor]::new($acl.GetSecurityDescriptorBinaryForm(), 0)
    if ($null -eq $raw.DiscretionaryAcl) { throw "Null DACL: $Path" }
    foreach ($rule in $acl.GetAccessRules($true,$true,[Security.Principal.SecurityIdentifier])) {
        if ($rule.AccessControlType -eq 'Allow' -and $rule.IdentityReference.Value -notin $trusted -and
            (([int64]$rule.FileSystemRights -band [int64]0x500D0156) -ne 0)) { throw "Untrusted write access: $Path" }
    }
}
function New-LaunchDirectory([string] $Path, [Security.Principal.SecurityIdentifier] $UserSid) {
    Assert-NoReparse (Split-Path -Parent $Path)
    if (Test-Path -LiteralPath $Path) { throw 'Refuse an existing launch directory.' }
    $acl = [Security.AccessControl.DirectorySecurity]::new()
    $acl.SetOwner([Security.Principal.SecurityIdentifier]::new('S-1-5-32-544'))
    $acl.SetAccessRuleProtection($true,$false)
    $inherit = [Security.AccessControl.InheritanceFlags]'ContainerInherit, ObjectInherit'
    foreach ($sid in @('S-1-5-18','S-1-5-32-544')) {
        $acl.AddAccessRule([Security.AccessControl.FileSystemAccessRule]::new(
            [Security.Principal.SecurityIdentifier]::new($sid),[Security.AccessControl.FileSystemRights]::FullControl,
            $inherit,[Security.AccessControl.PropagationFlags]::None,[Security.AccessControl.AccessControlType]::Allow))
    }
    $acl.AddAccessRule([Security.AccessControl.FileSystemAccessRule]::new($UserSid,[Security.AccessControl.FileSystemRights]::ReadAndExecute,
        $inherit,[Security.AccessControl.PropagationFlags]::None,[Security.AccessControl.AccessControlType]::Allow))
    $null = [IO.FileSystemAclExtensions]::Create([IO.DirectoryInfo]::new($Path),$acl)
    Assert-Protected $Path
}
function Write-NewLaunchRecord([string] $Path, $Value) {
    Assert-Protected (Split-Path -Parent $Path)
    $bytes = [Text.UTF8Encoding]::new($false).GetBytes(($Value | ConvertTo-Json -Depth 16))
    $stream = [IO.FileStream]::new($Path,[IO.FileMode]::CreateNew,[IO.FileAccess]::Write,[IO.FileShare]::None)
    try { $stream.Write($bytes,0,$bytes.Length); $stream.Flush($true) } finally { $stream.Dispose() }
    $acl = Get-Acl -LiteralPath $Path
    $acl.SetOwner([Security.Principal.SecurityIdentifier]::new('S-1-5-32-544'))
    Set-Acl -LiteralPath $Path -AclObject $acl
    Assert-Protected $Path
}
function Assert-TaskAcl($Task, [string] $UserSid) {
    $raw = [Security.AccessControl.RawSecurityDescriptor]::new($Task.GetSecurityDescriptor(7))
    if ($raw.Owner.Value -ne 'S-1-5-32-544' -or $null -eq $raw.DiscretionaryAcl) { throw 'Task owner/DACL verification failed.' }
    foreach ($ace in $raw.DiscretionaryAcl) {
        if ($ace.AceQualifier -eq 'AccessAllowed' -and $ace.SecurityIdentifier.Value -notin @('S-1-5-18','S-1-5-32-544')) {
            if ($ace.SecurityIdentifier.Value -ne $UserSid -or (($ace.AccessMask -band 0x500D0156) -ne 0)) {
                throw 'Task permits an unexpected principal or untrusted modification.'
            }
        }
    }
}

if ($PSVersionTable.PSEdition -ne 'Core' -or -not [Environment]::Is64BitProcess) { throw '64-bit PowerShell 7 is required.' }
$identity = [Security.Principal.WindowsIdentity]::GetCurrent()
if (-not [Security.Principal.WindowsPrincipal]::new($identity).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
    throw 'Use the already elevated guest management channel; this script never elevates itself.'
}
$computer = Get-CimInstance -ClassName Win32_ComputerSystem
$os = Get-CimInstance -ClassName Win32_OperatingSystem
if ($env:COMPUTERNAME -ne 'ANYREMOTE-LAB' -or $computer.Manufacturer -ne 'Microsoft Corporation' -or
    $computer.Model -ne 'Virtual Machine' -or $os.ProductType -ne 1 -or $os.OperatingSystemSKU -ne 48 -or
    [int]$os.BuildNumber -lt 22000) { throw 'Only the dedicated Windows 11 Pro Hyper-V guest is accepted.' }
if ([IO.Path]::GetFullPath($PSCommandPath) -ne 'C:\AnyRemoteLab\scripts\Start-LabUacTask.ps1') {
    throw 'Deploy this launcher at its fixed protected guest path.'
}
$manifestPath = Join-Path $LabRoot 'payload-manifest.json'
$bundlePath = Join-Path $LabRoot 'bundle-files.json'
foreach ($path in @($LabRoot,$PSScriptRoot,$PSCommandPath,$Runner,$manifestPath,$bundlePath,(Split-Path -Parent $Pwsh),$Pwsh)) {
    Assert-Protected $path
}
$manifest = Get-Content -LiteralPath $manifestPath -Raw | ConvertFrom-Json
if ($manifest.lab_root -ne $LabRoot -or $manifest.computer_name -ne 'ANYREMOTE-LAB' -or $manifest.user -ne 'AnyRemoteLab' -or
    $identity.User.Value -ne $manifest.user_sid -or $manifest.task_path -ne $TaskPath) { throw 'Initialized lab identity differs from this launcher.' }
$user = Get-LocalUser -Name 'AnyRemoteLab'
if (-not $user.Enabled -or $user.SID.Value -ne $manifest.user_sid -or $user.SID.Value.EndsWith('-500')) { throw 'Dedicated lab user identity changed.' }
$bundle = Get-Content -LiteralPath $bundlePath -Raw | ConvertFrom-Json
$pwshEntries = @($bundle.files | Where-Object { $_.path.Replace('/','\') -eq 'pwsh\pwsh.exe' })
if ($pwshEntries.Count -ne 1 -or $pwshEntries[0].sha256 -notmatch '^[a-fA-F0-9]{64}$') { throw 'Missing unique protected PowerShell hash.' }
if ((Get-FileHash -LiteralPath $Pwsh -Algorithm SHA256).Hash -ne $pwshEntries[0].sha256 -or
    (Get-FileHash -LiteralPath $Runner -Algorithm SHA256).Hash -ne $RunnerSha256) { throw 'Fixed task executable/script hash mismatch.' }

$launchId = [DateTime]::UtcNow.ToString('yyyyMMddTHHmmssfffZ') + '-' + [Guid]::NewGuid().ToString('N')
$launchDirectory = Join-Path $LabRoot ('artifacts\uac-task-launch-' + $launchId)
New-LaunchDirectory $launchDirectory $user.SID
$taskName = 'UacController-' + [Guid]::NewGuid().ToString('N')
$arguments = '-NoLogo -NoProfile -NonInteractive -ExecutionPolicy Bypass -WindowStyle Hidden -File "C:\AnyRemoteLab\scripts\Invoke-LabUacProbe.ps1" -UserConfirmedSequence'
if ($AllowFixedProbeApproval) { $arguments += ' -AllowFixedProbeApproval' }
$record = [ordered]@{
    schema_version=1; launch_id=$launchId; launch_directory=$launchDirectory; task_path=$TaskPath; task_name=$taskName;
    user_sid=$user.SID.Value; user_confirmed_sequence=$true; allow_fixed_probe_approval=[bool]$AllowFixedProbeApproval;
    created_utc=[DateTime]::UtcNow.ToString('o'); executable=$Pwsh; executable_sha256=$pwshEntries[0].sha256;
    runner=$Runner; runner_sha256=$RunnerSha256; logon_type='InteractiveToken'; run_level='Highest';
    execution_limit_seconds=360; automatic_triggers=0; automatic_retries=0; phase='prepared';
    result_directory_parent='C:\AnyRemoteLab\artifacts'; result_directory_pattern='^uac-[0-9TZ]+-[a-f0-9]{32}$';
    cleanup='After verifying wrapper completion/result, unregister only the recorded task. This launcher never removes it.'
}
Write-NewLaunchRecord (Join-Path $launchDirectory 'prepared.json') $record
try {
    $scheduler = New-Object -ComObject Schedule.Service
    $scheduler.Connect()
    $folder = $scheduler.GetFolder($TaskPath.TrimEnd('\'))
    Assert-TaskAcl $folder $user.SID.Value
    if (@($folder.GetTasks(1) | Where-Object { $_.Name -eq $taskName }).Count -ne 0) { throw 'Refuse an existing task.' }
    $definition = $scheduler.NewTask(0)
    $definition.RegistrationInfo.Description = 'One confirmed fixed AnyRemote guest UAC sequence. Retain for outcome verification.'
    $definition.Principal.UserId = $user.SID.Value
    $definition.Principal.LogonType = 3 # TASK_LOGON_INTERACTIVE_TOKEN; no password is stored.
    $definition.Principal.RunLevel = 1 # TASK_RUNLEVEL_HIGHEST.
    $definition.Settings.Enabled = $true
    $definition.Settings.AllowDemandStart = $true
    $definition.Settings.StartWhenAvailable = $false
    $definition.Settings.ExecutionTimeLimit = 'PT6M'
    $definition.Settings.MultipleInstances = 2 # IgnoreNew; no automatic retries.
    $definition.Settings.RestartCount = 0
    $definition.Settings.DisallowStartIfOnBatteries = $false
    $definition.Settings.StopIfGoingOnBatteries = $false
    $definition.Settings.RunOnlyIfIdle = $false
    $definition.Settings.RunOnlyIfNetworkAvailable = $false
    $action = $definition.Actions.Create(0) # TASK_ACTION_EXEC.
    $action.Path = $Pwsh
    $action.Arguments = $arguments
    $action.WorkingDirectory = $LabRoot
    if ($definition.Triggers.Count -ne 0) { throw 'Task unexpectedly has an automatic trigger.' }
    $sddl = "O:BAG:BAD:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;GRGX;;;$($user.SID.Value))"
    # TASK_CREATE | TASK_DONT_ADD_PRINCIPAL_ACE: reject collisions and install
    # the restricted ACL during registration, before the first possible run.
    $task = $folder.RegisterTaskDefinition($taskName,$definition,0x12,$user.SID.Value,$null,3,$sddl)
    $record.phase = 'registered'
    Write-NewLaunchRecord (Join-Path $launchDirectory 'registered.json') $record
    Assert-TaskAcl $task $user.SID.Value
    $actual = $task.Definition
    if ($actual.Principal.LogonType -ne 3 -or $actual.Principal.RunLevel -ne 1 -or $actual.Triggers.Count -ne 0 -or
        $actual.Actions.Count -ne 1 -or $actual.Actions.Item(1).Path -ne $Pwsh -or $actual.Actions.Item(1).Arguments -cne $arguments -or
        $actual.Settings.ExecutionTimeLimit -ne 'PT6M' -or $actual.Settings.RestartCount -ne 0) { throw 'Registered task differs from the fixed definition.' }
    $record.phase = 'start_requested'
    $record.start_requested_utc = [DateTime]::UtcNow.ToString('o')
    Write-NewLaunchRecord (Join-Path $launchDirectory 'start-requested.json') $record
    $running = $task.Run($null)
    $record.phase = 'start_accepted'
    $record.start_accepted_utc = [DateTime]::UtcNow.ToString('o')
    $record.instance_guid = $running.InstanceGuid
    $record.scheduler_state = [int]$running.State
    $record.wrapper_outcome_verified = $false
    Write-NewLaunchRecord (Join-Path $launchDirectory 'started.json') $record
    [pscustomobject]$record
} catch {
    $record.failure_utc = [DateTime]::UtcNow.ToString('o')
    $record.error_type = $_.Exception.GetType().FullName
    $record.error_hresult = $_.Exception.HResult
    Write-NewLaunchRecord (Join-Path $launchDirectory 'failure.json') $record
    throw "Guest UAC task launch is not confirmed. Inspect $launchDirectory and the recorded task before retrying."
}
