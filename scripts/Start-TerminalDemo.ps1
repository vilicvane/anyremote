[CmdletBinding()]
param(
    [string]$Distribution = 'Ubuntu',
    [switch]$Rebuild,
    [switch]$Validate,
    [switch]$NoWindow
)

$ErrorActionPreference = 'Stop'
$repoRoot = Split-Path $PSScriptRoot -Parent
$dataRoot = Join-Path $repoRoot 'artifacts/terminal-demo'
$clientExe = Join-Path $repoRoot 'target/debug/anyremote-terminal-demo.exe'
$tlsRoot = Join-Path $dataRoot 'tls'

function Invoke-WslChecked {
    & wsl.exe -d $Distribution --exec @args
    if ($LASTEXITCODE -ne 0) { throw "WSL command failed ($LASTEXITCODE): $($args[0])" }
}

Push-Location $repoRoot
try {
    $linuxRoot = (Invoke-WslChecked wslpath -a $repoRoot).Trim()
    $linuxHome = (Invoke-WslChecked printenv HOME).Trim()
    $linuxTarget = "$linuxHome/.cache/anyremote-terminal-target"
    $serverExe = "$linuxTarget/debug/anyremote-terminal-demo"
    Invoke-WslChecked tmux -V

    if ($Rebuild -or -not (Test-Path -LiteralPath $clientExe)) {
        & cargo build -p anyremote-terminal-demo --locked
        if ($LASTEXITCODE -ne 0) { throw 'Windows build failed' }
    }
    & wsl.exe -d $Distribution --exec test -x $serverExe
    if ($Rebuild -or $LASTEXITCODE -ne 0) {
        # --cd avoids shell interpolation of repository paths.
        $linuxCargo = (Invoke-WslChecked bash -lc 'command -v cargo').Trim()
        & wsl.exe -d $Distribution --cd $linuxRoot --exec env "CARGO_TARGET_DIR=$linuxTarget" $linuxCargo build -p anyremote-terminal-demo --locked
        if ($LASTEXITCODE -ne 0) { throw 'Linux build failed' }
    }

    New-Item -ItemType Directory -Path $dataRoot -Force | Out-Null
    if (-not (Test-Path -LiteralPath (Join-Path $tlsRoot 'client.json'))) {
        & $clientExe identity --directory $tlsRoot
        if ($LASTEXITCODE -ne 0) { throw 'TLS identity generation failed' }
    }
    $unit = 'anyremote-terminal-demo.service'
    & wsl.exe -d $Distribution --exec systemctl --user is-active --quiet $unit
    $running = $LASTEXITCODE -eq 0
    if ($running -and $Rebuild) {
        Invoke-WslChecked systemctl --user stop $unit
        $running = $false
    }
    if (-not $running) {
        Invoke-WslChecked systemd-run --user --unit=anyremote-terminal-demo --collect --property=Type=exec "--property=WorkingDirectory=$linuxHome" $serverExe serve --identity "$linuxRoot/artifacts/terminal-demo/tls/server.json" --tmux-config "$linuxRoot/demos/terminal/tmux.conf"
    }

    if ($Rebuild) {
        & wsl.exe -d $Distribution --exec tmux -L anyremote-terminal-demo has-session -t demo 2>$null
        if ($LASTEXITCODE -eq 0) {
            Invoke-WslChecked tmux -L anyremote-terminal-demo source-file "$linuxRoot/demos/terminal/tmux.conf"
        }
    }
    $clientIdentity = Join-Path $tlsRoot 'client.json'
    # This launcher targets a local WSL instance with mirrored networking.
    # Separate Linux hosts can use the binary's explicit --address/--listen options.
    if ($Validate) {
        & $clientExe probe --address 127.0.0.1:44330 --identity $clientIdentity --report (Join-Path $dataRoot 'acceptance.json')
        if ($LASTEXITCODE -ne 0) { throw 'QUIC/tmux acceptance failed' }
        & $clientExe console-probe --address 127.0.0.1:44330 --identity $clientIdentity --report (Join-Path $dataRoot 'console-acceptance.json')
        if ($LASTEXITCODE -ne 0) { throw 'Windows console acceptance failed' }
    }

    [ordered]@{ distribution = $Distribution; address = '127.0.0.1:44330'; socket = 'anyremote-terminal-demo'; session = 'demo'; client = $clientExe; identity = $clientIdentity; unit = $unit } |
        ConvertTo-Json | Set-Content -LiteralPath (Join-Path $dataRoot 'run.json') -Encoding utf8

    if (-not $NoWindow) {
        # Visible window is intentional: this is the user's acceptance client.
        $terminalArguments = @('-w', 'new', 'new-tab', '--title', '"AnyRemote - Linux tmux"', '--', "`"$clientExe`"", 'connect', '--address', '127.0.0.1:44330', '--identity', "`"$clientIdentity`"")
        Start-Process -FilePath wt.exe -ArgumentList $terminalArguments | Out-Null
    }
    Write-Host 'AnyRemote Terminal ready. Ctrl+] detaches; run this script again to reconnect.'
    Write-Host 'Local attachment: wsl.exe -d Ubuntu --exec tmux -L anyremote-terminal-demo attach -t demo'
}
finally { Pop-Location }
