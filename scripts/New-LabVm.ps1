#Requires -Version 7.0
[CmdletBinding()]
param(
    [string] $IsoPath,
    [ValidatePattern('^[0-9a-fA-F]{64}$')] [string] $ExpectedIsoSha256,
    [Security.SecureString] $GuestPassword,
    [string] $LabRoot = (Join-Path $PSScriptRoot '../artifacts/lab-vm'),
    [ValidateSet('AnyRemote-Win11Pro-Lab')] [string] $VmName = 'AnyRemote-Win11Pro-Lab'
)

# Dot-sourcing only defines functions; it performs no Hyper-V or disk operations.
# Run New-AnyRemoteLabVm from an already elevated, 64-bit PowerShell 7 process.
# This creates one NEW, offline lab. It does not start it, configure host network
# switches, enable host features, reuse a disk, or delete resources on failure.
# The controller must verify guest first-logon-ready.json before using the lab.
# References (Microsoft primary documentation):
# https://learn.microsoft.com/powershell/module/hyper-v/mount-vhd
# https://learn.microsoft.com/powershell/module/hyper-v/set-vmkeyprotector
# https://learn.microsoft.com/windows-hardware/manufacture/desktop/capture-and-apply-windows-using-a-single-wim
# https://learn.microsoft.com/windows-hardware/manufacture/desktop/configure-uefigpt-based-hard-drive-partitions
# https://learn.microsoft.com/windows-hardware/manufacture/desktop/bcdboot-command-line-options-techref-di
# https://learn.microsoft.com/windows-hardware/customize/desktop/unattend/microsoft-windows-shell-setup-autologon-logoncount

