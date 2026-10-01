#Requires -Version 7.0
[CmdletBinding()]
param([switch] $UserConfirmedSequence, [switch] $AllowTermServiceRestart, [string] $RecoverDirectory)

# One explicitly confirmed, guest-only A/B sequence. Each normal round runs the
# existing provider probe, including its two TermService restarts and cleanup.
# A forced process termination cannot run finally: use the recorded recovery
# command for these two policy values, then the inner probe's own recovery entry.
if (-not $UserConfirmedSequence -or (-not $RecoverDirectory -and -not $AllowTermServiceRestart)) {
    throw 'Confirm the guest A/B sequence and FOUR TermService restarts with both explicit switches. Recovery requires -UserConfirmedSequence.'
}
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$LabRoot = 'C:\AnyRemoteLab'
$Runner = "$LabRoot\scripts\Invoke-RdsProviderProbe.ps1"
$RunnerHash = '12aef09fa18d6d073618fb3db5e6e4da25aba15c83ab8d7e302a642145620362'
$DllHash = '525e3a24094512fbbdd503be01394fe19e5a8605202fe82d4ae08fa4c1bbe4d9'
$GlobalKey = 'SYSTEM\CurrentControlSet\Control\Terminal Server'
$ListenerKey = "$GlobalKey\WinStations\RDP-Tcp"
$PolicyKey = 'SOFTWARE\Policies\Microsoft\Windows NT\Terminal Services'

function Assert-Protected([string] $Path) {
    $item = Get-Item -LiteralPath $Path -Force
    for ($cursor = $item; $null -ne $cursor; $cursor = $(if ($cursor -is [IO.FileInfo]) { $cursor.Directory } else { $cursor.Parent })) {
        if ($cursor.Attributes -band [IO.FileAttributes]::ReparsePoint) { throw "Reparse point refused: $($cursor.FullName)" }
    }
    $acl = Get-Acl -LiteralPath $Path
    if ($acl.GetOwner([Security.Principal.SecurityIdentifier]).Value -notin @('S-1-5-18','S-1-5-32-544')) { throw "Untrusted owner: $Path" }
    if ($null -eq [Security.AccessControl.RawSecurityDescriptor]::new($acl.GetSecurityDescriptorBinaryForm(),0).DiscretionaryAcl) { throw "Null DACL: $Path" }
    foreach ($rule in $acl.GetAccessRules($true,$true,[Security.Principal.SecurityIdentifier])) {
        if ($rule.AccessControlType -eq 'Allow' -and $rule.IdentityReference.Value -notin @('S-1-5-18','S-1-5-32-544') -and
            (([int64]$rule.FileSystemRights -band [int64]0x500D0156) -ne 0)) { throw "Untrusted write access: $Path" }
    }
}
function Write-NewJson([string] $Name, $Value) {
    Assert-Protected $script:RunDirectory
    $path = Join-Path $script:RunDirectory $Name
    $bytes = [Text.UTF8Encoding]::new($false).GetBytes(($Value | ConvertTo-Json -Depth 32))
    $stream = [IO.FileStream]::new($path,[IO.FileMode]::CreateNew,[IO.FileAccess]::Write,[IO.FileShare]::None)
    try { $stream.Write($bytes,0,$bytes.Length); $stream.Flush($true) } finally { $stream.Dispose() }
    $acl = Get-Acl -LiteralPath $path
    $acl.SetOwner([Security.Principal.SecurityIdentifier]::new('S-1-5-32-544'))
    Set-Acl -LiteralPath $path -AclObject $acl
    Assert-Protected $path
}
function Read-Setting([string] $KeyPath, [string] $Name) {
    $key = $script:Registry.OpenSubKey($KeyPath,$false)
    try {
        if ($null -eq $key -or $Name -notin $key.GetValueNames()) { return @{ exists=$false; kind=$null; value=$null } }
        return @{ exists=$true; kind=[string]$key.GetValueKind($Name); value=$key.GetValue($Name) }
    } finally { if ($null -ne $key) { $key.Dispose() } }
}
function Get-PolicySnapshot {
    @{ utc=[DateTime]::UtcNow.ToString('o'); global=(Read-Setting $GlobalKey 'fDenyTSConnections');
       listener=(Read-Setting $ListenerKey 'fEnableWinStation'); policy=(Read-Setting $PolicyKey 'fDenyTSConnections') }
}
function Set-Setting([string] $KeyPath, [string] $Name, [int] $Value) {
    $key = $script:Registry.OpenSubKey($KeyPath,$true)
    if ($null -eq $key) { throw "Existing registry key disappeared: $KeyPath" }
    try { $key.SetValue($Name,$Value,[Microsoft.Win32.RegistryValueKind]::DWord); $key.Flush() } finally { $key.Dispose() }
    $actual = Read-Setting $KeyPath $Name
    if (-not $actual.exists -or $actual.kind -ne 'DWord' -or $actual.value -ne $Value) { throw "Registry readback failed: $Name" }
}
function Restore-Policy {
    # Deny global connections before re-enabling the original RDP listener. If
    # denying cannot be verified, keep that listener disabled and report failure.
    Set-Setting $GlobalKey 'fDenyTSConnections' 1
    Set-Setting $ListenerKey 'fEnableWinStation' 1
    Get-PolicySnapshot
}

