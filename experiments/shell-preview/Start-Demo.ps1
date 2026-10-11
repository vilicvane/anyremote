#Requires -Version 7.0
[CmdletBinding()]
param(
    [string]$AppId = 'Appid: AnyRemote.Lab.Tabs.Source',
    [string]$GuestAddress = '192.168.42.2',
    [ValidateRange(1024, 65535)][int]$Port = 48765,
    [ValidateRange(1, 65535)][int]$SessionId = 1,
    [UInt64]$TargetWindow = 0,
    [UInt32]$TargetPid = 0,
    [switch]$RemoteDisplay,
    [switch]$ExternalApp,
    [switch]$UiAccess,
    [string]$Record,
    [switch]$Build,
    [switch]$Monitor,
    [switch]$NoClient,
    [switch]$Reopen,
    [switch]$Stop
)

$ErrorActionPreference = 'Stop'
if (($TargetWindow -eq 0) -ne ($TargetPid -eq 0)) { throw 'TargetWindow and TargetPid must be provided together' }
if ($RemoteDisplay -and -not $TargetWindow) { throw 'RemoteDisplay requires a bound APP window' }
if ($ExternalApp -and -not $TargetWindow) { throw 'ExternalApp requires a bound APP window' }
if ($ExternalApp -and -not $NoClient -and -not $Stop) { throw 'ExternalApp requires -NoClient; attach the preview to the separately started APP client' }
if ($UiAccess -and -not $TargetWindow) { throw 'UiAccess requires a bound APP window' }
$repo = (Resolve-Path "$PSScriptRoot/../..").Path
$out = Join-Path $repo 'artifacts/shell-preview-20261011'
if (-not $Record) { $Record = Join-Path $out 'demo.json' }
$Record = [IO.Path]::GetFullPath($Record)
$binary = Join-Path $PSScriptRoot 'target/release/shell-preview.exe'
$request = Join-Path $repo 'research/scripts/Invoke-LabVmRequest.ps1'
$interactive = Join-Path $repo 'research/scripts/Invoke-LabInteractiveTask.ps1'
$configuration = (Resolve-Path "$repo/artifacts/appsandbox-migration/lab-config.json").Path
$previousConfiguration = $env:ANYREMOTE_LAB_CONFIG
$env:ANYREMOTE_LAB_CONFIG = $configuration

function Assert-Record($Run) {
    if ($Run.kind -cne 'anyremote-shell-preview-lab' -or $Run.id -cnotmatch '^[0-9a-f]{32}$') {
        throw 'Not a shell-preview experiment record'
    }
    $expectedGuest = 'C:\AnyRemoteLab\shell-preview-20261011\' + $Run.id
    if ($Run.guest_directory -cne $expectedGuest -or $Run.guest_exe -cne "$expectedGuest\shell-preview.exe") {
        throw 'Unexpected guest scope'
    }
    $expectedHost = Join-Path $out $Run.id
    if ($Run.directory -ine $expectedHost -or $Run.client_exe -ine $binary) {
        throw 'Unexpected Host scope'
    }
    if ($Run.firewall_rule -cne ('AnyRemote-ShellPreview-' + $Run.id)) { throw 'Unexpected firewall rule' }
}

function Save-Record($Run) {
    $json = $Run | ConvertTo-Json -Depth 8
    [IO.File]::WriteAllText((Join-Path $Run.directory 'run.json'), $json)
    [IO.File]::WriteAllText($Record, $json)
}

function Start-Client($Run) {
    if ($Run.external_app) { throw 'Attach this preview source to the external APP client; the standalone preview client does not own APP media' }
    $si = [Diagnostics.ProcessStartInfo]::new($Run.client_exe)
    $si.UseShellExecute = $false
    $si.CreateNoWindow = $true
    $clientLog = Join-Path $Run.directory ('client-' + [Guid]::NewGuid().ToString('N') + '.log')
    foreach ($value in @('client', '--connect', $Run.connect, '--cert', $Run.certificate, '--token-file', $Run.token_file, '--log', $clientLog)) {
        $si.ArgumentList.Add($value)
    }
    $process = [Diagnostics.Process]::Start($si)
    $Run.client = @{ pid = $process.Id; start_ticks = $process.StartTime.ToUniversalTime().Ticks; log = $clientLog }
    Save-Record $Run
    $process.Dispose()
}

