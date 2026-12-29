#Requires -Version 7.0
[CmdletBinding(DefaultParameterSetName = 'Start')]
param(
    [Parameter(Mandatory, ParameterSetName = 'Start')][uint32]$TargetPid,
    [Parameter(Mandatory, ParameterSetName = 'Start')][uint64]$TargetWindow,
    [Parameter(Mandatory, ParameterSetName = 'Start')][string]$ExpectedExecutable,
    [Parameter(Mandatory, ParameterSetName = 'Reopen')][switch]$Reopen,
    [Parameter(Mandatory, ParameterSetName = 'Stop')][switch]$Stop,
    [string]$Record,
    [string]$SessionRecord,
    [string]$AppId = 'Appid: AnyRemote.Lab.Tabs.Source',
    [ValidateRange(1024, 65535)][int]$AppPort = 24946,
    [ValidateRange(1024, 65535)][int]$PreviewPort = 48765,
    [switch]$NoClient,
    [switch]$Frameless
)

# The existing research client owns APP media, input, resize and DPI. The
# auxiliary source owns only the native taskbar flyout and its input lease.
# This runner never starts/stops the shared remote session or the target APP.
$ErrorActionPreference = 'Stop'
$repo = (Resolve-Path "$PSScriptRoot/../..").Path
$out = Join-Path $repo 'artifacts/shell-preview-integrated-20261012'
$helpers = Join-Path $repo 'research/scripts'
$binaryDirectory = Join-Path $repo 'research/target/release'
$configuration = (Resolve-Path "$repo/artifacts/appsandbox-migration/lab-config.json").Path
if (-not $Record) { $Record = Join-Path $out 'demo.json' }
if (-not $SessionRecord) { $SessionRecord = Join-Path $repo 'artifacts/shell-preview-20261011/session.json' }
$Record = [IO.Path]::GetFullPath($Record)
$SessionRecord = [IO.Path]::GetFullPath($SessionRecord)
$previousConfiguration = $env:ANYREMOTE_LAB_CONFIG
$env:ANYREMOTE_LAB_CONFIG = $configuration
. "$helpers/LabEnvironment.ps1"
. "$helpers/LabClientLauncher.ps1"

function Save-Run($Run) {
    $json = $Run | ConvertTo-Json -Depth 20
    foreach ($path in @((Join-Path $Run.directory 'run.json'), $Record) | Select-Object -Unique) {
        [IO.File]::WriteAllText($path + '.pending', $json)
        [IO.File]::Move($path + '.pending', $path, $true)
    }
}

function Assert-Run($Run) {
    if ($Run.kind -cne 'anyremote-shell-preview-integrated' -or $Run.id -cnotmatch '^[0-9a-f]{32}$' -or
        $Run.directory -ine (Join-Path $out $Run.id) -or $Run.lab_config -ine $configuration -or
        $Run.session_id -ne 1 -or $Run.client_binary -ine (Join-Path $Run.directory 'anyremote-app-client.exe') -or
        $Run.preview_record -ine (Join-Path $Run.directory 'preview.json') -or
        $Run.app_host_record -ine (Join-Path $Run.directory 'app-host.json') -or
        $Run.network_record -ine (Join-Path $Run.directory 'network/network.json')) {
        throw 'Unexpected integrated demo record scope'
    }
}

function Assert-Session($Run) {
    $status = & "$PSScriptRoot/Session.ps1" -Status -Record $Run.session_record
    if (-not $status.observed.active -or $status.observed.session_id -ne 1) {
        throw 'The existing owned remote Session 1 is not active; restore it explicitly before this demo'
    }
    $Run.session_observed = $status.observed
    Save-Run $Run
}

function Start-Client($Run) {
    Assert-Run $Run
    if ($Run.client) {
        $existing = Get-Process -Id $Run.client.pid -ErrorAction SilentlyContinue
        if ($existing) {
            if ($existing.StartTime.ToUniversalTime().Ticks -ne $Run.client.start_ticks -or $existing.Path -ine $Run.client_binary) {
                throw 'Recorded Host client PID was reused; no process changed'
            }
            throw 'The integrated client is already open'
        }
    }
    if ((Get-FileHash -LiteralPath $Run.client_binary).Hash -cne $Run.client_sha256) {
        throw 'Recorded client binary changed; prepare a fresh run'
    }
    $network = Get-Content -LiteralPath $Run.network_record -Raw | ConvertFrom-Json
    $lab = Get-LabConfiguration
    $clientOut = Join-Path $Run.directory ('client-' + [Guid]::NewGuid().ToString('N'))
    $arguments = @(
        '--connect', $network.connect, '--server-cert', $network.certificate,
        '--token-file', $lab.token_file, '--out', $clientOut,
        '--window-title', 'AnyRemote - Tabs + native preview',
        '--shell-preview-record', $Run.preview_record,
        '--video-qp', '18', '--video-bitrate', '24000000', '--max-fps', '60',
        '--no-passkey'
    )
    if ($Run.frameless) { $arguments += '--frameless' }
    # CreateProcess with CREATE_NO_WINDOW and SW_SHOWNOACTIVATE. No Host input
    # injection, activation, separate preview main window or session watcher.
    $process = Get-Process -Id ([LabClientLauncher]::Start($Run.client_binary, $arguments, $Run.directory))
    $Run.client = @{ pid = $process.Id; start_ticks = $process.StartTime.ToUniversalTime().Ticks; out = $clientOut }
    $Run.clients += @($Run.client)
    $Run.state = 'client-started'
    Save-Run $Run
    $process.Dispose()
}

