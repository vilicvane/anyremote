#Requires -Version 5.1
[CmdletBinding()]
param(
    [ValidatePattern('^C:\\AnyRemoteLab(?:-[A-Za-z0-9_-]{1,32})?$')]
    [string] $LabRoot = 'C:\AnyRemoteLab',
    [Parameter(Mandatory)]
    [ValidatePattern('^[0-9a-fA-F]{64}$')]
    [string] $ExpectedProviderSha256,
    [switch] $UserConfirmedLabSetup
)

# Guest-only preparation. Invoke through PowerShell Direct after copying the
# payload. This registers tasks but never starts them or restarts a service.
if (-not $UserConfirmedLabSetup) { throw 'Guest lab setup must be explicitly authorized with -UserConfirmedLabSetup.' }
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

function Assert-NoReparse([string] $Path) {
    $item = [IO.FileInfo]::new($Path)
    if (-not $item.Exists) { $item = [IO.DirectoryInfo]::new($Path) }
    while ($null -ne $item) {
        if ($item.Exists -and ($item.Attributes -band [IO.FileAttributes]::ReparsePoint)) { throw "Reparse point is not allowed: $($item.FullName)" }
        if ($item -is [IO.FileInfo]) { $item = $item.Directory } else { $item = $item.Parent }
    }
}

function Get-LabTree([string] $Path) {
    Assert-NoReparse $Path
    foreach ($item in Get-ChildItem -LiteralPath $Path -Force) {
        if ($item.Attributes -band [IO.FileAttributes]::ReparsePoint) { throw "Reparse point is not allowed: $($item.FullName)" }
        $item
        if ($item.PSIsContainer) { Get-LabTree $item.FullName }
    }
}

function Set-LabAcl([string] $Path, [switch] $WritableData) {
    Assert-NoReparse $Path
    $directory = [IO.Directory]::Exists($Path)
    $acl = if ($directory) { [Security.AccessControl.DirectorySecurity]::new() } else { [Security.AccessControl.FileSecurity]::new() }
    $acl.SetOwner([Security.Principal.SecurityIdentifier]::new('S-1-5-32-544'))
    $acl.SetAccessRuleProtection($true, $false)
    $inherit = if ($directory) { [Security.AccessControl.InheritanceFlags]'ContainerInherit, ObjectInherit' } else { [Security.AccessControl.InheritanceFlags]::None }
    foreach ($sid in @('S-1-5-18', 'S-1-5-32-544')) {
        $acl.AddAccessRule([Security.AccessControl.FileSystemAccessRule]::new(
            [Security.Principal.SecurityIdentifier]::new($sid), [Security.AccessControl.FileSystemRights]::FullControl,
            $inherit, [Security.AccessControl.PropagationFlags]::None, [Security.AccessControl.AccessControlType]::Allow))
    }
    $rights = if ($WritableData) { [Security.AccessControl.FileSystemRights]::Modify } else { [Security.AccessControl.FileSystemRights]::ReadAndExecute }
    $acl.AddAccessRule([Security.AccessControl.FileSystemAccessRule]::new(
        $script:LabUserSid, $rights, $inherit, [Security.AccessControl.PropagationFlags]::None, [Security.AccessControl.AccessControlType]::Allow))
    Set-Acl -LiteralPath $Path -AclObject $acl
    $verified = Get-Acl -LiteralPath $Path
    if (-not $verified.AreAccessRulesProtected -or $verified.GetOwner([Security.Principal.SecurityIdentifier]).Value -ne 'S-1-5-32-544') {
        throw "Protected ACL verification failed: $Path"
    }
}

function Write-LabJson([string] $Path, $Value) {
    Assert-NoReparse $Path
    $temporary = Join-Path (Split-Path -Parent $Path) ('.lab-json-' + [Guid]::NewGuid().ToString('N') + '.tmp')
    $stream = $null
    $created = $false
    try {
        $bytes = [Text.UTF8Encoding]::new($false).GetBytes(($Value | ConvertTo-Json -Depth 24))
        $stream = [IO.FileStream]::new($temporary, [IO.FileMode]::CreateNew, [IO.FileAccess]::Write, [IO.FileShare]::None)
        $created = $true
        $stream.Write($bytes, 0, $bytes.Length)
        $stream.Flush($true)
        $stream.Dispose()
        $stream = $null
        Set-LabAcl $temporary
        # Pass a real null backup name; PowerShell converts ordinary $null to an empty string.
        if ([IO.File]::Exists($Path)) { [IO.File]::Replace($temporary, $Path, [System.Management.Automation.Language.NullString]::Value) } else { [IO.File]::Move($temporary, $Path) }
        $created = $false
    } finally {
        if ($null -ne $stream) { $stream.Dispose() }
        if ($created -and [IO.File]::Exists($temporary)) { [IO.File]::Delete($temporary) }
    }
}

