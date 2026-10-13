[CmdletBinding()]
param(
    [string]$Distribution = 'Ubuntu',
    [switch]$Rebuild,
    [switch]$Validate,
    [switch]$EnableByobu,
    [switch]$NoWindow,
    [Nullable[uint32]]$Pane = $null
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

    if ($Rebuild) {
        # Disconnect the old client before replacing its Windows executable.
        & wsl.exe -d $Distribution --exec systemctl --user is-active --quiet anyremote-terminal-demo.service
        if ($LASTEXITCODE -eq 0) { Invoke-WslChecked systemctl --user stop anyremote-terminal-demo.service }
    }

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
    if ($EnableByobu) {
        # Create only if absent, so opting in does not need a network client to
        # have connected first and never replaces an existing shell.
        & wsl.exe -d $Distribution --exec tmux -L anyremote-terminal-demo has-session -t demo 2>$null
        if ($LASTEXITCODE -ne 0) {
            Invoke-WslChecked tmux -L anyremote-terminal-demo -f "$linuxRoot/demos/terminal/tmux.conf" new-session -d -s demo
        }
        Invoke-WslChecked bash "$linuxRoot/scripts/Configure-TerminalByobu.sh" enable anyremote-terminal-demo demo
    }
    $clientIdentity = Join-Path $tlsRoot 'client.json'
    # This launcher targets a local WSL instance with mirrored networking.
    # Separate Linux hosts can use the binary's explicit --address/--listen options.
    if ($Validate) {
        # Validation has its own server, socket and shells. It never types into
        # the user's demo pane or terminates a program that they left running.
        & wsl.exe -d $Distribution --exec systemctl --user stop anyremote-terminal-validation.service 2>$null
        & wsl.exe -d $Distribution --exec tmux -L anyremote-terminal-validation kill-server 2>$null
        try {
            Invoke-WslChecked systemd-run --user --unit=anyremote-terminal-validation --collect --property=Type=exec "--property=WorkingDirectory=$linuxHome" $serverExe serve --listen 127.0.0.1:44331 --identity "$linuxRoot/artifacts/terminal-demo/tls/server.json" --socket anyremote-terminal-validation --session validation --tmux-config "$linuxRoot/demos/terminal/tmux.conf"
            Invoke-WslChecked tmux -L anyremote-terminal-validation -f "$linuxRoot/demos/terminal/tmux.conf" new-session -d -s validation
            $secondPane = (Invoke-WslChecked tmux -L anyremote-terminal-validation new-window -d -P -F '#{pane_id}' -t validation -n other).Trim().TrimStart('%')
            & $clientExe probe --address 127.0.0.1:44331 --identity $clientIdentity --report (Join-Path $dataRoot 'acceptance.json') --second-pane $secondPane
            if ($LASTEXITCODE -ne 0) { throw 'QUIC/tmux acceptance failed' }
            & $clientExe console-probe --address 127.0.0.1:44331 --identity $clientIdentity --report (Join-Path $dataRoot 'console-acceptance.json')
            if ($LASTEXITCODE -ne 0) { throw 'Windows console acceptance failed' }
        }
        finally {
            & wsl.exe -d $Distribution --exec systemctl --user stop anyremote-terminal-validation.service
            & wsl.exe -d $Distribution --exec tmux -L anyremote-terminal-validation kill-server 2>$null
        }
    }

    [ordered]@{ distribution = $Distribution; address = '127.0.0.1:44330'; socket = 'anyremote-terminal-demo'; session = 'demo'; client = $clientExe; identity = $clientIdentity; unit = $unit } |
        ConvertTo-Json | Set-Content -LiteralPath (Join-Path $dataRoot 'run.json') -Encoding utf8

    if (-not $NoWindow) {
        # Visible window is intentional: this is the user's acceptance client.
        $terminalArguments = @('-w', 'new', 'new-tab', '--title', '"AnyRemote - Linux tmux"', '--', "`"$clientExe`"", 'connect', '--address', '127.0.0.1:44330', '--identity', "`"$clientIdentity`"")
        if ($null -ne $Pane) { $terminalArguments += @('--pane', "$Pane") }
        Start-Process -FilePath wt.exe -ArgumentList $terminalArguments | Out-Null
    }
    Write-Host 'AnyRemote Terminal ready. Ctrl+] detaches; run this script again to reconnect.'
    Write-Host 'Local attachment: wsl.exe -d Ubuntu --exec tmux -L anyremote-terminal-demo attach -t demo'
}
finally { Pop-Location }