function Stop-Run($Run) {
    Assert-Record $Run
    if ($Run.client) {
        $client = Get-Process -Id $Run.client.pid -ErrorAction SilentlyContinue
        if ($client) {
            if ($client.StartTime.ToUniversalTime().Ticks -ne $Run.client.start_ticks -or $client.Path -ine $Run.client_exe) {
                throw 'Recorded Host PID was reused; no process stopped'
            }
            $null = $client.CloseMainWindow()
            if (-not $client.WaitForExit(5000)) { $client.Kill(); $client.WaitForExit() }
            $client.Dispose()
        }
    }
    $cleanup = @'
$ErrorActionPreference='Stop'
if($env:COMPUTERNAME-cne'ANYREMOTE-LAB'){throw 'Dedicated VM only'}
$dir='__DIRECTORY__';$exe=Join-Path $dir 'shell-preview.exe'
$task=Get-ScheduledTask -TaskPath '\AnyRemoteLab\' -TaskName 'ShellUiAccess-__ID__' -ErrorAction SilentlyContinue
if($task){
 if($task.State-eq'Running'-or-not(Test-Path -LiteralPath (Join-Path $dir 'uiaccess-task-result.json'))){throw 'UIAccess launch outcome is not settled; retain source resources and inspect task receipt'}
 $task|Unregister-ScheduledTask -Confirm:$false
}
$receipt=Join-Path $dir 'source-process.json'
if(Test-Path -LiteralPath $receipt){
 $source=Get-Content -LiteralPath $receipt -Raw|ConvertFrom-Json
 if($source.exe-cne$exe){throw 'Source receipt path differs'}
 $p=Get-Process -Id $source.pid -ErrorAction SilentlyContinue
 if($p){
  if($p.StartTime.ToUniversalTime().Ticks-ne$source.start_ticks-or$p.Path-ine$exe){throw 'Recorded guest PID was reused; no process stopped'}
  $stop=[Threading.EventWaitHandle]::OpenExisting('Global\AnyRemote.ShellPreview.Stop.__ID__')
  try{$null=$stop.Set()}finally{$stop.Dispose()}
  if(-not$p.WaitForExit(10000)){throw 'Source did not confirm safe shutdown; process retained'};$p.Dispose()
  $complete=Get-Content -LiteralPath (Join-Path $dir 'source.jsonl')|ForEach-Object{$_|ConvertFrom-Json}|Where-Object{$_.event-eq'shutdown_complete'-and$_.pressed-eq$false}|Select-Object -Last 1
  if(-not$complete){throw 'Source exited without input release confirmation; retain run for inspection'}
 }
}
$rule=Get-NetFirewallRule -Name '__RULE__' -ErrorAction SilentlyContinue
if($rule){$rule|Remove-NetFirewallRule}
foreach($leaf in @('key.der','token.txt')){Remove-Item -LiteralPath (Join-Path $dir $leaf) -ErrorAction SilentlyContinue}
@{stopped=$true;firewall_removed=$true}|ConvertTo-Json -Compress
'@
    $cleanup = $cleanup.Replace('__DIRECTORY__', $Run.guest_directory).Replace('__RULE__', $Run.firewall_rule).Replace('__ID__', $Run.id)
    $null = & $request -Action guestInvoke -Arguments @{ script = $cleanup }
    foreach ($leaf in @('key.der', 'token.txt')) {
        Remove-Item -LiteralPath (Join-Path $Run.directory $leaf) -ErrorAction SilentlyContinue
    }
    $Run.state = 'stopped'
    Save-Record $Run
}

