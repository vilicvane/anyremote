#Requires -Version 7.0
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$Endpoint,
    [Parameter(Mandatory)][string]$ClientIdentity,
    [switch]$Software,
    [string]$Executable = (Join-Path $PSScriptRoot '../apps/desktop/src-tauri/target/release/anyremote-desktop.exe')
)

$ErrorActionPreference = 'Stop'
$address = $null
if (-not [Net.IPEndPoint]::TryParse($Endpoint, [ref]$address) -or $address.Port -eq 0) {
    throw 'Endpoint must be an IP address and a nonzero UDP port, for example 127.0.0.1:47990 or [::1]:47990.'
}
if (-not (Test-Path -LiteralPath $ClientIdentity -PathType Leaf)) {
    throw 'Client identity file not found. Use the client.json issued for this host.'
}
if (-not (Test-Path -LiteralPath $Executable -PathType Leaf)) {
    throw 'Build the desktop client using pnpm desktop:build in apps/desktop, or pass -Executable.'
}

$binary = Get-Item -LiteralPath $Executable
$sessionId = [Diagnostics.Process]::GetCurrentProcess().SessionId
if (Get-Process -Name $binary.BaseName -ErrorAction SilentlyContinue | Where-Object SessionId -eq $sessionId) {
    throw 'AnyRemote is already running. Exit it from the tray before starting with a new connection profile.'
}

$start = [Diagnostics.ProcessStartInfo]::new($binary.FullName)
$start.UseShellExecute = $false
$start.WorkingDirectory = $binary.DirectoryName
$start.Environment['ANYREMOTE_REMOTE_ADDRESS'] = $address.ToString()
$start.Environment['ANYREMOTE_REMOTE_IDENTITY'] = (Get-Item -LiteralPath $ClientIdentity).FullName
if ($Software) {
    $start.Environment['ANYREMOTE_REMOTE_SOFTWARE'] = '1'
} else {
    $null = $start.Environment.Remove('ANYREMOTE_REMOTE_SOFTWARE')
}
$client = [Diagnostics.Process]::Start($start)
try {
    if ($client.WaitForExit(750)) {
        throw "AnyRemote exited during startup (code $($client.ExitCode)). Check for an existing tray instance and the selected executable."
    }
    [pscustomobject]@{ ProcessId = $client.Id; Endpoint = $address.ToString() }
} finally {
    $client.Dispose()
}
