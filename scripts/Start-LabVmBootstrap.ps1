#Requires -Version 7.0
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string] $ManifestPath,
    [Parameter(Mandatory)][ValidatePattern('^[a-fA-F0-9]{64}$')][string] $ExpectedManifestSha256,
    [Guid] $ArchiveFailedOperationId = [Guid]::Empty,
    [switch] $UserConfirmedSequence
)

# Run in one dedicated elevated process, only after the user confirms its timing.
# The input manifest pins the two host scripts, ISO, and new VM directory. The
# controller exposes operations on that VM, never arbitrary host PowerShell.
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
if (-not $UserConfirmedSequence) { throw 'Confirm the VM setup sequence and host UAC timing first.' }
$principal = [Security.Principal.WindowsPrincipal]::new([Security.Principal.WindowsIdentity]::GetCurrent())
if (-not [Environment]::Is64BitProcess -or -not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
    throw 'An already elevated 64-bit PowerShell 7 process is required.'
}
$callerSid = [Security.Principal.WindowsIdentity]::GetCurrent().User.Value
$repoRoot = 'C:\Users\vilicvane\Projects\vilicvane\anyremote'
$expectedLabRoot = Join-Path $repoRoot 'artifacts\lab-vm'
$manifestFull = [IO.Path]::GetFullPath($ManifestPath)

function Assert-PlainPath([string] $Path) {
    $current = [IO.Path]::GetFullPath($Path)
    while ($current) {
        if (Test-Path -LiteralPath $current) {
            $entry = Get-Item -LiteralPath $current -Force
            if ($entry.Attributes -band [IO.FileAttributes]::ReparsePoint) { throw "Reparse path rejected: $current" }
        }
        $parent = [IO.Path]::GetDirectoryName($current)
        if ($parent -eq $current) { break }
        $current = $parent
    }
}

function New-ProtectedDirectory([string] $Path, [bool] $CallerCanWrite = $false) {
    Assert-PlainPath $Path
    if (-not ('AnyRemoteBootstrapDirectory' -as [type])) {
        Add-Type -TypeDefinition @'
using System;
using System.ComponentModel;
using System.Runtime.InteropServices;
using System.Security.AccessControl;
public static class AnyRemoteBootstrapDirectory {
    [StructLayout(LayoutKind.Sequential)] struct SA { public int Length; public IntPtr Descriptor; public int Inherit; }
    [DllImport("kernel32.dll", CharSet=CharSet.Unicode, SetLastError=true)]
    static extern bool CreateDirectoryW(string path, ref SA attributes);
    public static void CreateExclusive(string path, string sddl) {
        var sd = new RawSecurityDescriptor(sddl);
        var data = new byte[sd.BinaryLength]; sd.GetBinaryForm(data, 0);
        IntPtr buffer = Marshal.AllocHGlobal(data.Length);
        try {
            Marshal.Copy(data, 0, buffer, data.Length);
            var sa = new SA { Length=Marshal.SizeOf<SA>(), Descriptor=buffer, Inherit=0 };
            if (!CreateDirectoryW(path, ref sa)) throw new Win32Exception(Marshal.GetLastWin32Error());
        } finally { Marshal.FreeHGlobal(buffer); }
    }
}
'@
    }
    $callerRights = if ($CallerCanWrite) { '0x1301bf' } else { '0x1200a9' }
    [AnyRemoteBootstrapDirectory]::CreateExclusive($Path, "O:BAG:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;$callerRights;;;$callerSid)")
}