function Stop-Run($Run) {
    Assert-Run $Run
    if ($Run.client) {
        $client = Get-Process -Id $Run.client.pid -ErrorAction SilentlyContinue
        if ($client) {
            if ($client.StartTime.ToUniversalTime().Ticks -ne $Run.client.start_ticks -or $client.Path -ine $Run.client_binary) {
                throw 'Recorded client PID was reused; nothing stopped'
            }
            $null = $client.CloseMainWindow()
            if (-not $client.WaitForExit(10000)) {
                throw 'Client did not finish input cleanup; retain both source processes and retry Stop'
            }
            $client.Dispose()
        }
    }
    if (Test-Path -LiteralPath $Run.preview_record) {
        $null = & "$PSScriptRoot/Start-Demo.ps1" -Stop -Record $Run.preview_record
    }
    if (-not $Run.app_host -and (Test-Path -LiteralPath $Run.app_host_record)) {
        $prepared = Get-Content -LiteralPath $Run.app_host_record -Raw | ConvertFrom-Json
        if ($prepared.pid -and $prepared.start_ticks) {
            $Run.app_host = $prepared
        } else {
            if ($prepared.exe -cnotmatch '^C:\\AnyRemoteLab\\scripts\\selected-host-[0-9a-f]{32}\.exe$' -or
                $prepared.receipt -cne ($prepared.exe -replace '\.exe$', '.started.json')) {
                throw 'Unexpected unfinished APP host launch scope'
            }
            $reply = & "$helpers/Invoke-LabVmRequest.ps1" -Action guestInvoke -Arguments @{script = "Get-Content -LiteralPath '$($prepared.receipt)' -Raw"}
            $Run.app_host = $reply.output | ConvertFrom-Json
            if ($Run.app_host.exe -cne $prepared.exe) { throw 'APP host receipt identity differs' }
        }
        Save-Run $Run
    }
    if ($Run.app_host) {
        $encoded = [Convert]::ToBase64String([Text.Encoding]::UTF8.GetBytes(($Run.app_host | ConvertTo-Json -Compress -Depth 12)))
        $cleanup = @'
$ErrorActionPreference='Stop'
if($env:COMPUTERNAME-cne'ANYREMOTE-LAB'-or(Get-Process -Id $PID).SessionId-ne1){throw 'Dedicated remote Session 1 only'}
$record=[Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('__HOST__'))|ConvertFrom-Json
if($record.exe-cnotmatch '^C:\\AnyRemoteLab\\scripts\\selected-host-[0-9a-f]{32}\.exe$'-or-not$record.start_ticks){throw 'Unexpected APP host identity'}
$p=Get-Process -Id $record.pid -ErrorAction SilentlyContinue
if(-not$p){return @{stopped=$true;already_exited=$true}}
if($p.Path-cne$record.exe-or$p.StartTime.ToUniversalTime().Ticks-ne$record.start_ticks-or$p.SessionId-ne1){throw 'APP host PID was reused'}
$path=Join-Path $record.out 'host.jsonl'
$watcher=[IO.FileSystemWatcher]::new($record.out,'host.jsonl');$watcher.EnableRaisingEvents=$true
try {
 $deadline=[DateTime]::UtcNow.AddSeconds(20)
 while($true){
  $rows=@(Get-Content -LiteralPath $path|ForEach-Object{try{$_|ConvertFrom-Json}catch{}})
  $connected=-1;$complete=-1;$disconnected=-1;$pending=-1
  for($i=0;$i-lt$rows.Count;$i++){
   if($rows[$i].event-eq'connected'){$connected=$i}
   if($rows[$i].event-eq'connection_cleanup'-and$rows[$i].details.stage-eq'complete'){$complete=$i}
   if($rows[$i].event-eq'disconnected'){$disconnected=$i}
   if($rows[$i].event-eq'input_cleanup_pending'){$pending=$i}
  }
  if($connected-lt0-or($complete-gt$connected-and$disconnected-gt$complete-and$pending-lt$connected)){break}
  $left=[int]($deadline-[DateTime]::UtcNow).TotalMilliseconds
  if($left-le0){throw 'APP connection cleanup is not confirmed; retain the exact host process'}
  $null=$watcher.WaitForChanged([IO.WatcherChangeTypes]::All,$left)
 }
 # The research server has no stop event. Stop only after its most recent
 # connection has completed input and capture cleanup; never stop the APP.
 if($p.Path-cne$record.exe-or$p.StartTime.ToUniversalTime().Ticks-ne$record.start_ticks){throw 'APP host identity changed'}
 Stop-Process -Id $p.Id
 if(-not$p.WaitForExit(10000)){throw 'APP host did not exit'}
 @{stopped=$true;connected_index=$connected;cleanup_index=$complete;disconnected_index=$disconnected}
}finally{$watcher.Dispose();$p.Dispose()}
'@
        $Run.app_cleanup = & "$helpers/Invoke-LabInteractiveTask.ps1" -SessionId 1 -Script $cleanup.Replace('__HOST__', $encoded) -TimeoutSeconds 60
        Save-Run $Run
    }
    if (Test-Path -LiteralPath $Run.network_record) {
        $network = Get-Content -LiteralPath $Run.network_record -Raw | ConvertFrom-Json
        if ($network.firewall_rule -cnotmatch '^AnyRemote-QUIC-Lab-[0-9a-f]{32}$' -or
            $network.guest_key -cnotmatch '^C:\\ProgramData\\AnyRemoteLabQuic\\[0-9a-f]{32}\\private-key.der$') {
            throw 'Unexpected network cleanup scope'
        }
        $script = "if(`$env:COMPUTERNAME-cne'ANYREMOTE-LAB'){throw 'Dedicated VM only'}; Remove-NetFirewallRule -Name '$($network.firewall_rule)' -ErrorAction SilentlyContinue; Remove-Item -LiteralPath '$($network.guest_key)' -ErrorAction SilentlyContinue; @{network_removed=`$true}|ConvertTo-Json -Compress"
        $null = & "$helpers/Invoke-LabVmRequest.ps1" -Action guestInvoke -Arguments @{script = $script}
    }
    $Run.state = 'stopped'
    $Run.client = $null
    Save-Run $Run
}

