#Requires -Version 7.0
[CmdletBinding()]
param([switch] $UserConfirmedSequence)
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
if (-not $UserConfirmedSequence) { throw 'The ongoing VM setup must be authorized.' }
$principal = [Security.Principal.WindowsPrincipal]::new([Security.Principal.WindowsIdentity]::GetCurrent())
if (-not [Environment]::Is64BitProcess -or -not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) { throw 'Already elevated PowerShell 7 required.' }
$lab = 'C:\Users\vilicvane\Projects\vilicvane\anyremote\artifacts\lab-vm'
$stage = 'C:\ProgramData\AnyRemoteLab-7f06483d305746bdba374a209e1148bb'
$planBytes = [IO.File]::ReadAllBytes((Join-Path $stage 'approved-plan.json'))
if ([Convert]::ToHexString([Security.Cryptography.SHA256]::HashData($planBytes)) -ne 'A00B88108B3ACFB2345D9774D27FB9431F6FC7698C5C6648C8C3619264D8C352') { throw 'Protected setup plan mismatch.' }
$plan = [Text.Encoding]::UTF8.GetString($planBytes) | ConvertFrom-Json
foreach ($entry in $plan.host_scripts) {
    if ((Get-FileHash -LiteralPath (Join-Path $stage $entry.name) -Algorithm SHA256).Hash -ne $entry.sha256) { throw 'Protected host script mismatch.' }
}
. (Join-Path $stage 'New-LabVm.ps1')
$null = Assert-AnyRemoteLabPath $lab -MustExist
$state = Get-Content -LiteralPath (Join-Path $lab 'recovery-manifest.json') -Raw | ConvertFrom-Json -AsHashtable
if ($state.operation_id -ne '16b7a60a-38e8-4e29-baaf-9038a704951f' -or $state.status -ne 'failed' -or
    $state.phase -ne 'configuring_guest_boot' -or $state.vm_created -or $state.vm_id -or
    $state.vhd_mounted_by_this_run -or $state.iso_mounted_by_this_run -or $state.cleanup_errors.Count -ne 0 -or
    $state.vhd_path -ne (Join-Path $lab 'system.vhdx') -or $state.image.edition -ne 'Professional') {
    throw 'Recovery only accepts the identified detached lab image after successful DISM application.'
}
Import-Module Hyper-V
Import-Module Storage
if (@(Get-VM | Where-Object Name -eq 'AnyRemote-Win11Pro-Lab').Count) { throw 'The VM already exists.' }
$vhd = Get-VHD -Path $state.vhd_path
if ($vhd.Attached -or $vhd.Size -ne 128GB -or $vhd.DiskIdentifier.ToString() -ne $state.disk_identity.VhdIdentifier) { throw 'VHD identity changed.' }
$credential = Import-Clixml -LiteralPath (Join-Path $stage 'guest-credential.clixml')
if ($credential.UserName -ne 'AnyRemoteLab') { throw 'Unexpected dedicated guest credential.' }
$mounted = $false
$statusFile = Join-Path $stage 'completion-status.json'
$vmId = $null
function Write-CompletionStatus([string] $Phase, [string] $Failure = '') {
    [ordered]@{phase=$Phase; utc=[DateTime]::UtcNow.ToString('o'); vm_id=$vmId; failure=$Failure} |
        ConvertTo-Json | Set-Content -LiteralPath $statusFile -Encoding utf8
}
try {
    Write-CompletionStatus 'reattaching_owned_image'
    $existingDisks = @(Get-Disk | ForEach-Object { [int]$_.Number })
    $mountedVhd = Mount-VHD -Path $state.vhd_path -NoDriveLetter -PassThru
    $mounted = $true
    $disk = $mountedVhd | Get-Disk
    $identity = [ordered]@{VhdPath=$state.vhd_path; VhdIdentifier=$state.disk_identity.VhdIdentifier;
        DiskNumber=[int]$disk.Number; DiskPath=[string]$disk.Path; DiskUniqueId=[string]$disk.UniqueId; PreexistingDiskNumbers=$existingDisks}
    $null = Assert-AnyRemoteLabDisk $identity
    $partitions = @(Get-Partition -DiskNumber $disk.Number)
    $efi = @($partitions | Where-Object Guid -eq $state.partitions[0].Guid)
    $windows = @($partitions | Where-Object Guid -eq $state.partitions[2].Guid)
    if ($efi.Count -ne 1 -or $windows.Count -ne 1 -or $efi[0].Size -ne 400MB -or
        $windows[0].Size -ne $state.partitions[2].Size) { throw 'Recorded guest partitions do not match.' }
    foreach ($part in @($efi[0],$windows[0])) {
        $null = Assert-AnyRemoteLabPartition $identity $part
        if ([string]$part.DriveLetter -notmatch '^[A-Z]$') { $part | Add-PartitionAccessPath -AssignDriveLetter }
    }
    $efiPart = Get-Partition -DiskNumber $disk.Number -PartitionNumber $efi[0].PartitionNumber
    $winPart = Get-Partition -DiskNumber $disk.Number -PartitionNumber $windows[0].PartitionNumber
    if ([string]$efiPart.DriveLetter -notmatch '^[A-Z]$' -or [string]$winPart.DriveLetter -notmatch '^[A-Z]$') { throw 'Guest partition drive letters missing.' }
    $null = Assert-AnyRemoteLabPartition $identity $efiPart
    $null = Assert-AnyRemoteLabPartition $identity $winPart
    $winRoot = "$($winPart.DriveLetter):\"
    $efiRoot = "$($efiPart.DriveLetter):"
    if (-not (Test-Path -LiteralPath (Join-Path $winRoot 'Windows\System32\winload.efi'))) { throw 'Installed Windows image is incomplete.' }
    Write-CompletionStatus 'retrying_guest_boot_files'
    $bootReady = $false
    try {
        # /s binds the operation to this VHD's ESP, /offline avoids online boot servicing.
        Invoke-AnyRemoteLabNative -Executable (Join-Path $env:SystemRoot 'System32\bcdboot.exe') `
            -Arguments @((Join-Path $winRoot 'Windows'),'/s',$efiRoot,'/f','UEFI','/c','/v','/offline') `
            -LogPath (Join-Path $lab 'logs\bcdboot-retry.log')
        $bootReady = $true
    } catch {
        # Continue to a VM with the installation ISO, so further diagnosis runs
        # inside the guest. Never touch the host boot store or firmware entries.
        $state.boot_retry_error = $_.Exception.Message
    }
    $null = Assert-AnyRemoteLabPartition $identity $winPart
    Write-AnyRemoteLabGuestBootstrap -WindowsRoot $winRoot -Password $credential.Password
    $state.guest_credentials_pending_cleanup = $true
    Dismount-VHD -Path $state.vhd_path
    $mounted = $false
    $state.disk_identity = $identity
    $state.phase = 'creating_vm_after_boot_recovery'
    Write-AnyRemoteLabManifest $state
    $vm = New-VM -Name 'AnyRemote-Win11Pro-Lab' -Generation 2 -MemoryStartupBytes 4GB -VHDPath $state.vhd_path -Path (Join-Path $lab 'vm')
    $vmId = $vm.Id
    $state.vm_id = $vm.Id.ToString(); $state.vm_created = $true
    Write-AnyRemoteLabManifest $state
    $vm | Set-VM -AutomaticStartAction Nothing -AutomaticStopAction ShutDown -AutomaticCheckpointsEnabled $false -CheckpointType Standard
    $vm | Set-VMProcessor -Count 4
    $vm | Set-VMMemory -DynamicMemoryEnabled $false -StartupBytes 4GB
    foreach ($adapter in @(Get-VMNetworkAdapter -VM $vm)) { $adapter | Remove-VMNetworkAdapter -Confirm:$false }
    Set-VMKeyProtector -VM $vm -NewLocalKeyProtector
    Enable-VMTPM -VM $vm
    $bootDevice = Get-VMHardDiskDrive -VM $vm
    if (-not $bootReady) {
        $bootDevice = Add-VMDvdDrive -VM $vm -Path $plan.iso.path -Passthru
    }
    Set-VMFirmware -VM $vm -EnableSecureBoot On -SecureBootTemplate MicrosoftWindows -FirstBootDevice $bootDevice
    $state.status = 'ready_to_start'; $state.phase = if ($bootReady) {'vm_configured_and_off'} else {'vm_configured_for_winpe_repair'}
    $state.boot_repaired_on_host = $bootReady
    Write-AnyRemoteLabManifest $state
    $exchange = Join-Path $lab 'exchange'
    New-AnyRemoteProtectedLabDirectory -Path $exchange -CallerSid ([Security.Principal.WindowsIdentity]::GetCurrent().User.Value)
    $acl = Get-Acl -LiteralPath $exchange
    $acl.AddAccessRule([Security.AccessControl.FileSystemAccessRule]::new(
        [Security.Principal.WindowsIdentity]::GetCurrent().User,[Security.AccessControl.FileSystemRights]::Modify,
        [Security.AccessControl.InheritanceFlags]'ContainerInherit, ObjectInherit',[Security.AccessControl.PropagationFlags]::None,[Security.AccessControl.AccessControlType]::Allow))
    Set-Acl -LiteralPath $exchange -AclObject $acl
    foreach ($leaf in @('inbox','outbox','files')) { $null=New-Item -ItemType Directory -Path (Join-Path $exchange $leaf) }
    [ordered]@{schema=1;vm_id=$vmId;vm_name='AnyRemote-Win11Pro-Lab';stage=$stage;exchange_directory=$exchange;
        guest_username='AnyRemoteLab';credential_path=(Join-Path $stage 'guest-credential.clixml');boot_ready=$bootReady} |
        ConvertTo-Json | Set-Content -LiteralPath (Join-Path $exchange 'bootstrap.json') -Encoding utf8
    Start-VM -VM $vm
    $state.vm_started=$true; Write-AnyRemoteLabManifest $state
    Write-CompletionStatus 'controller_starting'
    & (Join-Path $stage 'Invoke-LabVmController.ps1') -VmId $vmId -LabRoot $lab -ExchangeDirectory $exchange -GuestCredential $credential
    Write-CompletionStatus 'controller_exited'
} catch {
    Write-CompletionStatus 'failed' $_.Exception.Message
    throw
} finally {
    if ($mounted) { Dismount-VHD -Path $state.vhd_path }
}