function Assert-AnyRemoteLabPath {
    [CmdletBinding()]
    param([Parameter(Mandatory)] [string] $Path, [switch] $MustExist)
    $full = [IO.Path]::GetFullPath($Path)
    if ($full -notmatch '^[A-Za-z]:\\' -or $full.Substring(3) -match '[:*?\[\]]') {
        throw 'Lab paths must be local, absolute drive paths without wildcards or alternate streams.'
    }
    $cursor = $full
    while ($cursor) {
        if (Test-Path -LiteralPath $cursor) {
            $item = Get-Item -LiteralPath $cursor -Force -ErrorAction Stop
            if (($item.Attributes -band [IO.FileAttributes]::ReparsePoint) -ne 0) {
                throw "Reparse points are not allowed in a lab path: $cursor"
            }
        }
        $parent = [IO.Path]::GetDirectoryName($cursor.TrimEnd('\'))
        if (-not $parent -or $parent -eq $cursor) { break }
        $cursor = $parent
    }
    if ($MustExist -and -not (Test-Path -LiteralPath $full)) { throw "Required path does not exist: $full" }
    if ($full -eq [IO.Path]::GetPathRoot($full)) { return $full }
    return $full.TrimEnd('\')
}

function New-AnyRemoteProtectedLabDirectory {
    [CmdletBinding()]
    param([Parameter(Mandatory)] [string] $Path, [Parameter(Mandatory)] [string] $CallerSid)
    if (-not ('AnyRemoteLabVmNative' -as [type])) {
        Add-Type -TypeDefinition @'
using System;
using System.ComponentModel;
using System.Runtime.InteropServices;
using System.Security.AccessControl;
public static class AnyRemoteLabVmNative {
    [StructLayout(LayoutKind.Sequential)] struct SA {
        public int Length; public IntPtr Descriptor; public int Inherit;
    }
    [DllImport("kernel32.dll", CharSet=CharSet.Unicode, SetLastError=true)]
    static extern bool CreateDirectoryW(string path, ref SA attributes);
    public static void CreateExclusive(string path, string sddl) {
        var sd = new RawSecurityDescriptor(sddl);
        var data = new byte[sd.BinaryLength]; sd.GetBinaryForm(data, 0);
        IntPtr buffer = Marshal.AllocHGlobal(data.Length);
        try {
            Marshal.Copy(data, 0, buffer, data.Length);
            var sa = new SA { Length = Marshal.SizeOf<SA>(), Descriptor = buffer, Inherit = 0 };
            if (!CreateDirectoryW(path, ref sa)) throw new Win32Exception(Marshal.GetLastWin32Error());
        } finally { Marshal.FreeHGlobal(buffer); }
    }
}
'@ -ErrorAction Stop
    }
    # Atomic creation: ERROR_ALREADY_EXISTS is a failure, never permission to reuse.
    $sddl = "O:BAG:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;FRFX;;;$CallerSid)"
    [AnyRemoteLabVmNative]::CreateExclusive($Path, $sddl)
}

function Write-AnyRemoteLabManifest {
    [CmdletBinding()]
    param([Parameter(Mandatory)] [System.Collections.IDictionary] $State)
    $State.updated_utc = [DateTimeOffset]::UtcNow.ToString('o')
    $temporary = "$($State.manifest_path).next"
    [IO.File]::WriteAllText($temporary, ($State | ConvertTo-Json -Depth 12), [Text.UTF8Encoding]::new($false))
    [IO.File]::Move($temporary, $State.manifest_path, $true)
}

function Invoke-AnyRemoteLabNative {
    [CmdletBinding()]
    param(
        [Parameter(Mandatory)] [string] $Executable,
        [Parameter(Mandatory)] [string[]] $Arguments,
        [Parameter(Mandatory)] [string] $LogPath
    )
    $start = [Diagnostics.ProcessStartInfo]::new($Executable)
    $start.UseShellExecute = $false
    $start.CreateNoWindow = $true
    $start.RedirectStandardOutput = $true
    $start.RedirectStandardError = $true
    foreach ($argument in $Arguments) { $start.ArgumentList.Add($argument) }
    $process = [Diagnostics.Process]::new()
    $process.StartInfo = $start
    try {
        if (-not $process.Start()) { throw 'Could not start the deployment tool.' }
        $stdout = $process.StandardOutput.ReadToEndAsync()
        $stderr = $process.StandardError.ReadToEndAsync()
        if (-not $process.WaitForExit(7200000)) {
            $process.Kill($true)
            $process.WaitForExit()
            throw 'Deployment tool exceeded its two-hour deadline; its process was stopped.'
        }
        [IO.File]::WriteAllText($LogPath, $stdout.GetAwaiter().GetResult() + $stderr.GetAwaiter().GetResult(), [Text.UTF8Encoding]::new($false))
        if ($process.ExitCode -ne 0) {
            throw "Deployment tool $([IO.Path]::GetFileName($Executable)) failed with exit code $($process.ExitCode). See $LogPath"
        }
    } finally { $process.Dispose() }
}

function Assert-AnyRemoteLabDisk {
    [CmdletBinding()]
    param([Parameter(Mandatory)] [System.Collections.IDictionary] $Identity)
    $null = Assert-AnyRemoteLabPath -Path $Identity.VhdPath -MustExist
    $vhd = Get-VHD -Path $Identity.VhdPath -ErrorAction Stop
    if (-not $vhd.Attached -or [IO.Path]::GetFullPath($vhd.Path) -ine $Identity.VhdPath -or
        [string]$vhd.DiskIdentifier -ine $Identity.VhdIdentifier -or [uint64]$vhd.Size -ne 128GB -or
        [int]$vhd.DiskNumber -ne $Identity.DiskNumber) {
        throw 'Mounted VHD identity changed; refusing any disk modification.'
    }
    $disk = Get-Disk -Number $Identity.DiskNumber -ErrorAction Stop
    $reverse = @(Get-VHD -DiskNumber $disk.Number -ErrorAction Stop)
    if ($reverse.Count -ne 1 -or [IO.Path]::GetFullPath($reverse[0].Path) -ine $Identity.VhdPath -or
        [string]$reverse[0].DiskIdentifier -ine $Identity.VhdIdentifier -or
        $disk.IsBoot -or $disk.IsSystem -or $disk.IsReadOnly -or
        $disk.Path -ine $Identity.DiskPath -or [string]$disk.UniqueId -ine $Identity.DiskUniqueId -or
        [uint64]$disk.Size -ne 128GB -or [string]$disk.BusType -notin @('Virtual', 'File Backed Virtual', '14', '15') -or
        $disk.Number -in $Identity.PreexistingDiskNumbers) {
        throw 'Target is not the newly attached, non-system lab VHD; refusing disk modification.'
    }
    return $disk
}

function Assert-AnyRemoteLabPartition {
    [CmdletBinding()]
    param(
        [Parameter(Mandatory)] [System.Collections.IDictionary] $Identity,
        [Parameter(Mandatory)] $Partition
    )
    $null = Assert-AnyRemoteLabDisk -Identity $Identity
    $current = Get-Partition -DiskNumber $Identity.DiskNumber -PartitionNumber $Partition.PartitionNumber -ErrorAction Stop
    if ($current.Guid -ine $Partition.Guid -or $current.Offset -ne $Partition.Offset -or
        $current.Size -ne $Partition.Size -or $current.DiskNumber -ne $Identity.DiskNumber -or
        $current.DriveLetter -ne $Partition.DriveLetter -or
        [uint64]$current.Offset + [uint64]$current.Size -gt 128GB) {
        throw 'Lab partition identity changed; refusing to format or use it.'
    }
    if ($current.DriveLetter) {
        $byLetter = @(Get-Partition -DriveLetter $current.DriveLetter -ErrorAction Stop)
        if ($byLetter.Count -ne 1 -or $byLetter[0].DiskNumber -ne $Identity.DiskNumber -or
            $byLetter[0].Guid -ine $Partition.Guid) {
            throw 'Deployment drive letter no longer resolves to the bound lab partition.'
        }
    }
    return $current
}

function Write-AnyRemoteLabGuestBootstrap {
    [CmdletBinding()]
    param([Parameter(Mandatory)] [string] $WindowsRoot, [Parameter(Mandatory)] [Security.SecureString] $Password)
    $guestDirectory = Join-Path $WindowsRoot 'AnyRemoteLab'
    $null = New-Item -ItemType Directory -Path $guestDirectory -ErrorAction Stop
    $cleanup = @'
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
$guestRoot = 'C:\AnyRemoteLab'
try {
    if ([Environment]::UserName -cne 'AnyRemoteLab' -or [Environment]::MachineName -ine 'ANYREMOTE-LAB') {
        throw 'Unexpected first-logon account or computer.'
    }
    $identity = [Security.Principal.WindowsIdentity]::GetCurrent()
    $principal = [Security.Principal.WindowsPrincipal]::new($identity)
    if (-not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
        throw 'First-logon cleanup requires its expected elevated administrator context.'
    }
    $key = 'HKLM:\SOFTWARE\Microsoft\Windows NT\CurrentVersion\Winlogon'
    New-ItemProperty -Path $key -Name AutoAdminLogon -Value '0' -PropertyType String -Force | Out-Null
    New-ItemProperty -Path $key -Name AutoLogonCount -Value 0 -PropertyType DWord -Force | Out-Null
    Remove-ItemProperty -Path $key -Name DefaultPassword -ErrorAction SilentlyContinue
    $cached = @('C:\Windows\Panther\Unattend.xml', 'C:\Windows\Panther\Unattend\Unattend.xml')
    foreach ($path in $cached) {
        if (Test-Path -LiteralPath $path) {
            $content = [IO.File]::ReadAllText($path)
            if ($content -notmatch 'AnyRemoteLab') { throw 'Unexpected cached answer file; refusing to remove it.' }
            Remove-Item -LiteralPath $path -Force
            $content = $null
        }
    }
    $values = Get-ItemProperty -Path $key
    if ($values.AutoAdminLogon -ne '0' -or $values.AutoLogonCount -ne 0 -or
        $null -ne $values.PSObject.Properties['DefaultPassword']) { throw 'Automatic logon cleanup did not verify.' }
    $ready = [ordered]@{
        schema_version = 1; user = 'AnyRemoteLab'; computer_name = 'ANYREMOTE-LAB'
        completed_utc = [DateTimeOffset]::UtcNow.ToString('o')
        auto_logon_disabled = $true; auto_logon_count = 0
        default_password_absent = $true; unattend_removed = $true
    }
    [IO.File]::WriteAllText((Join-Path $guestRoot 'first-logon-ready.json'), ($ready | ConvertTo-Json), [Text.UTF8Encoding]::new($false))
} catch {
    # Do not persist command text, XML, or exception messages containing secrets.
    [IO.File]::WriteAllText((Join-Path $guestRoot 'first-logon-failed.json'), '{"schema_version":1,"status":"cleanup_failed"}')
    exit 1
}
'@
    [IO.File]::WriteAllText((Join-Path $guestDirectory 'first-logon-cleanup.ps1'), $cleanup, [Text.UTF8Encoding]::new($false))
    $answerPath = Join-Path $WindowsRoot 'Windows\Panther\Unattend.xml'
    $null = [IO.Directory]::CreateDirectory([IO.Path]::GetDirectoryName($answerPath))
    if (Test-Path -LiteralPath $answerPath) { throw 'The fresh image unexpectedly contains an answer file; refusing to replace it.' }
    $bstr = [Runtime.InteropServices.Marshal]::SecureStringToBSTR($Password)
    $plain = $null
    $xml = $null
    try {
        $plain = [Runtime.InteropServices.Marshal]::PtrToStringBSTR($bstr)
        if ($plain.Length -lt 16 -or $plain.Length -gt 127 -or $plain -match '[\x00-\x1F]' -or
            $plain -notmatch '[A-Z]' -or $plain -notmatch '[a-z]' -or $plain -notmatch '[0-9]') {
            throw 'The dedicated lab password must be 16-127 characters and include uppercase, lowercase, and digits.'
        }
        $escaped = [Security.SecurityElement]::Escape($plain)
        $xml = @"
<?xml version="1.0" encoding="utf-8"?>
<unattend xmlns="urn:schemas-microsoft-com:unattend" xmlns:wcm="http://schemas.microsoft.com/WMIConfig/2002/State">
  <settings pass="specialize">
    <component name="Microsoft-Windows-Shell-Setup" processorArchitecture="amd64" publicKeyToken="31bf3856ad364e35" language="neutral" versionScope="nonSxS">
      <ComputerName>ANYREMOTE-LAB</ComputerName>
    </component>
  </settings>
  <settings pass="oobeSystem">
    <component name="Microsoft-Windows-International-Core" processorArchitecture="amd64" publicKeyToken="31bf3856ad364e35" language="neutral" versionScope="nonSxS">
      <InputLocale>0409:00000409</InputLocale><SystemLocale>en-US</SystemLocale><UILanguage>en-US</UILanguage><UserLocale>en-US</UserLocale>
    </component>
    <component name="Microsoft-Windows-Shell-Setup" processorArchitecture="amd64" publicKeyToken="31bf3856ad364e35" language="neutral" versionScope="nonSxS">
      <OOBE><HideEULAPage>true</HideEULAPage><HideOEMRegistrationScreen>true</HideOEMRegistrationScreen><HideOnlineAccountScreens>true</HideOnlineAccountScreens><HideWirelessSetupInOOBE>true</HideWirelessSetupInOOBE><ProtectYourPC>3</ProtectYourPC></OOBE>
      <UserAccounts><LocalAccounts><LocalAccount wcm:action="add"><Name>AnyRemoteLab</Name><DisplayName>AnyRemote Lab</DisplayName><Description>Dedicated disposable AnyRemote experiment account</Description><Group>Administrators</Group><Password><Value>$escaped</Value><PlainText>true</PlainText></Password></LocalAccount></LocalAccounts></UserAccounts>
      <AutoLogon><Enabled>true</Enabled><Username>AnyRemoteLab</Username><Domain>.</Domain><LogonCount>1</LogonCount><Password><Value>$escaped</Value><PlainText>true</PlainText></Password></AutoLogon>
      <FirstLogonCommands><SynchronousCommand wcm:action="add"><Order>1</Order><Description>Disable lab autologon and remove setup credentials</Description><CommandLine>powershell.exe -NoLogo -NoProfile -NonInteractive -WindowStyle Hidden -ExecutionPolicy Bypass -File C:\AnyRemoteLab\first-logon-cleanup.ps1</CommandLine></SynchronousCommand></FirstLogonCommands>
    </component>
  </settings>
</unattend>
"@
        # Only the newly deployed guest disk receives the answer file. Nothing
        # writes the password to command arguments, host logs, or the manifest.
        $null = [xml]$xml
        [IO.File]::WriteAllText($answerPath, $xml, [Text.UTF8Encoding]::new($false))
    } catch { throw 'Guest answer-file generation failed; no credentials are included in this error.' }
    finally {
        [Runtime.InteropServices.Marshal]::ZeroFreeBSTR($bstr)
        $plain = $null; $escaped = $null; $xml = $null
    }
}

function New-AnyRemoteLabVm {
    [CmdletBinding(SupportsShouldProcess)]
    param(
        [Parameter(Mandatory)] [string] $IsoPath,
        [Parameter(Mandatory)] [ValidatePattern('^[0-9a-fA-F]{64}$')] [string] $ExpectedIsoSha256,
        [Parameter(Mandatory)] [Security.SecureString] $GuestPassword,
        [string] $LabRoot = (Join-Path $PSScriptRoot '../artifacts/lab-vm'),
        [ValidateSet('AnyRemote-Win11Pro-Lab')] [string] $VmName = 'AnyRemote-Win11Pro-Lab'
    )
    $ErrorActionPreference = 'Stop'
    Set-StrictMode -Version Latest
    if (-not $IsWindows -or -not [Environment]::Is64BitProcess -or $PSVersionTable.PSVersion.Major -lt 7) {
        throw 'Use 64-bit PowerShell 7 on Windows.'
    }
    $identity = [Security.Principal.WindowsIdentity]::GetCurrent()
    $principal = [Security.Principal.WindowsPrincipal]::new($identity)
    if (-not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
        throw 'This operation needs an already elevated administrator process; the script does not trigger UAC.'
    }
    Import-Module Hyper-V -ErrorAction Stop
    Import-Module Storage -ErrorAction Stop
    Import-Module Dism -ErrorAction Stop
    foreach ($name in @('New-VM', 'New-VHD', 'Mount-VHD', 'Get-VHD', 'Enable-VMTPM', 'Set-VMKeyProtector', 'Get-WindowsImage')) {
        $null = Get-Command $name -ErrorAction Stop
    }
    if (@(Get-VM -ErrorAction Stop | Where-Object Name -eq $VmName).Count -ne 0) {
        throw 'The fixed lab VM name already exists; nothing will be replaced.'
    }
    $LabRoot = Assert-AnyRemoteLabPath -Path $LabRoot
    if (Test-Path -LiteralPath $LabRoot) { throw 'LabRoot already exists; choose a fresh path or review the existing recovery manifest.' }
    $parent = Assert-AnyRemoteLabPath -Path ([IO.Path]::GetDirectoryName($LabRoot)) -MustExist
    if (-not (Get-Item -LiteralPath $parent).PSIsContainer) { throw 'LabRoot parent is not a directory.' }
    $IsoPath = Assert-AnyRemoteLabPath -Path $IsoPath -MustExist
    if ([IO.Path]::GetExtension($IsoPath) -ine '.iso' -or (Get-Item -LiteralPath $IsoPath).PSIsContainer) {
        throw 'IsoPath must identify an existing ISO file.'
    }
    $dism = Join-Path $env:SystemRoot 'System32\dism.exe'
    $bcdboot = Join-Path $env:SystemRoot 'System32\bcdboot.exe'
    if (-not (Test-Path -LiteralPath $dism) -or -not (Test-Path -LiteralPath $bcdboot)) { throw 'Windows deployment tools are missing.' }
    $attached = Get-DiskImage -ImagePath $IsoPath -ErrorAction Stop
    if ($attached.Attached) { throw 'The ISO is already mounted; this script only owns mounts it creates.' }
    if (-not $PSCmdlet.ShouldProcess($LabRoot, 'Create a new offline Windows 11 Pro lab VM and new virtual disk')) {
        return [pscustomobject]@{ VmId = $null; ManifestPath = $null; LabRoot = $LabRoot; Status = 'Planned' }
    }

    $state = $null; $isoLock = $null; $ownIsoMount = $false; $ownVhdMount = $false
    $diskIdentity = $null; $vm = $null; $failure = $null
    try {
        # Hold the ISO open without write/delete sharing through deployment.
        $isoLock = [IO.FileStream]::new($IsoPath, [IO.FileMode]::Open, [IO.FileAccess]::Read, [IO.FileShare]::Read)
        $hasher = [Security.Cryptography.SHA256]::Create()
        try { $actualHash = [Convert]::ToHexString($hasher.ComputeHash($isoLock)) } finally { $hasher.Dispose() }
        if ($actualHash -ine $ExpectedIsoSha256) { throw 'ISO SHA256 mismatch; no lab resources were created.' }
        New-AnyRemoteProtectedLabDirectory -Path $LabRoot -CallerSid $identity.User.Value
        $state = [ordered]@{
            schema_version = 1; operation_id = [guid]::NewGuid().ToString(); created_utc = [DateTimeOffset]::UtcNow.ToString('o')
            updated_utc = $null; status = 'creating'; phase = 'protected_root_created'
            manifest_path = Join-Path $LabRoot 'recovery-manifest.json'; lab_root = $LabRoot
            vm_name = $VmName; vm_id = $null; vm_created = $false; vm_started = $false
            iso_path = $IsoPath; iso_sha256 = $actualHash; iso_mount_attempted = $false; iso_mounted_by_this_run = $false
            image = $null; vhd_path = Join-Path $LabRoot 'system.vhdx'; vhd_created = $false
            vhd_create_attempted = $false; vhd_mount_attempted = $false; vhd_mounted_by_this_run = $false; disk_identity = $null; partitions = @()
            guest_user = 'AnyRemoteLab'; guest_ready_marker = 'C:\AnyRemoteLab\first-logon-ready.json'
            guest_credentials_pending_cleanup = $false; failure_type = $null; failure_message = $null
            cleanup_errors = @(); recovery_note = 'No automatic resource deletion. Preserve this directory and VM; review IDs and mount ownership before recovery.'
        }
        Write-AnyRemoteLabManifest $state
        foreach ($folder in @('logs', 'scratch', 'vm')) { $null = New-Item -ItemType Directory -Path (Join-Path $LabRoot $folder) }
        $state.iso_mount_attempted = $true; $state.phase = 'mounting_iso'; Write-AnyRemoteLabManifest $state
        $iso = Mount-DiskImage -ImagePath $IsoPath -Access ReadOnly -PassThru -ErrorAction Stop
        $ownIsoMount = $true; $state.iso_mounted_by_this_run = $true; $state.phase = 'iso_mounted'
        Write-AnyRemoteLabManifest $state
        $isoVolumes = @($iso | Get-Volume | Where-Object DriveLetter)
        if ($isoVolumes.Count -ne 1) { throw 'Expected exactly one ISO volume with a drive letter.' }
        $isoRoot = "$($isoVolumes[0].DriveLetter):\"
        $images = @('sources\install.wim', 'sources\install.esd' | ForEach-Object { Join-Path $isoRoot $_ } | Where-Object { Test-Path -LiteralPath $_ })
        if ($images.Count -ne 1) { throw 'ISO must contain exactly one install.wim or install.esd.' }
        $metadataLog = Join-Path $LabRoot 'logs\image-metadata.log'
        $candidates = @()
        foreach ($entry in @(Get-WindowsImage -ImagePath $images[0] -LogPath $metadataLog)) {
            $detail = Get-WindowsImage -ImagePath $images[0] -Index $entry.ImageIndex -LogPath $metadataLog
            if ($detail.EditionId -eq 'Professional' -and [int]$detail.Architecture -eq 9 -and
                [version]$detail.Version -ge [version]'10.0.22000.0') { $candidates += $detail }
        }
        if ($candidates.Count -ne 1) { throw 'ISO must contain exactly one amd64 Windows 11 Professional image.' }
        $image = $candidates[0]
        $state.image = [ordered]@{ index = [int]$image.ImageIndex; name = [string]$image.ImageName; edition = [string]$image.EditionId; version = [string]$image.Version; architecture = [int]$image.Architecture }
        $state.phase = 'image_verified'; Write-AnyRemoteLabManifest $state

        $preexistingDisks = @(Get-Disk | ForEach-Object { [int]$_.Number })
        $state.vhd_create_attempted = $true; $state.phase = 'creating_vhd'; Write-AnyRemoteLabManifest $state
        $newVhd = New-VHD -Path $state.vhd_path -Dynamic -SizeBytes 128GB -ErrorAction Stop
        $state.vhd_created = $true; $state.phase = 'vhd_created'; Write-AnyRemoteLabManifest $state
        $state.vhd_mount_attempted = $true; $state.phase = 'mounting_vhd'; Write-AnyRemoteLabManifest $state
        $mountedVhd = Mount-VHD -Path $state.vhd_path -NoDriveLetter -PassThru -ErrorAction Stop
        $ownVhdMount = $true; $state.vhd_mounted_by_this_run = $true
        $disks = @($mountedVhd | Get-Disk)
        if ($disks.Count -ne 1 -or [string]::IsNullOrWhiteSpace($disks[0].Path)) { throw 'Cannot uniquely identify the mounted new VHD disk.' }
        $diskIdentity = [ordered]@{
            VhdPath = [IO.Path]::GetFullPath($state.vhd_path); VhdIdentifier = [string]$newVhd.DiskIdentifier
            DiskNumber = [int]$disks[0].Number; DiskPath = [string]$disks[0].Path; DiskUniqueId = [string]$disks[0].UniqueId
            PreexistingDiskNumbers = $preexistingDisks
        }
        $state.disk_identity = $diskIdentity; $state.phase = 'vhd_identity_bound'; Write-AnyRemoteLabManifest $state
        $disk = Assert-AnyRemoteLabDisk $diskIdentity
        if ($disk.PartitionStyle -ne 'RAW' -or @(Get-Partition -DiskNumber $disk.Number -ErrorAction SilentlyContinue).Count -gt 0) {
            throw 'New VHD is not blank; refusing to initialize or erase anything.'
        }
        $null = $disk | Initialize-Disk -PartitionStyle GPT -PassThru -Confirm:$false
        $null = Assert-AnyRemoteLabDisk $diskIdentity
        $efi = New-Partition -DiskNumber $diskIdentity.DiskNumber -Size 400MB -GptType '{c12a7328-f81f-11d2-ba4b-00a0c93ec93b}' -AssignDriveLetter
        $efiCurrent = Assert-AnyRemoteLabPartition $diskIdentity $efi
        $null = Format-Volume -Partition $efiCurrent -FileSystem FAT32 -NewFileSystemLabel 'AnyRemoteEFI' -Confirm:$false
        $null = Assert-AnyRemoteLabDisk $diskIdentity
        $msr = New-Partition -DiskNumber $diskIdentity.DiskNumber -Size 16MB -GptType '{e3c9e316-0b5c-4db8-817d-f92df00215ae}'
        $null = Assert-AnyRemoteLabDisk $diskIdentity
        $windows = New-Partition -DiskNumber $diskIdentity.DiskNumber -UseMaximumSize -GptType '{ebd0a0a2-b9e5-4433-87c0-68b6b72699c7}' -AssignDriveLetter
        $windowsCurrent = Assert-AnyRemoteLabPartition $diskIdentity $windows
        $null = Format-Volume -Partition $windowsCurrent -FileSystem NTFS -NewFileSystemLabel 'AnyRemoteWindows' -Confirm:$false
        $state.partitions = @($efi, $msr, $windows | Select-Object DiskNumber, PartitionNumber, Guid, Offset, Size, DriveLetter)
        $state.phase = 'partitions_formatted'; Write-AnyRemoteLabManifest $state
        $efi = Assert-AnyRemoteLabPartition $diskIdentity $efi
        $windows = Assert-AnyRemoteLabPartition $diskIdentity $windows
        if (-not $efi.DriveLetter -or -not $windows.DriveLetter -or $efi.DriveLetter -eq $windows.DriveLetter) {
            throw 'New lab partitions do not have distinct deployment drive letters.'
        }
        $windowsRoot = "$($windows.DriveLetter):\"
        $efiRoot = "$($efi.DriveLetter):"
        $state.phase = 'applying_windows_image'; Write-AnyRemoteLabManifest $state
        Invoke-AnyRemoteLabNative -Executable $dism -Arguments @('/English', '/Apply-Image', "/ImageFile:$($images[0])", "/Index:$($image.ImageIndex)", "/ApplyDir:$windowsRoot", '/CheckIntegrity', "/ScratchDir:$(Join-Path $LabRoot 'scratch')", "/LogPath:$(Join-Path $LabRoot 'logs\dism-apply.log')") -LogPath (Join-Path $LabRoot 'logs\dism-console.log')
        $null = Assert-AnyRemoteLabPartition $diskIdentity $windows
        $null = Assert-AnyRemoteLabPartition $diskIdentity $efi
        $state.phase = 'configuring_guest_boot'; Write-AnyRemoteLabManifest $state
        # /s explicitly binds boot files to the new ESP and avoids host NVRAM changes.
        Invoke-AnyRemoteLabNative -Executable $bcdboot -Arguments @((Join-Path $windowsRoot 'Windows'), '/s', $efiRoot, '/f', 'UEFI') -LogPath (Join-Path $LabRoot 'logs\bcdboot.log')
        $null = Assert-AnyRemoteLabPartition $diskIdentity $windows
        Write-AnyRemoteLabGuestBootstrap -WindowsRoot $windowsRoot -Password $GuestPassword
        $state.guest_credentials_pending_cleanup = $true; $state.phase = 'guest_bootstrap_written'; Write-AnyRemoteLabManifest $state
        $null = Assert-AnyRemoteLabDisk $diskIdentity
        $null = Dismount-VHD -Path $state.vhd_path -ErrorAction Stop
        $ownVhdMount = $false; $state.vhd_mounted_by_this_run = $false
        $state.phase = 'creating_vm'; Write-AnyRemoteLabManifest $state
        $vm = New-VM -Name $VmName -Generation 2 -MemoryStartupBytes 4GB -VHDPath $state.vhd_path -Path (Join-Path $LabRoot 'vm') -ErrorAction Stop
        $state.vm_id = $vm.Id.ToString(); $state.vm_created = $true; Write-AnyRemoteLabManifest $state
        $vm | Set-VM -AutomaticStartAction Nothing -AutomaticStopAction ShutDown -AutomaticCheckpointsEnabled $false -CheckpointType Standard
        $vm | Set-VMProcessor -Count 4
        $vm | Set-VMMemory -DynamicMemoryEnabled $false -StartupBytes 4GB
        # Only adapters of the exact newly returned VM object are removed.
        foreach ($adapter in @(Get-VMNetworkAdapter -VM $vm)) { $adapter | Remove-VMNetworkAdapter -Confirm:$false }
        Set-VMKeyProtector -VM $vm -NewLocalKeyProtector
        Enable-VMTPM -VM $vm
        $bootDisk = @(Get-VMHardDiskDrive -VM $vm)
        if ($bootDisk.Count -ne 1 -or [IO.Path]::GetFullPath($bootDisk[0].Path) -ine $state.vhd_path) { throw 'New VM boot disk did not match its manifest.' }
        Set-VMFirmware -VM $vm -EnableSecureBoot On -SecureBootTemplate 'MicrosoftWindows' -FirstBootDevice $bootDisk[0]
        $vm = Get-VM -Id $vm.Id
        if ($vm.State -ne 'Off' -or $vm.Generation -ne 2 -or $vm.ProcessorCount -ne 4 -or $vm.CheckpointType -ne 'Standard' -or
            $vm.MemoryStartup -ne 4GB -or $vm.DynamicMemoryEnabled -or @(Get-VMNetworkAdapter -VM $vm).Count -ne 0 -or
            (Get-VMFirmware -VM $vm).SecureBoot -ne 'On' -or -not (Get-VMSecurity -VM $vm).TpmEnabled) {
            throw 'New VM settings did not pass the fixed lab configuration checks.'
        }
        $state.status = 'ready_to_start'; $state.phase = 'vm_configured_and_off'
    } catch {
        $failure = $_
        if ($null -ne $state) {
            $state.status = 'failed'; $state.failure_type = $_.Exception.GetType().FullName
            $state.failure_message = $_.Exception.Message
        }
    } finally {
        if ($ownVhdMount -and $null -ne $state) {
            try {
                $mounted = Get-VHD -Path $state.vhd_path -ErrorAction Stop
                if ($null -eq $diskIdentity -or [string]$mounted.DiskIdentifier -ine $diskIdentity.VhdIdentifier) {
                    throw 'VHD mount identity was not established; manual recovery is required.'
                }
                $null = Dismount-VHD -Path $state.vhd_path -ErrorAction Stop
                $state.vhd_mounted_by_this_run = $false
            } catch { $state.cleanup_errors += "VHD detach failed: $($_.Exception.Message)" }
        }
        if ($ownIsoMount) {
            try {
                $null = Dismount-DiskImage -ImagePath $IsoPath -ErrorAction Stop
                if ($null -ne $state) { $state.iso_mounted_by_this_run = $false }
            } catch { if ($null -ne $state) { $state.cleanup_errors += "ISO detach failed: $($_.Exception.Message)" } }
        }
        if ($null -ne $isoLock) { $isoLock.Dispose() }
        if ($null -ne $state) {
            if ($state.cleanup_errors.Count -gt 0) { $state.status = 'recovery_required' }
            Write-AnyRemoteLabManifest $state
        }
    }
    if ($null -ne $failure) {
        $recovery = if ($null -ne $state) { $state.manifest_path } else { 'No lab manifest was created.' }
        throw "Lab creation failed: $($failure.Exception.Message) Recovery: $recovery"
    }
    if ($state.status -ne 'ready_to_start') { throw "Lab requires recovery before starting: $($state.manifest_path)" }
    return [pscustomobject]@{ VmId = $state.vm_id; ManifestPath = $state.manifest_path; LabRoot = $LabRoot; Status = $state.status }
}

if ($MyInvocation.InvocationName -ne '.') {
    if (-not $IsoPath -or -not $ExpectedIsoSha256 -or $null -eq $GuestPassword) {
        throw 'Supply -IsoPath, -ExpectedIsoSha256 and a dedicated -GuestPassword SecureString, or dot-source this file to import New-AnyRemoteLabVm.'
    }
    New-AnyRemoteLabVm @PSBoundParameters
}