try {
    $null = New-Item -ItemType Directory -Force $out, (Split-Path $Record)
    if ($Reopen -or $Stop) {
        $run = Get-Content -LiteralPath $Record -Raw | ConvertFrom-Json -AsHashtable
        Assert-Run $run
        if ($Stop) {
            Stop-Run $run
        } else {
            if ($run.state -eq 'stopped') { throw 'Stopped runs cannot be reopened; start a fresh run' }
            Assert-Session $run
            $preview = Get-Content -LiteralPath $run.preview_record -Raw | ConvertFrom-Json
            if ($preview.state -eq 'stopped' -or -not $preview.external_app -or -not $run.app_host) { throw 'Both recorded sources must still be active' }
            $identities = @(
                @{pid=$run.app_host.pid;start_ticks=$run.app_host.start_ticks;exe=$run.app_host.exe},
                @{pid=$preview.source.pid;start_ticks=$preview.source.start_ticks;exe=$preview.guest_exe},
                @{pid=$run.target_before.pid;start_ticks=$run.target_before.start_ticks;exe=$run.target_before.exe}
            )
            $encoded = [Convert]::ToBase64String([Text.Encoding]::UTF8.GetBytes(($identities | ConvertTo-Json -Compress)))
            $check = @'
if($env:COMPUTERNAME-cne'ANYREMOTE-LAB'){throw 'Dedicated VM only'}
$items=[Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('__IDENTITIES__'))|ConvertFrom-Json
foreach($item in $items){
 $p=Get-Process -Id $item.pid -ErrorAction Stop
 if($p.Path-cne$item.exe-or$p.StartTime.ToUniversalTime().Ticks-ne$item.start_ticks-or$p.SessionId-ne1){throw 'Recorded process is no longer this run; start fresh'}
}
@{identities_valid=$true}|ConvertTo-Json -Compress
'@
            $null = & "$helpers/Invoke-LabVmRequest.ps1" -Action guestInvoke -Arguments @{script=$check.Replace('__IDENTITIES__', $encoded)}
            Start-Client $run
        }
        [pscustomobject]@{record = $Record; state = $run.state; client = $run.client}
        return
    }
    if ($AppPort -eq $PreviewPort) { throw 'APP and preview require different UDP ports' }
    if (Test-Path -LiteralPath $Record) {
        $previous = Get-Content -LiteralPath $Record -Raw | ConvertFrom-Json -AsHashtable
        Assert-Run $previous
        if ($previous.state -ne 'stopped') { throw 'A previous recorded run is still owned; explicitly Stop it first' }
    }
    foreach ($leaf in @('anyremote-app-host.exe', 'anyremote-app-client.exe', 'anyremote_window_agent.dll', 'examples/quic_identity.exe')) {
        if (-not (Test-Path -LiteralPath (Join-Path $binaryDirectory $leaf))) { throw "Build the current research release first: $leaf" }
    }
    $id = [Guid]::NewGuid().ToString('N')
    $directory = (New-Item -ItemType Directory -Path (Join-Path $out $id)).FullName
    $run = @{
        kind = 'anyremote-shell-preview-integrated'; id = $id; directory = $directory; state = 'prepared'
        lab_config = $configuration; session_record = $SessionRecord; session_id = 1
        client_binary = (Join-Path $directory 'anyremote-app-client.exe'); client_sha256 = $null
        target_pid = $TargetPid; target_window = $TargetWindow; expected_executable = $ExpectedExecutable
        app_id = $AppId; app_host = $null; client = $null; clients = @(); frameless = [bool]$Frameless
        app_host_record = (Join-Path $directory 'app-host.json')
        network_record = (Join-Path $directory 'network/network.json'); preview_record = (Join-Path $directory 'preview.json')
    }
    Save-Run $run
    Assert-Session $run
    $encodedExe = [Convert]::ToBase64String([Text.Encoding]::UTF8.GetBytes($ExpectedExecutable))
    $identity = @'
$ErrorActionPreference='Stop'
if($env:COMPUTERNAME-cne'ANYREMOTE-LAB'-or(Get-Process -Id $PID).SessionId-ne1){throw 'Dedicated remote Session 1 only'}
. C:\AnyRemoteLab\scripts\thirdparty-window-diagnostics-v1.ps1
$p=Get-Process -Id __PID__
$expected=[Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('__EXE__'))
$window=[LabWindows]::Read(__HWND__)
if($p.Path-cne$expected-or$p.SessionId-ne1-or$window.Pid-ne$p.Id-or-not$window.Visible){throw 'Bound APP identity differs'}
@{pid=$p.Id;start_ticks=$p.StartTime.ToUniversalTime().Ticks;exe=$p.Path;window=$window}
'@
    $identity = $identity.Replace('__PID__', [string]$TargetPid).Replace('__HWND__', [string]$TargetWindow).Replace('__EXE__', $encodedExe)
    $run.target_before = & "$helpers/Invoke-LabInteractiveTask.ps1" -SessionId 1 -Script $identity -TimeoutSeconds 60
    Save-Run $run
    $null = & "$helpers/Initialize-LabQuic.ps1" -Out (Join-Path $directory 'network') -BinaryDirectory $binaryDirectory -Port $AppPort
    $network = Get-Content -LiteralPath $run.network_record -Raw | ConvertFrom-Json
    $run.app_host = & "$helpers/Start-LabSelectedAppHost.ps1" -SessionId 1 -TargetPid $TargetPid -TargetWindow $TargetWindow -ExpectedExecutable $ExpectedExecutable -Binary (Join-Path $binaryDirectory 'anyremote-app-host.exe') -RemoteDisplay -NetworkRecord $run.network_record -Record $run.app_host_record
    $run.state = 'app-host-started'
    Save-Run $run
    # Restrict the already Host-IP-scoped rule to this exact server executable.
    $program = $run.app_host.exe.Replace("'", "''")
    $null = & "$helpers/Invoke-LabVmRequest.ps1" -Action guestInvoke -Arguments @{script = "Set-NetFirewallRule -Name '$($network.firewall_rule)' -Program '$program'"}
    $guestAddress = ([Net.IPEndPoint]::Parse($network.connect)).Address.ToString()
    $null = & "$PSScriptRoot/Start-Demo.ps1" -TargetPid $TargetPid -TargetWindow $TargetWindow -SessionId 1 -AppId $AppId -GuestAddress $guestAddress -Port $PreviewPort -ExternalApp -RemoteDisplay -UiAccess -NoClient -Record $run.preview_record
    $run.state = 'sources-started'
    Copy-Item -LiteralPath (Join-Path $binaryDirectory 'anyremote-app-client.exe') -Destination $run.client_binary
    $run.client_sha256 = (Get-FileHash -LiteralPath $run.client_binary).Hash
    Save-Run $run
    if (-not $NoClient) { Start-Client $run }
    [pscustomobject]@{record = $Record; run_record = (Join-Path $directory 'run.json'); state = $run.state; client = $run.client; app_host = $run.app_host.pid}
} catch {
    if ($run) {
        $run.error = $_.Exception.Message
        Save-Run $run
    }
    throw "Integrated demo did not complete: $($_.Exception.Message). Retain $Record and use -Stop to clean up this recorded run; the shared APP and session are not stopped."
} finally {
    $env:ANYREMOTE_LAB_CONFIG = $previousConfiguration
}