if ($PSVersionTable.PSEdition -ne 'Core' -or -not [Environment]::Is64BitProcess) { throw '64-bit PowerShell 7 is required.' }
$identity = [Security.Principal.WindowsIdentity]::GetCurrent()
if (-not [Security.Principal.WindowsPrincipal]::new($identity).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) { throw 'Use the already elevated guest channel; this script never elevates itself.' }
$computer = Get-CimInstance Win32_ComputerSystem -OperationTimeoutSec 10
$os = Get-CimInstance Win32_OperatingSystem -OperationTimeoutSec 10
if ($env:COMPUTERNAME -cne 'ANYREMOTE-LAB' -or $computer.Manufacturer -ne 'Microsoft Corporation' -or $computer.Model -ne 'Virtual Machine' -or
    $os.OperatingSystemSKU -ne 48 -or $os.ProductType -ne 1 -or [int]$os.BuildNumber -lt 22000) { throw 'Only the dedicated Windows 11 Pro Hyper-V guest is accepted.' }
if ([IO.Path]::GetFullPath($PSCommandPath) -cne "$LabRoot\scripts\Invoke-LabListenerPolicyProbe.ps1") { throw 'Use the fixed protected guest script path.' }
foreach ($path in @($LabRoot,$PSScriptRoot,$PSCommandPath)) { Assert-Protected $path }
$script:Registry = [Microsoft.Win32.RegistryKey]::OpenBaseKey([Microsoft.Win32.RegistryHive]::LocalMachine,[Microsoft.Win32.RegistryView]::Registry64)