Assert-PlainPath $manifestFull
if (-not $manifestFull.StartsWith($repoRoot + '\', [StringComparison]::OrdinalIgnoreCase)) { throw 'Manifest must be in the project.' }
$manifestBytes = [IO.File]::ReadAllBytes($manifestFull)
$manifestHash = [Convert]::ToHexString([Security.Cryptography.SHA256]::HashData($manifestBytes))
if ($manifestHash -ne $ExpectedManifestSha256) { throw 'Preparation manifest changed.' }
$plan = [Text.Encoding]::UTF8.GetString($manifestBytes) | ConvertFrom-Json
if ($plan.schema -ne 1 -or $plan.vm_name -ne 'AnyRemote-Win11Pro-Lab' -or
    [IO.Path]::GetFullPath($plan.lab_root) -ne $expectedLabRoot) { throw 'Unexpected VM setup plan.' }
if (Test-Path -LiteralPath $expectedLabRoot) {
    if ($ArchiveFailedOperationId -eq [Guid]::Empty) { throw 'VM directory already exists; do not recreate it.' }
    Assert-PlainPath $expectedLabRoot
    $failedManifest = Get-Content -LiteralPath (Join-Path $expectedLabRoot 'recovery-manifest.json') -Raw | ConvertFrom-Json
    if ([Guid]$failedManifest.operation_id -ne $ArchiveFailedOperationId -or
        $failedManifest.status -ne 'failed' -or $failedManifest.phase -ne 'vhd_identity_bound' -or
        $failedManifest.vm_created -or $failedManifest.vm_id -or $failedManifest.vm_started -or
        $failedManifest.vhd_mounted_by_this_run -or $failedManifest.iso_mounted_by_this_run -or
        $failedManifest.cleanup_errors.Count -ne 0 -or $failedManifest.lab_root -ne $expectedLabRoot -or
        $failedManifest.vhd_path -ne (Join-Path $expectedLabRoot 'system.vhdx')) {
        throw 'Only the identified, unmounted failure before disk initialization can be archived.'
    }
    Import-Module Hyper-V -ErrorAction Stop
    if (@(Get-VM -ErrorAction Stop | Where-Object Name -eq 'AnyRemote-Win11Pro-Lab').Count) { throw 'The lab VM already exists; archive refused.' }
    $failedVhd = Get-VHD -Path $failedManifest.vhd_path -ErrorAction Stop
    if ($failedVhd.Attached -or $failedVhd.Size -ne 128GB -or $failedVhd.FileSize -gt 8MB -or
        $failedVhd.DiskIdentifier.ToString() -ne $failedManifest.disk_identity.VhdIdentifier) {
        throw 'Failed VHD no longer matches the small, detached disk recorded before initialization.'
    }
    if ((Get-DiskImage -ImagePath $failedManifest.iso_path -ErrorAction Stop).Attached) { throw 'Recorded ISO is still attached.' }
    $archivePath = Join-Path (Join-Path $repoRoot 'artifacts') ('lab-vm-failed-' + $ArchiveFailedOperationId.ToString('D'))
    Assert-PlainPath $archivePath
    if (Test-Path -LiteralPath $archivePath) { throw 'Failure archive already exists.' }
    # Both literal absolute paths are fixed children of this project's artifacts.
    Move-Item -LiteralPath $expectedLabRoot -Destination $archivePath -ErrorAction Stop
}
Assert-PlainPath $expectedLabRoot
Assert-PlainPath $plan.iso.path
if (-not [IO.Path]::GetFullPath($plan.iso.path).StartsWith((Join-Path $repoRoot 'artifacts\lab-media\'), [StringComparison]::OrdinalIgnoreCase)) {
    throw 'ISO must be in the project media directory.'
}
if ($plan.iso.sha256 -ne 'BD4307DF32BC8AF33B39CCECB1174AEB345386630F89A2B86C7A4E36B55EA650') {
    throw 'Unexpected official ISO hash.'
}
$scriptNames = @('New-LabVm.ps1', 'Invoke-LabVmController.ps1')
if (@($plan.host_scripts).Count -ne $scriptNames.Count) { throw 'Unexpected host script count.' }
$stage = Join-Path $env:ProgramData ('AnyRemoteLab-' + [Guid]::NewGuid().ToString('N'))
New-ProtectedDirectory $stage
[IO.File]::WriteAllBytes((Join-Path $stage 'approved-plan.json'), $manifestBytes)
foreach ($name in $scriptNames) {
    $entry = @($plan.host_scripts | Where-Object name -eq $name)
    if ($entry.Count -ne 1 -or $entry[0].sha256 -notmatch '^[a-fA-F0-9]{64}$') { throw "Missing pinned host script: $name" }
    $source = Join-Path $repoRoot ('scripts\' + $name)
    Assert-PlainPath $source
    $destination = Join-Path $stage $name
    [IO.File]::Copy($source, $destination, $false)
    if ((Get-FileHash -LiteralPath $destination -Algorithm SHA256).Hash -ne $entry[0].sha256) {
        throw "Pinned host script changed: $name"
    }
}

$statusPath = Join-Path $stage 'bootstrap-status.json'
$vmId = $null
function Save-BootstrapStatus([string] $Phase, [string] $Failure = '') {
    [ordered]@{ schema = 1; phase = $Phase; utc = [DateTime]::UtcNow.ToString('o');
        stage = $stage; lab_root = $expectedLabRoot; vm_id = $vmId;
        vm_name = 'AnyRemote-Win11Pro-Lab'; failure = $Failure } |
        ConvertTo-Json | Set-Content -LiteralPath $statusPath -Encoding utf8
}

try {
    Save-BootstrapStatus 'creating_vm'
    $secretText = [Convert]::ToHexString([Security.Cryptography.RandomNumberGenerator]::GetBytes(24)) + 'aZ!7'
    $securePassword = ConvertTo-SecureString -String $secretText -AsPlainText -Force
    $secretText = $null
    $guestCredential = [PSCredential]::new('AnyRemoteLab', $securePassword)
    # DPAPI protects the guest-only credential for this host user. Never print it.
    $guestCredential | Export-Clixml -LiteralPath (Join-Path $stage 'guest-credential.clixml')
    . (Join-Path $stage 'New-LabVm.ps1')
    $created = New-AnyRemoteLabVm -IsoPath $plan.iso.path -ExpectedIsoSha256 $plan.iso.sha256 `
        -LabRoot $expectedLabRoot -GuestPassword $securePassword
    $vmId = [Guid] $created.VmId
    $exchange = Join-Path $expectedLabRoot 'exchange'
    New-ProtectedDirectory $exchange $true
    foreach ($leaf in @('inbox', 'outbox', 'files')) { New-ProtectedDirectory (Join-Path $exchange $leaf) $true }
    Save-BootstrapStatus 'vm_created'
    [ordered]@{ schema = 1; vm_id = $vmId; vm_name = 'AnyRemote-Win11Pro-Lab'; stage = $stage;
        exchange_directory = $exchange; guest_username = 'AnyRemoteLab';
        credential_path = (Join-Path $stage 'guest-credential.clixml');
        created_utc = [DateTime]::UtcNow.ToString('o') } |
        ConvertTo-Json | Set-Content -LiteralPath (Join-Path $exchange 'bootstrap.json') -Encoding utf8
    Start-VM -Id $vmId | Out-Null
    Save-BootstrapStatus 'controller_starting'
    & (Join-Path $stage 'Invoke-LabVmController.ps1') -VmId $vmId -LabRoot $expectedLabRoot `
        -ExchangeDirectory $exchange -GuestCredential $guestCredential
    Save-BootstrapStatus 'controller_exited'
} catch {
    Save-BootstrapStatus 'failed' $_.Exception.Message
    throw
} finally {
    if ($null -ne (Get-Variable -Name securePassword -ErrorAction SilentlyContinue)) { $securePassword.Dispose() }
}
