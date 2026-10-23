#Requires -Version 7.0
[CmdletBinding()]
param([Parameter(Mandatory)][string]$Record)
$ErrorActionPreference = 'Stop'
. "$PSScriptRoot/WindowsSessionInstallation.ps1"
Assert-SessionInstallerAdministrator
Initialize-SessionInstallerNative
$recordPath = Get-SessionInstallerPath $Record
Assert-SessionInstallerProtected $recordPath
$state = Get-Content -LiteralPath $recordPath -Raw | ConvertFrom-Json
if ($state.component -cne 'anyremote-windows-remote-display' -or $state.phase -ne 'installed' -or
    $state.hardware_id -cne 'AnyRemote_RemoteDisplay' -or $state.published_inf -notmatch '^oem\d+\.inf$') {
    throw 'Not an installed remote display package record'
}
$published = Join-Path $env:windir ('Inf/' + $state.published_inf)
if ((Get-FileHash -LiteralPath $published -Algorithm SHA256).Hash -cne $state.inf_sha256) { throw 'Published INF changed since this installation' }
[AnyRemoteSessionInstallation]::RemoveDriver($state.published_inf)
$state.phase = 'removed'
Save-SessionInstallRecord $recordPath $state
$state | ConvertTo-Json -Depth 4
