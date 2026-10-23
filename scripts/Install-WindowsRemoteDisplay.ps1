#Requires -Version 7.0
[CmdletBinding()]
param([Parameter(Mandatory)][string]$PackageDirectory, [Parameter(Mandatory)][string]$Record)
$ErrorActionPreference = 'Stop'
. "$PSScriptRoot/WindowsSessionInstallation.ps1"
Assert-SessionInstallerAdministrator
Initialize-SessionInstallerNative
$directory = Get-SessionInstallerPath $PackageDirectory
$recordPath = Get-SessionInstallerPath $Record
$manifest = Get-Content -LiteralPath (Join-Path $directory 'package.json') -Raw | ConvertFrom-Json
if ($manifest.hardware_id -cne 'AnyRemote_RemoteDisplay') { throw 'Unexpected remote display package identity' }
$files = @('AnyRemoteRemoteDisplay.dll', 'AnyRemoteRemoteDisplay.inf', 'AnyRemoteRemoteDisplay.cat', 'THIRD-PARTY.txt')
foreach ($name in $files) {
    $path = Get-SessionInstallerPath (Join-Path $directory $name)
    if ((Get-FileHash -LiteralPath $path -Algorithm SHA256).Hash -cne $manifest.files.$name) { throw "Package hash mismatch: $name" }
}
$inf = Join-Path $directory 'AnyRemoteRemoteDisplay.inf'
if ((Get-Content -LiteralPath $inf -Raw) -notmatch '(?m)^%Device%=Install,AnyRemote_RemoteDisplay\s*$') { throw 'INF hardware ID mismatch' }
$state = [ordered]@{ component = 'anyremote-windows-remote-display'; phase = 'installing';
    package_directory = $directory; inf_sha256 = $manifest.files.'AnyRemoteRemoteDisplay.inf'; published_inf = $null; hardware_id = $manifest.hardware_id }
New-SessionInstallRecord $recordPath $state
# SetupAPI checks catalog trust. This command never changes certificate stores or driver-signing policy.
$published = [AnyRemoteSessionInstallation]::StageDriver($inf)
$state.published_inf = [IO.Path]::GetFileName($published)
$state.phase = 'installed'
Save-SessionInstallRecord $recordPath $state
$state | ConvertTo-Json -Depth 4
