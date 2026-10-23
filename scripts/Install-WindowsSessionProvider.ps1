#Requires -Version 7.0
[CmdletBinding()]
param([Parameter(Mandatory)][string]$DllPath, [Parameter(Mandatory)][string]$Record)
$ErrorActionPreference = 'Stop'
. "$PSScriptRoot/WindowsSessionInstallation.ps1"
Assert-SessionInstallerAdministrator
Initialize-SessionInstallerNative
$dll = Get-SessionInstallerPath $DllPath
$recordPath = Get-SessionInstallerPath $Record
if ([IO.Path]::GetFileName($dll) -cne 'anyremote_windows_session_provider.dll') { throw 'Unexpected provider DLL filename' }
$directory = Split-Path $dll -Parent
foreach ($path in @($directory, $dll, (Join-Path $directory 'connection.json'))) { Assert-SessionInstallerProtected $path }
$config = Get-Content -LiteralPath (Join-Path $directory 'connection.json') -Raw | ConvertFrom-Json
if ($config.run_id -notmatch '^[0-9a-fA-F]{8}(-[0-9a-fA-F]{4}){3}-[0-9a-fA-F]{12}$') { throw 'Invalid connection run ID' }
$serviceSid = ([Security.Principal.NTAccount]::new('NT SERVICE', 'TermService')).Translate([Security.Principal.SecurityIdentifier]).Value
$keys = @('SOFTWARE\Classes\CLSID\{0A735592-0A79-45E3-A0B0-F8CCED661197}',
    'SYSTEM\CurrentControlSet\Control\Terminal Server\WinStations\AnyRemoteSession')
$registry = [Microsoft.Win32.RegistryKey]::OpenBaseKey('LocalMachine', 'Registry64')
try {
    foreach ($keyPath in $keys) {
        $key = $registry.OpenSubKey($keyPath)
        if ($key) { $key.Dispose(); throw "Existing component registration: $keyPath" }
    }
    $log = Join-Path $directory 'logs'
    if (Test-Path -LiteralPath $log) { throw 'Use a fresh provider directory without a prior logs folder' }
    New-Item -ItemType Directory -Path $log | Out-Null
    $acl = [Security.AccessControl.DirectorySecurity]::new()
    $acl.SetSecurityDescriptorSddlForm("O:BAG:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;0x1301bf;;;$serviceSid)")
    Set-Acl -LiteralPath $log -AclObject $acl
    $state = [ordered]@{ component = 'anyremote-windows-session-provider'; run_id = $config.run_id;
        dll = $dll; dll_sha256 = (Get-FileHash -LiteralPath $dll).Hash; keys = $keys; created_keys = @(); phase = 'installing'; restart_required = $true }
    New-SessionInstallRecord $recordPath $state
    foreach ($keyPath in $keys) {
        [AnyRemoteSessionInstallation]::CreateKey($keyPath, "O:BAG:BAD:P(A;CI;KA;;;SY)(A;CI;KA;;;BA)(A;CI;KR;;;$serviceSid)")
        $state.created_keys += $keyPath
        Save-SessionInstallRecord $recordPath $state
        $key = $registry.OpenSubKey($keyPath, $true)
        try {
            $key.SetValue('AnyRemoteInstallRun', $config.run_id, 'String')
            if ($keyPath -eq $keys[0]) {
                $inproc = $key.CreateSubKey('InprocServer32')
                try { $inproc.SetValue('', $dll, 'String'); $inproc.SetValue('ThreadingModel', 'Free', 'String') } finally { $inproc.Dispose() }
            } else {
                $key.SetValue('LoadableProtocol_Object', '{0A735592-0A79-45E3-A0B0-F8CCED661197}', 'String')
                $key.SetValue('fEnableWinStation', 1, 'DWord')
            }
            $key.Flush()
        } finally { $key.Dispose() }
    }
    $state.phase = 'installed'
    Save-SessionInstallRecord $recordPath $state
    $state | ConvertTo-Json -Depth 5
} finally { $registry.Dispose() }
