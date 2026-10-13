[CmdletBinding()]
param(
    [ValidateSet('Identity', 'Host', 'Client')]
    [string]$Mode = 'Client',
    [string]$Endpoint = '127.0.0.1:47990',
    [string]$IdentityDirectory,
    [UInt64[]]$Window = @(),
    [switch]$Fixture,
    [switch]$Software,
    [switch]$NoActivate,
    [switch]$Rebuild
)

$ErrorActionPreference = 'Stop'
$workspace = [IO.Path]::GetFullPath((Join-Path $PSScriptRoot '..'))
if (-not $IdentityDirectory) {
    $IdentityDirectory = Join-Path $workspace 'artifacts/debug-identities'
}
$IdentityDirectory = [IO.Path]::GetFullPath($IdentityDirectory)
$package = if ($Mode -eq 'Host') { 'anyremote-windows-host' } else { 'anyremote-debug-client' }
$binary = Join-Path $workspace ('target/debug/' + $package + '.exe')
if ($Rebuild -or -not (Test-Path -LiteralPath $binary)) {
    Push-Location $workspace
    try {
        & cargo build --locked -p $package
        if ($LASTEXITCODE -ne 0) { throw 'Build failed' }
    } finally {
        Pop-Location
    }
}

switch ($Mode) {
    'Identity' {
        & $binary identities --directory $IdentityDirectory
    }
    'Host' {
        if (-not $Fixture -and $Window.Count -eq 0) {
            throw 'Select one or more -Window HWND values, or -Fixture in ANYREMOTE-LAB.'
        }
        $arguments = @('--listen', $Endpoint, '--identity', (Join-Path $IdentityDirectory 'server.json'))
        foreach ($handle in $Window) { $arguments += @('--window', [string]$handle) }
        if ($Fixture) { $arguments += '--fixture' }
        if ($Software) { $arguments += '--software' }
        & $binary @arguments
    }
    'Client' {
        $arguments = @('--connect', $Endpoint, '--identity', (Join-Path $IdentityDirectory 'client.json'))
        if ($Software) { $arguments += '--software' }
        if ($NoActivate) { $arguments += '--no-activate' }
        & $binary @arguments
    }
}
exit $LASTEXITCODE
