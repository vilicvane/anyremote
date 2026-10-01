#Requires -Version 7.0
[CmdletBinding()]
param(
    [ValidateSet('Register','Remove')][string] $Mode = 'Register'
)

# One isolated host/guest channel for the disposable lab; no NIC or RDP changes.
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$principal = [Security.Principal.WindowsPrincipal]::new([Security.Principal.WindowsIdentity]::GetCurrent())
if (-not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) { throw 'Run from an elevated PowerShell.' }
$vmId = [Guid]'027e6e7d-f556-4fe7-8f75-f117f18c4428'
$serviceId = 'b8f17f92-eba9-4ed8-871f-93601ed34276'
$name = 'AnyRemote single-app lab demo'
$registryParent = 'HKLM:\SOFTWARE\Microsoft\Windows NT\CurrentVersion\Virtualization\GuestCommunicationServices'
$registryPath = Join-Path $registryParent $serviceId
Import-Module Hyper-V
$vm = Get-VM -Id $vmId -ErrorAction Stop
if ($vm.Name -ne 'AnyRemote-Win11Pro-Lab') { throw 'Unexpected VM identity.' }

if ($Mode -eq 'Register') {
    if (Test-Path -LiteralPath $registryPath) { throw 'Channel already exists; inspect it before retrying.' }
    $key = New-Item -Path $registryParent -Name $serviceId -ErrorAction Stop
    try {
        $key.SetValue('ElementName', $name, [Microsoft.Win32.RegistryValueKind]::String)
        $key.SetValue('AnyRemoteLabVmId', $vmId.ToString('D'), [Microsoft.Win32.RegistryValueKind]::String)
        if ($key.GetValue('ElementName') -cne $name -or $key.GetValue('AnyRemoteLabVmId') -cne $vmId.ToString('D')) {
            throw 'Channel registration readback failed.'
        }
    } finally { $key.Dispose() }
} else {
    $key = Get-Item -LiteralPath $registryPath -ErrorAction Stop
    try {
        if ($key.GetValue('ElementName') -cne $name -or $key.GetValue('AnyRemoteLabVmId') -cne $vmId.ToString('D') -or
            $key.GetSubKeyNames().Count -ne 0 -or @($key.GetValueNames() | Where-Object { $_ -notin @('ElementName','AnyRemoteLabVmId') }).Count -ne 0) {
            throw 'Channel identity or contents changed; refuse removal.'
        }
    } finally { $key.Dispose() }
    Remove-Item -LiteralPath $registryPath -ErrorAction Stop
    if (Test-Path -LiteralPath $registryPath) { throw 'Channel removal failed.' }
}
[ordered]@{utc=[DateTime]::UtcNow.ToString('o');mode=$Mode;vm_id=$vmId;service_id=$serviceId;registered=(Test-Path -LiteralPath $registryPath)} | ConvertTo-Json -Compress
