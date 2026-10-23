#Requires -Version 7.0
[CmdletBinding()]
param([Parameter(Mandatory)][string]$Record)
$ErrorActionPreference = 'Stop'
. "$PSScriptRoot/WindowsSessionInstallation.ps1"
Assert-SessionInstallerAdministrator
$recordPath = Get-SessionInstallerPath $Record
Assert-SessionInstallerProtected $recordPath
$state = Get-Content -LiteralPath $recordPath -Raw | ConvertFrom-Json
if ($state.component -cne 'anyremote-windows-session-provider' -or $state.phase -eq 'removed') { throw 'Not an active provider installation record' }
$allowed = @('SOFTWARE\Classes\CLSID\{0A735592-0A79-45E3-A0B0-F8CCED661197}',
    'SYSTEM\CurrentControlSet\Control\Terminal Server\WinStations\AnyRemoteSession')
$registry = [Microsoft.Win32.RegistryKey]::OpenBaseKey('LocalMachine', 'Registry64')
try {
    foreach ($path in $state.created_keys) {
        if ($path -cnotin $allowed) { throw 'Unexpected registry path in record' }
        $key = $registry.OpenSubKey($path)
        if (!$key) { continue }
        try {
            if ($key.GetValue('AnyRemoteInstallRun') -cne $state.run_id) { throw "Registration ownership changed: $path" }
            if ($path -eq $allowed[0]) {
                $inproc = $key.OpenSubKey('InprocServer32')
                try { if (!$inproc -or $inproc.GetValue('') -cne $state.dll) { throw 'Provider DLL registration changed' } }
                finally { if ($inproc) { $inproc.Dispose() } }
            } elseif ($key.GetValue('LoadableProtocol_Object') -cne '{0A735592-0A79-45E3-A0B0-F8CCED661197}') {
                throw 'Provider listener registration changed'
            }
        } finally { $key.Dispose() }
    }
    foreach ($path in $state.created_keys) { $registry.DeleteSubKeyTree($path, $false) }
    $state.phase = 'removed'; $state.restart_required = $true
    Save-SessionInstallRecord $recordPath $state
    $state | ConvertTo-Json -Depth 5
} finally { $registry.Dispose() }
