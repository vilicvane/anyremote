#Requires -Version 7.0
[CmdletBinding(DefaultParameterSetName = 'Start')]
param(
    [Parameter(Mandatory, ParameterSetName = 'Start')][switch]$Start,
    [Parameter(Mandatory, ParameterSetName = 'Stop')][switch]$Stop,
    [string]$Record
)

$ErrorActionPreference = 'Stop'
$repo = (Resolve-Path "$PSScriptRoot/../..").Path
$out = Join-Path $repo 'artifacts/shell-preview-20261011'
if (-not $Record) { $Record = Join-Path $out 'session.json' }
$Record = [IO.Path]::GetFullPath($Record)
$helpers = Join-Path $repo 'research/scripts'
$request = Join-Path $helpers 'Invoke-LabVmRequest.ps1'
$interactive = Join-Path $helpers 'Invoke-LabInteractiveTask.ps1'
$launches = Join-Path $repo 'research/artifacts/session-demo-v11'
$exchange = Join-Path $repo 'research/artifacts/lab-vm/exchange/files'
$configuration = (Resolve-Path "$repo/artifacts/appsandbox-migration/lab-config.json").Path
$previousConfiguration = $env:ANYREMOTE_LAB_CONFIG
$env:ANYREMOTE_LAB_CONFIG = $configuration
$null = New-Item -ItemType Directory -Force $out, $exchange, (Split-Path $Record)
$lock = $null

function Save-Run($Run) {
    $json = $Run | ConvertTo-Json -Depth 12
    foreach ($path in @((Join-Path $Run.directory 'session.json'), $Record)) {
        [IO.File]::WriteAllText($path + '.pending', $json)
        [IO.File]::Move($path + '.pending', $path, $true)
    }
}