try {
    if ($Reopen -and $Stop) { throw 'Choose either -Reopen or -Stop' }
    $null = New-Item -ItemType Directory -Force (Split-Path $Record)
    if ($Reopen -or $Stop) {
        $run = Get-Content -LiteralPath $Record -Raw | ConvertFrom-Json -AsHashtable
        Assert-Record $run
        if ($Stop) { Stop-Run $run } else {
            if ($run.state -eq 'stopped') { throw 'This run was stopped; create a new run instead' }
            if ($run.client) {
                $existing = Get-Process -Id $run.client.pid -ErrorAction SilentlyContinue
                if ($existing -and $existing.StartTime.ToUniversalTime().Ticks -eq $run.client.start_ticks -and $existing.Path -ieq $run.client_exe) {
                    throw 'This run already has an open client; close it before -Reopen'
                }
            }
            Start-Client $run
        }
        [pscustomobject]@{ record = $Record; state = $run.state; connect = $run.connect }
        return
    }

    if ($AppId -notmatch '^Appid: .+' -or $AppId.IndexOfAny([char[]]"`r`n`0") -ge 0) { throw 'Expected a taskbar UIA AutomationId beginning with "Appid: "' }
    $address = [Net.IPAddress]::Parse($GuestAddress)
    if ($address.AddressFamily -ne [Net.Sockets.AddressFamily]::InterNetwork -or [Net.IPAddress]::IsLoopback($address)) { throw 'Use the VM IPv4 address' }
    if (Test-Path -LiteralPath $Record) {
        $previous = Get-Content -LiteralPath $Record -Raw | ConvertFrom-Json -AsHashtable
        Assert-Record $previous
        if ($previous.state -ne 'stopped') { Stop-Run $previous }
    }
    if ($Build) {
        & cargo build --release --manifest-path "$PSScriptRoot/Cargo.toml" --target-dir "$PSScriptRoot/target" --bin shell-preview
        if ($LASTEXITCODE) { throw 'Build failed' }
    }
    if (-not (Test-Path -LiteralPath $binary)) { throw 'Build shell-preview first, or pass -Build' }

    $hostAddress = Find-NetRoute -RemoteIPAddress $GuestAddress | Where-Object IPAddress | Select-Object -First 1 -ExpandProperty IPAddress
    if (-not $hostAddress) { throw 'No Host route to the requested VM address' }
    $null = [Net.IPAddress]::Parse($hostAddress)
    $id = [guid]::NewGuid().ToString('N')
    $directory = (New-Item -ItemType Directory -Path (Join-Path $out $id)).FullName
    $acl = [Security.AccessControl.DirectorySecurity]::new()
    $acl.SetAccessRuleProtection($true, $false)
    foreach ($sid in @([Security.Principal.WindowsIdentity]::GetCurrent().User.Value, 'S-1-5-18', 'S-1-5-32-544')) {
        $acl.AddAccessRule([Security.AccessControl.FileSystemAccessRule]::new([Security.Principal.SecurityIdentifier]::new($sid), 'FullControl', 'ContainerInherit,ObjectInherit', 'None', 'Allow'))
    }
    Set-Acl -LiteralPath $directory -AclObject $acl
    $certInfo = [Diagnostics.ProcessStartInfo]::new($binary)
    $certInfo.UseShellExecute = $false
    $certInfo.CreateNoWindow = $true
    foreach ($value in @('cert', '--directory', $directory)) { $certInfo.ArgumentList.Add($value) }
    $certProcess = [Diagnostics.Process]::Start($certInfo)
    try {
        $certProcess.WaitForExit()
        if ($certProcess.ExitCode) { throw 'Certificate generation failed' }
    } finally { $certProcess.Dispose() }
    foreach ($leaf in @('cert.der', 'key.der')) {
        if (-not (Test-Path -LiteralPath (Join-Path $directory $leaf))) { throw "Certificate command did not create $leaf" }
    }
    $token = [Convert]::ToHexString([Security.Cryptography.RandomNumberGenerator]::GetBytes(32)).ToLowerInvariant()
    [IO.File]::WriteAllText((Join-Path $directory 'token.txt'), $token, [Text.UTF8Encoding]::new($false))
    $guestDirectory = "C:\AnyRemoteLab\shell-preview-20261011\$id"
    $run = @{
        kind = 'anyremote-shell-preview-lab'; id = $id; state = 'prepared'
        directory = $directory; client_exe = $binary; client = $null; source = $null
        guest_directory = $guestDirectory; guest_exe = "$guestDirectory\shell-preview.exe"
        certificate = (Join-Path $directory 'cert.der'); token_file = (Join-Path $directory 'token.txt')
        connect = "${GuestAddress}:$Port"; listen = "0.0.0.0:$Port"; port = $Port
        app_id = $AppId; monitor = [bool]$Monitor; session_id = $SessionId; lab_config = $configuration
        target_window = $TargetWindow; target_pid = $TargetPid; remote_display = [bool]$RemoteDisplay
        external_app = [bool]$ExternalApp
        ui_access = [bool]$UiAccess
        allowed_client = $hostAddress; firewall_rule = "AnyRemote-ShellPreview-$id"
    }
    Save-Record $run

    $prepare = @'
$ErrorActionPreference='Stop'
if($env:COMPUTERNAME-cne'ANYREMOTE-LAB'){throw 'Dedicated VM only'}
$dir='__DIRECTORY__'
foreach($path in @('C:\AnyRemoteLab','C:\AnyRemoteLab\shell-preview-20261011',$dir)){
 if((Test-Path -LiteralPath $path)-and((Get-Item -LiteralPath $path -Force).Attributes-band[IO.FileAttributes]::ReparsePoint)){throw 'Guest scope contains a reparse point'}
}
if(Test-Path -LiteralPath $dir){throw 'Fresh guest run directory required'}
$null=New-Item -ItemType Directory -Path $dir
$acl=[Security.AccessControl.DirectorySecurity]::new();$acl.SetAccessRuleProtection($true,$false)
foreach($sid in @('S-1-5-18','S-1-5-32-544',(Get-LocalUser AnyRemoteLab).SID.Value)){
 $acl.AddAccessRule([Security.AccessControl.FileSystemAccessRule]::new([Security.Principal.SecurityIdentifier]::new($sid),'FullControl','ContainerInherit,ObjectInherit','None','Allow'))
}
Set-Acl -LiteralPath $dir -AclObject $acl
'@
    $null = & $request -Action guestInvoke -Arguments @{ script = $prepare.Replace('__DIRECTORY__', $guestDirectory) }
    # The legacy lab transfer helper resolves its staging path under research/.
    $exchange = Join-Path $repo 'research/artifacts/lab-vm/exchange/files'
    $null = New-Item -ItemType Directory -Force $exchange
    $hashes = @{}
    $transfers = @(@{ path = $binary; name = 'shell-preview.exe' }, @{ path = $run.certificate; name = 'cert.der' }, @{ path = (Join-Path $directory 'key.der'); name = 'key.der' }, @{ path = $run.token_file; name = 'token.txt' })
    if ($UiAccess) { $transfers += @{path = "$PSScriptRoot/Start-GuestUiAccessSource.ps1"; name = 'Start-GuestUiAccessSource.ps1'} }
    foreach ($item in $transfers) {
        $leaf = "shell-preview-$id-$($item.name)"
        $staging = Join-Path $exchange $leaf
        try {
            Copy-Item -LiteralPath $item.path -Destination $staging
            $hashes[$item.name] = (Get-FileHash -LiteralPath $staging).Hash
            $null = & $request -Action copyToGuest -Arguments @{ hostFile = $leaf; guestPath = "$guestDirectory\$($item.name)" }
        } finally { Remove-Item -LiteralPath $staging -ErrorAction SilentlyContinue }
    }
    $manifest = [Convert]::ToBase64String([Text.Encoding]::UTF8.GetBytes(($hashes | ConvertTo-Json -Compress)))
    $firewall = @'
$ErrorActionPreference='Stop'
if($env:COMPUTERNAME-cne'ANYREMOTE-LAB'){throw 'Dedicated VM only'}
$dir='__DIRECTORY__'
$hashes=[Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('__HASHES__'))|ConvertFrom-Json
foreach($entry in $hashes.PSObject.Properties){if((Get-FileHash -LiteralPath (Join-Path $dir $entry.Name)).Hash-cne$entry.Value){throw 'Transferred file hash differs'}}
if(Get-NetUDPEndpoint -LocalPort __PORT__ -ErrorAction SilentlyContinue){throw 'UDP port is already owned; no unrelated process was stopped'}
New-NetFirewallRule -Name '__RULE__' -DisplayName '__RULE__' -Direction Inbound -Action Allow -Protocol UDP -LocalPort __PORT__ -Program (Join-Path $dir 'shell-preview.exe') -RemoteAddress '__CLIENT__' -Profile Any|Out-Null
'@
    $firewall = $firewall.Replace('__DIRECTORY__', $guestDirectory).Replace('__HASHES__', $manifest).Replace('__PORT__', [string]$Port).Replace('__RULE__', $run.firewall_rule).Replace('__CLIENT__', $hostAddress)
    $null = & $request -Action guestInvoke -Arguments @{ script = $firewall }

    $sourceArguments = @('source', '--listen', $run.listen, '--cert', "$guestDirectory\cert.der", '--key', "$guestDirectory\key.der", '--token-file', "$guestDirectory\token.txt", '--app-id', $AppId, '--log', "$guestDirectory\source.jsonl", '--stop-event', "Global\AnyRemote.ShellPreview.Stop.$id")
    if ($Monitor) { $sourceArguments += '--monitor' }
    if ($TargetWindow) { $sourceArguments += @('--target-window', [string]$TargetWindow, '--target-pid', [string]$TargetPid) }
    if ($RemoteDisplay) { $sourceArguments += '--remote-display' }
    if ($ExternalApp) { $sourceArguments += '--external-app' }
    $encodedArguments = [Convert]::ToBase64String([Text.Encoding]::UTF8.GetBytes((ConvertTo-Json -InputObject $sourceArguments -Compress)))
    $launch = @'
$ErrorActionPreference='Stop'
if($env:COMPUTERNAME-cne'ANYREMOTE-LAB'){throw 'Dedicated VM only'}
if((Get-Process -Id $PID).SessionId-ne__SESSION__){throw 'Wrong interactive session'}
$identity=[Security.Principal.WindowsIdentity]::GetCurrent()
if($identity.User.Value-ne(Get-LocalUser AnyRemoteLab).SID.Value){throw 'Wrong interactive user'}
if(([Security.Principal.WindowsPrincipal]::new($identity)).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)){throw 'Source must use the ordinary user token'}
$dir='__DIRECTORY__';$exe=Join-Path $dir 'shell-preview.exe'
$arguments=[Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('__ARGUMENTS__'))|ConvertFrom-Json
$si=[Diagnostics.ProcessStartInfo]::new($exe);$si.UseShellExecute=$false;$si.CreateNoWindow=$true;$si.WorkingDirectory=$dir
$si.Environment['ANYREMOTE_APP_GEOMETRY_LOG']=Join-Path $dir 'geometry.jsonl'
foreach($argument in $arguments){$si.ArgumentList.Add([string]$argument)}
$p=[Diagnostics.Process]::Start($si)
$receipt=@{pid=$p.Id;start_ticks=$p.StartTime.ToUniversalTime().Ticks;exe=$exe;session_id=$p.SessionId}
$receipt|ConvertTo-Json|Set-Content -LiteralPath (Join-Path $dir 'source-process.json') -Encoding utf8
$receipt
'@
    $launch = $launch.Replace('__DIRECTORY__', $guestDirectory).Replace('__ARGUMENTS__', $encodedArguments).Replace('__SESSION__', [string]$SessionId)
    if ($UiAccess) {
        $systemLaunch = @'
$ErrorActionPreference='Stop'
if($env:COMPUTERNAME-cne'ANYREMOTE-LAB'){throw 'Dedicated VM only'}
& 'C:\AnyRemoteLab\pwsh\pwsh.exe' -NoProfile -NonInteractive -File '__DIRECTORY__\Start-GuestUiAccessSource.ps1' -Directory '__DIRECTORY__' -SessionId __SESSION__ -ArgumentsBase64 '__ARGUMENTS__' -ExpectedSha256 '__HASH__' -ViaSystemTask
if($LASTEXITCODE){throw 'VM UIAccess source launch failed'}
'@
        $systemLaunch = $systemLaunch.Replace('__DIRECTORY__', $guestDirectory).Replace('__SESSION__', [string]$SessionId).Replace('__ARGUMENTS__', $encodedArguments).Replace('__HASH__', $hashes['shell-preview.exe'])
        $reply = & $request -Action guestInvoke -Arguments @{script=$systemLaunch} -TimeoutSeconds 60
        $run.source = $reply.output | ConvertFrom-Json
    } else {
        $run.source = & $interactive -SessionId $SessionId -Script $launch -TimeoutSeconds 30
    }
    $run.state = 'process-started'
    Save-Record $run
    if (-not $NoClient) { Start-Client $run }
    [pscustomobject]@{ record = $Record; state = $run.state; connect = $run.connect; guest_log = "$guestDirectory\source.jsonl"; client_opened = -not $NoClient }
} catch {
    throw "Shell preview launch failed: $($_.Exception.Message). Retain $Record to inspect or clean up this run with -Stop; source readiness is confirmed by the client, not by a process-start receipt."
} finally {
    $env:ANYREMOTE_LAB_CONFIG = $previousConfiguration
}