if ($RecoverDirectory) {
    $script:RunDirectory = [IO.Path]::GetFullPath($RecoverDirectory).TrimEnd('\')
    if ($script:RunDirectory -cnotmatch '^C:\\AnyRemoteLab\\artifacts\\rdsprobe\\listener-policy-[a-f0-9]{32}$') { throw 'Recovery path is not a fixed lab policy run.' }
    Assert-Protected $script:RunDirectory
    Assert-Protected (Join-Path $script:RunDirectory 'before.json')
    $before = Get-Content -LiteralPath (Join-Path $script:RunDirectory 'before.json') -Raw | ConvertFrom-Json
    if ($before.global.exists -ne $true -or $before.global.kind -ne 'DWord' -or $before.global.value -ne 1 -or
        $before.listener.exists -ne $true -or $before.listener.kind -ne 'DWord' -or $before.listener.value -ne 1 -or $before.policy.exists -ne $false) { throw 'Saved baseline does not match the restricted 1/1 experiment.' }
    $recoveryName = 'recovery-' + [Guid]::NewGuid().ToString('N')
    Write-NewJson "$recoveryName-intent.json" @{ utc=[DateTime]::UtcNow.ToString('o'); order=@('global deny=1','RDP listener=1'); probe_service_cleanup_included=$false }
    try { Write-NewJson "$recoveryName-result.json" (Restore-Policy) } finally { $script:Registry.Dispose() }
    return
}

$manifestPath = "$LabRoot\payload-manifest.json"
Assert-Protected $manifestPath
$manifest = Get-Content -LiteralPath $manifestPath -Raw | ConvertFrom-Json
if ($manifest.lab_root -cne $LabRoot -or $manifest.computer_name -cne 'ANYREMOTE-LAB' -or $manifest.user -cne 'AnyRemoteLab' -or
    $identity.User.Value -ne $manifest.user_sid -or $manifest.expected_provider_sha256 -ne $DllHash) { throw 'Protected payload identity/provider hash does not match this experiment.' }
foreach ($relative in @('scripts\Invoke-RdsProviderProbe.ps1','target\debug\anyremote_rds_provider.dll','target\debug\anyremote-probe.exe')) {
    $entries = @($manifest.files | Where-Object { $_.path.Replace('/','\') -ceq $relative })
    if ($entries.Count -ne 1) { throw "Missing unique manifest entry: $relative" }
    $path = Join-Path $LabRoot $relative
    Assert-Protected (Split-Path -Parent $path)
    Assert-Protected $path
    if ((Get-FileHash -LiteralPath $path -Algorithm SHA256).Hash -ne $entries[0].sha256) { throw "Payload hash mismatch: $relative" }
}
if ((Get-FileHash -LiteralPath $Runner -Algorithm SHA256).Hash -ne $RunnerHash -or
    (Get-FileHash -LiteralPath "$LabRoot\target\debug\anyremote_rds_provider.dll" -Algorithm SHA256).Hash -ne $DllHash) { throw 'Reviewed runner/DLL hash changed.' }
$doctorText = & "$LabRoot\target\debug\anyremote-probe.exe" doctor
if ($LASTEXITCODE -ne 0) { throw 'Read-only doctor failed.' }
$doctor = ($doctorText -join "`n") | ConvertFrom-Json
if ($doctor.process_session.id -ne $doctor.active_console_session_id -or $doctor.process_session.id -le 0 -or
    $doctor.process_session.connection.protocol.value -ne 0 -or $doctor.process_session.connection.state.value -ne 0 -or
    $doctor.process_session.lock.locked -ne $false) { throw 'Start the task in the unlocked physical console session.' }
$before = Get-PolicySnapshot
if (-not $before.global.exists -or $before.global.kind -ne 'DWord' -or $before.global.value -ne 1 -or
    -not $before.listener.exists -or $before.listener.kind -ne 'DWord' -or $before.listener.value -ne 1 -or $before.policy.exists) { throw 'Require exact DWORD 1/1 baseline and no fDenyTSConnections policy override.' }
Assert-Protected "$LabRoot\artifacts\rdsprobe"
$script:RunDirectory = Join-Path $LabRoot ('artifacts\rdsprobe\listener-policy-' + [Guid]::NewGuid().ToString('N'))
if (Test-Path -LiteralPath $script:RunDirectory) { throw 'Refuse an existing policy run directory.' }
$directoryAcl = [Security.AccessControl.DirectorySecurity]::new()
$directoryAcl.SetSecurityDescriptorSddlForm("O:BAG:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;GRGX;;;$($identity.User.Value))")
$null = [IO.FileSystemAclExtensions]::Create([IO.DirectoryInfo]::new($script:RunDirectory),$directoryAcl)
Assert-Protected $script:RunDirectory
Write-NewJson 'before.json' $before
Write-NewJson 'doctor.json' $doctor
Write-NewJson 'recovery.json' @{ run_directory=$script:RunDirectory; script=$PSCommandPath; arguments=@('-UserConfirmedSequence','-RecoverDirectory',$script:RunDirectory);
    restore_order=@('global deny=1','RDP listener=1'); inner_probe_recovery='If interrupted, also inspect round output and its protected Recover-RdsProviderProbe.ps1. Policy recovery does not unload the provider or restore services.' }
$result = [ordered]@{ schema_version=1; started_utc=[DateTime]::UtcNow.ToString('o'); run_directory=$script:RunDirectory; completed=$false;
    dll_sha256=$DllHash; runner_sha256=$RunnerHash; rounds=@(); error=$null; restoration=$null; restoration_error=$null; start_listen_assessed=$false }
Write-NewJson 'prepared.json' $result
try {
    Set-Setting $ListenerKey 'fEnableWinStation' 0
    foreach ($round in @(@{ name='A'; deny=1 },@{ name='B'; deny=0 })) {
        if ((Read-Setting $PolicyKey 'fDenyTSConnections').exists) { throw 'A policy override appeared; stop the experiment.' }
        Set-Setting $GlobalKey 'fDenyTSConnections' $round.deny
        $settings = Get-PolicySnapshot
        if ($settings.listener.value -ne 0 -or $settings.listener.kind -ne 'DWord') { throw 'RDP listener is no longer disabled.' }
        Write-NewJson ("round-$($round.name)-before.json") $settings
        $out = Join-Path $script:RunDirectory ("round-$($round.name)")
        # The frozen script isolates its script scope and guards Add-Type with
        # a type-presence check; both sequential calls use exactly the same code.
        $roundError = $null
        try { & $Runner -OutDirectory $out -ExpectedDllSha256 $DllHash -UserConfirmedSequence -AllowTermServiceRestart -LabSuppressUmRdpServiceRestart *> (Join-Path $script:RunDirectory "round-$($round.name).log") }
        catch { $roundError = $_.Exception.ToString() }
        $probe = $null
        if (Test-Path -LiteralPath (Join-Path $out 'result.json')) { $probe = Get-Content -LiteralPath (Join-Path $out 'result.json') -Raw | ConvertFrom-Json }
        $roundResult = @{ name=$round.name; settings=$settings; output=$out; result=$probe; invocation_error=$roundError }
        $result.rounds += $roundResult
        Write-NewJson ("round-$($round.name)-result.json") $roundResult
        if ($null -ne $roundError -or $null -eq $probe -or $null -ne $probe.failure -or @($probe.cleanup_errors).Count -ne 0 -or $probe.registration_removed -ne $true -or
            $probe.cleanup_restart_complete -ne $true -or $probe.dll_unload_verified_for_observed_service_hosts -ne $true) { throw "Round $($round.name) failed cleanup or execution; no further round will start." }
    }
} catch { $result.error = $_.Exception.ToString() } finally {
    try { $result.restoration = Restore-Policy } catch { $result.restoration_error = $_.Exception.ToString() }
    $result.completed = $true
    $result.completed_utc = [DateTime]::UtcNow.ToString('o')
    Write-NewJson 'result.json' $result
    $script:Registry.Dispose()
}
$result | ConvertTo-Json -Depth 32
if ($null -ne $result.error -or $null -ne $result.restoration_error) { throw "Policy probe failed; inspect $script:RunDirectory\result.json and recovery.json." }