function Assert-Run($Run) {
    if ($Run.kind -cne 'anyremote-shell-preview-session' -or $Run.id -cnotmatch '^[0-9a-f]{32}$' -or
        $Run.directory -ine (Join-Path $out ('session-' + $Run.id)) -or
        $Run.guest_directory -cne ('C:\AnyRemoteLab\shell-preview-session\' + $Run.id) -or
        $Run.lab_config -ine $configuration) { throw 'Unexpected session record scope' }
    if ($Run.session_run -and $Run.session_run -cnotmatch '^connection-v10-demo-[a-z0-9-]+$') {
        throw 'Unexpected provider run identity'
    }
}

function Find-LaunchedRun($Run) {
    if (-not $Run.session_attempted -or $Run.session_run) { return }
    $created = @(Get-ChildItem -LiteralPath $launches -Directory -ErrorAction SilentlyContinue |
        Where-Object { $_.Name -like 'connection-v10-demo-*' -and $_.Name -notin $Run.prior_runs })
    if ($created.Count -gt 1) { throw 'Multiple new session runs; retain the anchor and inspect the record' }
    if ($created.Count -eq 1) {
        $launch = Join-Path $created[0].FullName 'launch.json'
        if (Test-Path -LiteralPath $launch) {
            $value = Get-Content -LiteralPath $launch -Raw | ConvertFrom-Json
            if ($value.run -cne $created[0].Name -or $value.lab_config -ine $configuration) {
                throw 'Provider launch does not match this experiment'
            }
            $Run.session_run = $value.run
            Save-Run $Run
        }
    }
}

function Stop-Run($Run) {
    Assert-Run $Run
    if ($Run.state -eq 'stopped') { return }
    Find-LaunchedRun $Run
    if ($Run.session_run) {
        # The existing wrapper restores the session before this script closes its
        # anchor. A failed/unknown restoration deliberately leaves it available.
        $restored = & "$helpers/Stop-LabSessionClient.ps1" -RunName $Run.session_run | ConvertFrom-Json
        $Run.restoration = $restored
        Save-Run $Run
        # `success` describes the probe invocation. The wrapper records some
        # restoration checks as booleans without adding a cleanup error.
        if ($restored.run -cne $Run.session_run -or $restored.success -ne $true -or
            @($restored.cleanup_errors).Count -ne 0 -or $restored.dll_restored -ne $true -or
            $restored.app_restoration.verified -ne $true -or $restored.global_deny -ne 1 -or
            $restored.rdp_listener_enabled -ne 1) {
            throw 'Provider restoration was not confirmed; anchor and fixture backup retained'
        }
    }
    $cleanup = @'
$ErrorActionPreference='Stop'
if($env:COMPUTERNAME-cne'ANYREMOTE-LAB'){throw 'Dedicated VM only'}
$dir='__DIRECTORY__';$fixture='C:\AnyRemoteLab\session-demo-v11\fixture.json'
$baselinePath=Join-Path $dir 'baseline.json'
if(-not(Test-Path -LiteralPath $baselinePath)){return @{cleaned=$true;prepared=$false}|ConvertTo-Json -Compress}
Add-Type 'using System.Runtime.InteropServices; public static class SessionConsole { [DllImport("kernel32.dll")] public static extern uint WTSGetActiveConsoleSessionId(); }'
if([SessionConsole]::WTSGetActiveConsoleSessionId()-ne1){throw 'Session 1 is not back on console; retain the anchor'}
$baseline=Get-Content -LiteralPath $baselinePath -Raw|ConvertFrom-Json
$receiptPath=Join-Path $dir 'anchor-process.json'
if(Test-Path -LiteralPath $receiptPath){
 $receipt=Get-Content -LiteralPath $receiptPath -Raw|ConvertFrom-Json
 $exe=Join-Path $dir 'anyremote-text-fixture.exe'
 if($receipt.exe-cne$exe){throw 'Anchor receipt path differs'}
 $p=Get-Process -Id $receipt.pid -ErrorAction SilentlyContinue
 if($p){
  if($p.StartTime.ToUniversalTime().Ticks-ne$receipt.start_ticks-or$p.Path-ine$exe-or$p.SessionId-ne1){throw 'Anchor PID identity changed; no process stopped'}
  $null=$p.CloseMainWindow()
  if(-not$p.WaitForExit(5000)){$p.Kill();if(-not$p.WaitForExit(5000)){throw 'Anchor did not exit'}}
  $p.Dispose()
 }
}
$publication=Join-Path $dir 'publication.json'
if(Test-Path -LiteralPath $publication){
 $published=Get-Content -LiteralPath $publication -Raw|ConvertFrom-Json
 $current=if(Test-Path -LiteralPath $fixture){(Get-FileHash -LiteralPath $fixture).Hash}else{''}
 if($current-ne$published.sha256-and$current-ne$baseline.sha256){throw 'Shared fixture record changed independently; backup retained'}
 if($baseline.existed){
  $backup=Join-Path $dir 'fixture-original.bin'
  if((Get-FileHash -LiteralPath $backup).Hash-ne$baseline.sha256){throw 'Fixture backup hash differs'}
  [IO.File]::WriteAllBytes($fixture,[IO.File]::ReadAllBytes($backup))
  if((Get-FileHash -LiteralPath $fixture).Hash-ne$baseline.sha256){throw 'Fixture restoration differs'}
 }elseif(Test-Path -LiteralPath $fixture){Remove-Item -LiteralPath $fixture}
}
@{cleaned=$true;anchor_closed=$true;fixture_restored=$true}|ConvertTo-Json -Compress
'@
    $reply = & $request -Action guestInvoke -Arguments @{ script = $cleanup.Replace('__DIRECTORY__', $Run.guest_directory) }
    $Run.cleanup = $reply.output | ConvertFrom-Json -AsHashtable
    $Run.state = 'stopped'
    Save-Run $Run
}

try {
    # Only this experiment's session controller uses this lock. Never run two
    # SessionOnly wrappers concurrently in the same lab session.
    $lock = [IO.File]::Open((Join-Path $out 'session.lock'), 'OpenOrCreate', 'ReadWrite', 'None')
    if ($Stop) {
        $run = Get-Content -LiteralPath $Record -Raw | ConvertFrom-Json -AsHashtable
        Stop-Run $run
        [pscustomobject]@{ record = $Record; state = $run.state }
        return
    }
    if (Test-Path -LiteralPath $Record) {
        $old = Get-Content -LiteralPath $Record -Raw | ConvertFrom-Json -AsHashtable
        Assert-Run $old
        if ($old.state -ne 'stopped') { throw 'Existing session needs -Stop before a new -Start' }
    }
    $provider = (Resolve-Path "$repo/research/target/appsandbox-provider/release/anyremote_rds_provider.dll").Path
    $providerHash = (Get-FileHash -LiteralPath $provider).Hash
    if ($providerHash -cne '00F4197196F2DA4AD9D9D049AE5EBDB936563908A5DD053E793710CF2D0E6F76') {
        throw 'Provider differs from the verified deployment component'
    }
    $anchor = (Resolve-Path "$repo/research/target/release/anyremote-text-fixture.exe").Path
    $id = [Guid]::NewGuid().ToString('N')
    $run = @{
        kind = 'anyremote-shell-preview-session'; id = $id; state = 'preparing'
        directory = (Join-Path $out ('session-' + $id)); guest_directory = "C:\AnyRemoteLab\shell-preview-session\$id"
        lab_config = $configuration; provider_sha256 = $providerHash; anchor_sha256 = (Get-FileHash $anchor).Hash
        session_attempted = $false; session_run = $null; prior_runs = @()
    }
    $null = New-Item -ItemType Directory $run.directory
    Save-Run $run
    try {
        $prepare = @'
$ErrorActionPreference='Stop'
if($env:COMPUTERNAME-cne'ANYREMOTE-LAB'){throw 'Dedicated VM only'}
Add-Type 'using System.Runtime.InteropServices; public static class SessionConsole { [DllImport("kernel32.dll")] public static extern uint WTSGetActiveConsoleSessionId(); }'
if([SessionConsole]::WTSGetActiveConsoleSessionId()-ne1){throw 'Expected console Session 1'}
$runners=@(Get-CimInstance Win32_Process|Where-Object{$_.Name-eq'pwsh.exe'-and$_.CommandLine-match'-RunName connection-v10-'})
if($runners.Count){throw 'Another provider session runner is active'}
$dir='__DIRECTORY__';$fixture='C:\AnyRemoteLab\session-demo-v11\fixture.json'
if(Test-Path -LiteralPath $dir){throw 'Use a fresh guest directory'}
$null=New-Item -ItemType Directory $dir
$acl=Get-Acl $dir;$sid=(Get-LocalUser AnyRemoteLab).SID
$acl.AddAccessRule([Security.AccessControl.FileSystemAccessRule]::new($sid,'Modify','ContainerInherit,ObjectInherit','None','Allow'));Set-Acl $dir $acl
$baseline=@{existed=(Test-Path -LiteralPath $fixture);sha256=''}
if($baseline.existed){
 [IO.File]::WriteAllBytes((Join-Path $dir 'fixture-original.bin'),[IO.File]::ReadAllBytes($fixture))
 $baseline.sha256=(Get-FileHash (Join-Path $dir 'fixture-original.bin')).Hash
}
$baseline|ConvertTo-Json|Set-Content (Join-Path $dir 'baseline.json')
$baseline|ConvertTo-Json -Compress
'@
        $prepared = & $request -Action guestInvoke -Arguments @{ script = $prepare.Replace('__DIRECTORY__', $run.guest_directory) }
        $run.baseline = $prepared.output | ConvertFrom-Json -AsHashtable
        Save-Run $run
        if ($run.baseline.existed) {
            $backupLeaf = "session-fixture-backup-$id.bin"
            $null = & $request -Action copyFromGuest -Arguments @{ hostFile = $backupLeaf; guestPath = ($run.guest_directory + '\fixture-original.bin') }
            Move-Item -LiteralPath (Join-Path $exchange $backupLeaf) -Destination (Join-Path $run.directory 'fixture-original.bin')
        }
        $leaf = "session-anchor-$id.exe"
        Copy-Item -LiteralPath $anchor -Destination (Join-Path $exchange $leaf)
        $null = & $request -Action copyToGuest -Arguments @{ hostFile = $leaf; guestPath = ($run.guest_directory + '\anyremote-text-fixture.exe') }
        $launchAnchor = @'
$ErrorActionPreference='Stop'
if($env:COMPUTERNAME-cne'ANYREMOTE-LAB'-or[Diagnostics.Process]::GetCurrentProcess().SessionId-ne1){throw 'Ordinary Session 1 task required'}
$dir='__DIRECTORY__';$exe=Join-Path $dir 'anyremote-text-fixture.exe';$state=Join-Path $dir 'anchor-state.json'
if((Get-FileHash $exe).Hash-cne'__HASH__'){throw 'Anchor binary hash differs'}
$watcher=[IO.FileSystemWatcher]::new($dir,'anchor-state.json');$watcher.EnableRaisingEvents=$true
try{
 $p=Start-Process $exe -ArgumentList @('--state-file',('"'+$state+'"')) -WindowStyle Hidden -PassThru
 $receipt=@{pid=$p.Id;start_ticks=$p.StartTime.ToUniversalTime().Ticks;exe=$exe;session_id=$p.SessionId}
 $receipt|ConvertTo-Json|Set-Content (Join-Path $dir 'anchor-process.json')
 $deadline=[DateTime]::UtcNow.AddSeconds(15)
 while($true){
  if(Test-Path -LiteralPath $state){$value=Get-Content -LiteralPath $state -Raw|ConvertFrom-Json;if($value.running-and$value.pid-eq$p.Id-and$value.main_hwnd){break}}
  $left=[int]($deadline-[DateTime]::UtcNow).TotalMilliseconds;if($left-le0-or$p.HasExited){throw 'Anchor startup failed; receipt retained'}
  $null=$watcher.WaitForChanged([IO.WatcherChangeTypes]::All,$left)
 }
 $receipt
}finally{$watcher.Dispose()}
'@
        $run.anchor = & $interactive -SessionId 1 -TimeoutSeconds 35 -Script $launchAnchor.Replace('__DIRECTORY__', $run.guest_directory).Replace('__HASH__', $run.anchor_sha256)
        Save-Run $run
        $publish = @'
$ErrorActionPreference='Stop'
if($env:COMPUTERNAME-cne'ANYREMOTE-LAB'){throw 'Dedicated VM only'}
$dir='__DIRECTORY__';$state=Join-Path $dir 'anchor-state.json';$fixture='C:\AnyRemoteLab\session-demo-v11\fixture.json'
$baseline=Get-Content (Join-Path $dir 'baseline.json') -Raw|ConvertFrom-Json
$current=if(Test-Path -LiteralPath $fixture){(Get-FileHash -LiteralPath $fixture).Hash}else{''}
if($current-ne$baseline.sha256){throw 'Original fixture record changed during preparation'}
$receipt=Get-Content (Join-Path $dir 'anchor-process.json') -Raw|ConvertFrom-Json
$p=Get-Process -Id $receipt.pid
if($p.Path-ine$receipt.exe-or$p.StartTime.ToUniversalTime().Ticks-ne$receipt.start_ticks-or$p.SessionId-ne1){throw 'Anchor identity changed'}
$bytes=[IO.File]::ReadAllBytes($state);$parsed=[Text.Encoding]::UTF8.GetString($bytes)|ConvertFrom-Json
if(-not$parsed.running-or$parsed.pid-ne$p.Id){throw 'Anchor state is not ready'}
$hasher=[Security.Cryptography.SHA256]::Create()
try{$published=@{sha256=[BitConverter]::ToString($hasher.ComputeHash($bytes)).Replace('-','')}}finally{$hasher.Dispose()}
$published|ConvertTo-Json|Set-Content (Join-Path $dir 'publication.json')
[IO.File]::WriteAllBytes($fixture,$bytes)
'@
        $null = & $request -Action guestInvoke -Arguments @{ script = $publish.Replace('__DIRECTORY__', $run.guest_directory) }
        $run.prior_runs = @(Get-ChildItem -LiteralPath $launches -Directory -ErrorAction SilentlyContinue | Select-Object -ExpandProperty Name)
        $run.session_attempted = $true
        $run.state = 'connecting'
        Save-Run $run
        try {
            $session = & "$helpers/Start-LabSessionClient.ps1" -SessionOnly -ProviderPath $provider | ConvertFrom-Json -AsHashtable
            $run.session_run = $session.run
            $run.session = $session
        } finally { Find-LaunchedRun $run; Save-Run $run }
        $run.state = 'active'
        Save-Run $run
        [pscustomobject]@{ record = $Record; state = $run.state; session = $run.session.remote; anchor = $run.anchor }
    } catch {
        $failure = $_
        $run.state = 'needs-cleanup'
        $run.error = $failure.ToString()
        Save-Run $run
        try { Stop-Run $run } catch { $run.cleanup_error = $_.ToString(); Save-Run $run; Write-Warning "Cleanup incomplete; retain $Record and retry -Stop after inspection" }
        throw $failure
    }
} finally {
    if ($lock) { $lock.Dispose() }
    $env:ANYREMOTE_LAB_CONFIG = $previousConfiguration
}