$identity = [Security.Principal.WindowsIdentity]::GetCurrent()
$admin = [Security.Principal.WindowsPrincipal]::new($identity)
if (-not [Environment]::Is64BitProcess -or -not [Environment]::Is64BitOperatingSystem -or
    -not $admin.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
    throw 'Guest initialization requires an elevated 64-bit PowerShell process.'
}
$computer = Get-CimInstance -ClassName Win32_ComputerSystem
$os = Get-CimInstance -ClassName Win32_OperatingSystem
$product = Get-ItemProperty -LiteralPath 'HKLM:\SOFTWARE\Microsoft\Windows NT\CurrentVersion'
if ($env:COMPUTERNAME -ne 'ANYREMOTE-LAB' -or $computer.Name -ne 'ANYREMOTE-LAB' -or
    $computer.Manufacturer -ne 'Microsoft Corporation' -or $computer.Model -ne 'Virtual Machine' -or
    $os.ProductType -ne 1 -or $os.OperatingSystemSKU -ne 48 -or [int]$os.BuildNumber -lt 22000 -or
    $product.EditionID -ne 'Professional') {
    throw 'This initializer only accepts the new ANYREMOTE-LAB Hyper-V Windows 11 Pro guest.'
}
$runtimeFiles = @('C:\Windows\System32\vcruntime140.dll', 'C:\Windows\System32\vcruntime140_1.dll')
foreach ($path in $runtimeFiles) {
    if (-not [IO.File]::Exists($path)) { throw 'The guest VC++ x64 runtime is not ready. Install the host-reviewed redist before lab initialization; this script never downloads or installs it.' }
}
$LabRoot = [IO.Path]::GetFullPath($LabRoot).TrimEnd('\')
Assert-NoReparse $LabRoot
if (-not [IO.Directory]::Exists($LabRoot)) { throw 'Copy the lab payload before initialization.' }
$labUser = Get-LocalUser -Name 'AnyRemoteLab'
if (-not $labUser.Enabled -or $labUser.SID.Value.EndsWith('-500')) { throw 'AnyRemoteLab must be the enabled dedicated user, not the built-in Administrator.' }
$script:LabUserSid = $labUser.SID
$members = @(Get-LocalGroupMember -SID ([Security.Principal.SecurityIdentifier]::new('S-1-5-32-544')))
if ($script:LabUserSid.Value -notin @($members | ForEach-Object { $_.SID.Value })) { throw 'The precreated AnyRemoteLab user must belong to guest Administrators.' }

$firstLogonPath = 'C:\AnyRemoteLab\first-logon-ready.json'
Assert-NoReparse $firstLogonPath
$firstLogon = Get-Content -LiteralPath $firstLogonPath -Raw | ConvertFrom-Json
if ($firstLogon.user -ne 'AnyRemoteLab' -or $firstLogon.computer_name -ne 'ANYREMOTE-LAB' -or
    $firstLogon.auto_logon_disabled -ne $true -or $firstLogon.default_password_absent -ne $true) {
    throw 'The first-logon cleanup marker is missing or does not match this lab.'
}
$policyPath = 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\System'
$policy = Get-ItemProperty -LiteralPath $policyPath
if ($policy.EnableLUA -ne 1 -or $policy.PromptOnSecureDesktop -ne 1 -or $policy.ConsentPromptBehaviorAdmin -ne 5) {
    throw 'Expected default administrator UAC with secure-desktop prompts. No policy will be changed.'
}

$taskPath = '\AnyRemoteLab\'
$scheduler = New-Object -ComObject 'Schedule.Service'
$scheduler.Connect()
$schedulerRoot = $scheduler.GetFolder('\')
foreach ($folder in $schedulerRoot.GetFolders(0)) {
    if ($folder.Path -eq '\AnyRemoteLab') { throw 'The dedicated task folder already exists; refusing to reuse it.' }
}
foreach ($name in @('Doctor', 'RdsProbe', 'Fixture')) {
    if ($null -ne (Get-ScheduledTask -TaskPath $taskPath -TaskName $name -ErrorAction SilentlyContinue)) {
        throw "Lab task already exists; refusing to replace it: $taskPath$name"
    }
}
foreach ($name in @('payload-manifest.json', 'initialize-result.json')) {
    if (Test-Path -LiteralPath (Join-Path $LabRoot $name)) { throw "Initialization output already exists: $name" }
}
$required = @(
    'scripts\Initialize-LabGuest.ps1', 'scripts\Invoke-LabGuestProbe.ps1', 'scripts\Invoke-RdsProviderProbe.ps1',
    'target\debug\anyremote_rds_provider.dll', 'target\debug\anyremote-probe.exe', 'target\debug\anyremote-fixture.exe',
    'pwsh\pwsh.exe', 'pwsh\System.Management.Automation.dll'
)
foreach ($relative in $required) {
    $path = Join-Path $LabRoot $relative
    Assert-NoReparse $path
    if (-not [IO.File]::Exists($path)) { throw "Required payload file is missing: $relative" }
}
$tree = @(Get-LabTree $LabRoot)
Set-LabAcl $LabRoot
foreach ($item in $tree) { Set-LabAcl $item.FullName }
$providerPath = Join-Path $LabRoot 'target\debug\anyremote_rds_provider.dll'
if ((Get-FileHash -LiteralPath $providerPath -Algorithm SHA256).Hash -ne $ExpectedProviderSha256) {
    throw 'Copied provider DLL does not match the host-reviewed SHA-256.'
}

# The VM installer already performs this cleanup. Repeat only these fixed guest
# settings and known cache locations, then record facts without password values.
$winlogonPath = 'HKLM:\SOFTWARE\Microsoft\Windows NT\CurrentVersion\Winlogon'
Set-ItemProperty -LiteralPath $winlogonPath -Name AutoAdminLogon -Value '0' -Type String
Set-ItemProperty -LiteralPath $winlogonPath -Name AutoLogonCount -Value 0 -Type DWord
Remove-ItemProperty -LiteralPath $winlogonPath -Name DefaultPassword -ErrorAction SilentlyContinue
$removedUnattend = @()
foreach ($path in @('C:\Windows\Panther\Unattend.xml', 'C:\Windows\Panther\Unattend\Unattend.xml')) {
    Assert-NoReparse $path
    if ([IO.File]::Exists($path)) {
        $text = [IO.File]::ReadAllText($path)
        if ($text -notmatch 'AnyRemoteLab' -or $text -notmatch 'ANYREMOTE-LAB') {
            throw "Unrecognized unattended-setup file; refusing to delete it: $path"
        }
        Remove-Item -LiteralPath $path -Force
        $removedUnattend += $path
        $text = $null
    }
}
$winlogon = Get-Item -LiteralPath $winlogonPath
$autologon = [ordered]@{
    enabled = ($winlogon.GetValue('AutoAdminLogon', '') -ne '0')
    count = $winlogon.GetValue('AutoLogonCount', $null)
    default_password_present = ('DefaultPassword' -in $winlogon.GetValueNames())
    removed_known_unattend = $removedUnattend
}
$winlogon.Close()
if ($autologon.enabled -or $autologon.count -ne 0 -or $autologon.default_password_present) { throw 'Guest automatic-logon cleanup was not verified.' }

$artifacts = Join-Path $LabRoot 'artifacts'
$null = [IO.Directory]::CreateDirectory($artifacts)
Set-LabAcl $artifacts -WritableData
foreach ($mode in @('doctor', 'rdsprobe', 'fixture')) {
    $directory = Join-Path $artifacts $mode
    $null = [IO.Directory]::CreateDirectory($directory)
    Set-LabAcl $directory -WritableData:($mode -eq 'fixture')
}
$payloadFiles = @()
foreach ($relative in $required) {
    $payloadFiles += [ordered]@{ path = $relative; sha256 = (Get-FileHash -LiteralPath (Join-Path $LabRoot $relative) -Algorithm SHA256).Hash.ToLowerInvariant() }
}
$manifest = [ordered]@{
    schema_version = 1; lab_root = $LabRoot; computer_name = 'ANYREMOTE-LAB'; user = 'AnyRemoteLab'; user_sid = $script:LabUserSid.Value
    expected_provider_sha256 = $ExpectedProviderSha256.ToLowerInvariant(); files = $payloadFiles
    created_utc = [DateTimeOffset]::UtcNow.ToString('o'); task_path = $taskPath
    tasks = @('Doctor', 'RdsProbe', 'Fixture'); fixture_duration_seconds = 60
}
Write-LabJson (Join-Path $LabRoot 'payload-manifest.json') $manifest

$registered = @()
$taskFolderCreated = $false
try {
    # Restrict modification of elevated task actions as well as their code.
    $taskSddl = "O:BAG:BAD:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;GRGX;;;$($script:LabUserSid.Value))"
    $labTaskFolder = $schedulerRoot.CreateFolder('AnyRemoteLab', $taskSddl)
    $taskFolderCreated = $true
    foreach ($mode in @('Doctor', 'RdsProbe', 'Fixture')) {
        $runner = Join-Path $LabRoot 'scripts\Invoke-LabGuestProbe.ps1'
        $arguments = '-NoLogo -NoProfile -NonInteractive -ExecutionPolicy Bypass -WindowStyle Hidden -File "{0}" -LabRoot "{1}" -Mode {2}' -f $runner, $LabRoot, $mode
        if ($mode -eq 'RdsProbe') { $arguments += ' -UserConfirmedSequence -AllowTermServiceRestart' }
        $action = New-ScheduledTaskAction -Execute (Join-Path $LabRoot 'pwsh\pwsh.exe') -Argument $arguments -WorkingDirectory $LabRoot
        $level = if ($mode -eq 'Fixture') { 'Limited' } else { 'Highest' }
        $principal = New-ScheduledTaskPrincipal -UserId "$env:COMPUTERNAME\AnyRemoteLab" -LogonType Interactive -RunLevel $level
        $limit = if ($mode -eq 'RdsProbe') { [TimeSpan]::FromMinutes(15) } else { [TimeSpan]::FromMinutes(2) }
        $settings = New-ScheduledTaskSettingsSet -ExecutionTimeLimit $limit -MultipleInstances IgnoreNew -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries
        $description = 'Fixed AnyRemote VM lab action. No trigger. Start RdsProbe only within the confirmed VM test sequence; it restarts guest TermService twice.'
        $null = Register-ScheduledTask -TaskPath $taskPath -TaskName $mode -Action $action -Principal $principal -Settings $settings -Description $description
        $registered += $mode
        $registeredTask = $labTaskFolder.GetTask($mode)
        $registeredTask.SetSecurityDescriptor($taskSddl, 0x10) # TASK_DONT_ADD_PRINCIPAL_ACE
        $taskAcl = [Security.AccessControl.RawSecurityDescriptor]::new($registeredTask.GetSecurityDescriptor(7))
        if ($taskAcl.Owner.Value -ne 'S-1-5-32-544' -or $null -eq $taskAcl.DiscretionaryAcl) { throw 'Task owner/DACL verification failed.' }
        foreach ($ace in $taskAcl.DiscretionaryAcl) {
            if ($ace.AceQualifier -eq [Security.AccessControl.AceQualifier]::AccessAllowed -and
                $ace.SecurityIdentifier.Value -notin @('S-1-5-18', 'S-1-5-32-544') -and
                (([int64]$ace.AccessMask -band [int64]0x500D0156) -ne 0)) { throw 'Task unexpectedly permits untrusted action changes.' }
        }
    }
} catch {
    foreach ($name in $registered) { Unregister-ScheduledTask -TaskPath $taskPath -TaskName $name -Confirm:$false -ErrorAction Continue }
    if ($taskFolderCreated) { try { $schedulerRoot.DeleteFolder('AnyRemoteLab', 0) } catch { Write-Warning 'The new task folder could not be removed after initialization failure.' } }
    Remove-Item -LiteralPath (Join-Path $LabRoot 'payload-manifest.json') -ErrorAction Continue
    throw
}
$result = [ordered]@{
    schema_version = 1; completed_utc = [DateTimeOffset]::UtcNow.ToString('o'); lab_root = $LabRoot
    computer_name = $computer.Name; manufacturer = $computer.Manufacturer; model = $computer.Model
    os_caption = $os.Caption; os_build = $os.BuildNumber; os_sku = $os.OperatingSystemSKU; edition_id = $product.EditionID
    process_session_id = [Diagnostics.Process]::GetCurrentProcess().SessionId; process_elevated = $true
    uac = @{ enable_lua = $policy.EnableLUA; prompt_on_secure_desktop = $policy.PromptOnSecureDesktop; consent_prompt_behavior_admin = $policy.ConsentPromptBehaviorAdmin }
    autologon = $autologon; user_sid = $script:LabUserSid.Value; registered_tasks = $registered; tasks_started = @()
    provider_sha256 = $ExpectedProviderSha256.ToLowerInvariant(); rdp_settings_changed = $false; services_restarted = $false
    runtime_files = $runtimeFiles
    next_step = 'Start only \AnyRemoteLab\Doctor, inspect artifacts\doctor\last-result.json, then create the baseline checkpoint.'
}
Write-LabJson (Join-Path $LabRoot 'initialize-result.json') $result
$result | ConvertTo-Json -Depth 24
