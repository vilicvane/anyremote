[CmdletBinding()]
param(
    [ValidateSet('Identity', 'Host', 'Client')]
    [string]$Mode = 'Client',
    [string]$Endpoint = '127.0.0.1:47990',
    [string]$IdentityDirectory,
    [UInt64[]]$Window = @(),
    [UInt64[]]$AppWindow = @(),
    [string]$Launchers,
    [switch]$Fixture,
    [switch]$Desktop,
    [switch]$AllowAppSearch,
    [switch]$AllowLaunchByPath,
    [switch]$AllowAppAudio,
    [switch]$AllowClipboardExchange,
    [ValidateNotNullOrEmpty()][string]$VirtualMicrophoneEndpoint,
    [switch]$Software,
    [switch]$NoActivate,
    [switch]$Stdio,
    [UInt64]$Attach,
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
        if (-not ($Fixture -or $Desktop -or $Launchers -or $AllowAppSearch -or $AllowLaunchByPath -or $Window.Count -or $AppWindow.Count)) {
            throw 'Select a window, launcher, desktop, application grant or fixture for the remote session.'
        }
        $arguments = @('--listen', $Endpoint, '--identity', (Join-Path $IdentityDirectory 'server.json'))
        foreach ($handle in $Window) { $arguments += @('--window', [string]$handle) }
        foreach ($handle in $AppWindow) { $arguments += @('--app-window', [string]$handle) }
        if ($Launchers) { $arguments += @('--launchers', [IO.Path]::GetFullPath($Launchers)) }
        if ($Fixture) { $arguments += '--fixture' }
        if ($Desktop) { $arguments += '--desktop' }
        if ($AllowAppSearch) { $arguments += '--allow-app-search' }
        if ($AllowLaunchByPath) { $arguments += '--allow-launch-by-path' }
        if ($AllowAppAudio) { $arguments += '--allow-app-audio' }
        if ($AllowClipboardExchange) { $arguments += '--allow-clipboard-exchange' }
        if ($VirtualMicrophoneEndpoint) { $arguments += @('--virtual-microphone-endpoint', $VirtualMicrophoneEndpoint) }
        if ($Software) { $arguments += '--software' }
        & $binary @arguments
    }
    'Client' {
        $arguments = @('--connect', $Endpoint, '--identity', (Join-Path $IdentityDirectory 'client.json'))
        if ($Software) { $arguments += '--software' }
        if ($NoActivate) { $arguments += '--no-activate' }
        if ($Attach) { $arguments += @('--attach', [string]$Attach) }
        if ($Stdio) {
            $arguments += '--stdio'
            & $binary @arguments
        } else {
            $logDirectory = Join-Path $workspace ('artifacts/debug-client-' + [DateTime]::Now.ToString('yyyyMMdd-HHmmss-ffff'))
            $null = New-Item -ItemType Directory -Path $logDirectory
            $quotedArguments = $arguments | ForEach-Object { '"' + $_ + '"' }
            $process = Start-Process -FilePath $binary -ArgumentList $quotedArguments -WindowStyle Hidden -PassThru `
                -RedirectStandardOutput (Join-Path $logDirectory 'client.jsonl') `
                -RedirectStandardError (Join-Path $logDirectory 'errors.log')
            [pscustomobject]@{ ProcessId = $process.Id; LogDirectory = $logDirectory }
            exit 0
        }
    }
}
exit $LASTEXITCODE
