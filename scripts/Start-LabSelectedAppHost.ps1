#Requires -Version 7.0
[CmdletBinding()]
param(
 [Parameter(Mandatory)][uint32]$TargetPid,
 [Parameter(Mandatory)][uint64]$TargetWindow,
 [Parameter(Mandatory)][string]$ExpectedExecutable,
 [string]$Binary=(Join-Path (Split-Path $PSScriptRoot -Parent) 'target\checkpoint-v12\debug\anyremote-app-host.exe'),
 [string]$ImeAgentDll,
 [string]$MicrophoneEndpoint,
 [string]$NetworkRecord,
 [ValidateRange(1,65535)][Nullable[int]]$SessionId,
 [string]$Record,
 [switch]$RemoteDisplay,
 [ValidateRange(0,3)][Nullable[int]]$RemoteDisplayIndex,
 [switch]$LabLoopback,
 [switch]$DisableWindowAgent,
 [switch]$PrivilegedInput
)
$ErrorActionPreference='Stop'
$interactiveParameters=@{}
if($null-ne$SessionId){$interactiveParameters.SessionId=$SessionId}
if($null -ne $RemoteDisplayIndex -and -not $RemoteDisplay){throw 'RemoteDisplayIndex requires RemoteDisplay'}
$repo=Split-Path $PSScriptRoot -Parent
$id=[Guid]::NewGuid().ToString('N');$leaf="selected-host-$id.exe"
if(-not$Record){$Record=Join-Path $repo "artifacts\selected-host-$id.json"}
$Record=[IO.Path]::GetFullPath($Record)
if(Test-Path -LiteralPath $Record){throw 'Fresh APP host record required'}
$hash=(Get-FileHash $Binary).Hash
Copy-Item $Binary (Join-Path $repo "artifacts\lab-vm\exchange\files\$leaf")
$null=& "$PSScriptRoot\Invoke-LabVmRequest.ps1" -Action copyToGuest -Arguments @{hostFile=$leaf;guestPath="C:\AnyRemoteLab\scripts\$leaf"}
$helperLeaf="input-helper-$id.exe"
if($PrivilegedInput){
 $helperBinary=Join-Path (Split-Path $Binary) 'anyremote-input-helper.exe'
 $helperHash=(Get-FileHash $helperBinary).Hash
 Copy-Item $helperBinary (Join-Path $repo "artifacts\lab-vm\exchange\files\$helperLeaf")
 $null=& "$PSScriptRoot\Invoke-LabVmRequest.ps1" -Action copyToGuest -Arguments @{hostFile=$helperLeaf;guestPath="C:\AnyRemoteLab\scripts\$helperLeaf"}
}
$agentLeaf="window-agent-$id.dll"
$agentBinary=Join-Path (Split-Path $Binary) 'anyremote_window_agent.dll'
$agentHash=(Get-FileHash $agentBinary).Hash
Copy-Item $agentBinary (Join-Path $repo "artifacts\lab-vm\exchange\files\$agentLeaf")
$null=& "$PSScriptRoot\Invoke-LabVmRequest.ps1" -Action copyToGuest -Arguments @{hostFile=$agentLeaf;guestPath="C:\AnyRemoteLab\scripts\$agentLeaf"}
$imeEncoded=[Convert]::ToBase64String([Text.Encoding]::UTF8.GetBytes([string]$ImeAgentDll))
$micEncoded=[Convert]::ToBase64String([Text.Encoding]::UTF8.GetBytes([string]$MicrophoneEndpoint))
$expected=[Convert]::ToBase64String([Text.Encoding]::UTF8.GetBytes($ExpectedExecutable))
$network=if($NetworkRecord){Get-Content -LiteralPath $NetworkRecord -Raw|ConvertFrom-Json}else{$null}
$networkEncoded=[Convert]::ToBase64String([Text.Encoding]::UTF8.GetBytes(($network|ConvertTo-Json -Compress)))
$script=@'
. C:\AnyRemoteLab\scripts\thirdparty-window-diagnostics-v1.ps1
$p=Get-Process -Id __PID__
$expected=[Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('__EXPECTED__'))
if($p.Path -cne $expected -or $p.SessionId -ne (Get-Process -Id $PID).SessionId){throw 'Selected APP identity changed'}
$window=[LabWindows]::Read(__HWND__)
if($window.Pid -ne $p.Id -or -not $window.Visible){throw 'Selected HWND identity changed'}
$exe='C:\AnyRemoteLab\scripts\__LEAF__';if((Get-FileHash $exe).Hash -cne '__HASH__'){throw 'Host binary hash mismatch'}
$agent='C:\AnyRemoteLab\scripts\__AGENT__';if((Get-FileHash $agent).Hash -cne '__AGENTHASH__'){throw 'Window adapter hash mismatch'}
$out=Join-Path $env:LOCALAPPDATA 'AnyRemoteCompat-20261002\host-__ID__';$null=New-Item -ItemType Directory $out
$ready=Join-Path $out 'ready.json'
$watcher=[IO.FileSystemWatcher]::new($out,'ready.json');$watcher.EnableRaisingEvents=$true
try {
 $agentArgs=if('__AGENT_ENABLED__' -eq 'True'){' --window-agent-dll "'+$agent+'"'}else{''}
 $ime=[Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('__IME__'))
 $imeArgs=if($ime){if(-not (Test-Path -LiteralPath $ime)){throw 'IME bridge DLL missing'};' --ime-agent-dll "'+$ime+'"'}else{''}
 $mic=[Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('__MIC__'))
 if($mic){if($mic -notmatch '^\{0\.0\.0\.00000000\}\.\{[a-fA-F0-9-]{36}\}$'){throw 'Invalid microphone ingress endpoint ID'};$imeArgs+=' --microphone-endpoint "'+$mic+'"'}
 $args='--hwnd __HWND__ --pid __PID__ --service b8f17f92-eba9-4ed8-871f-93601ed34276 --token-file C:\AnyRemoteLab\app-demo-b8f17f92\session-token.txt --out "'+$out+'"'+$agentArgs+$imeArgs+' --seconds 7200 __REMOTE__ __LOOPBACK__'
 if('__PRIVILEGED__' -eq 'True'){$args+=' --privileged-input-pipe "\\.\pipe\AnyRemote.Input.__ID__"'}
 $network=[Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('__NETWORK__'))|ConvertFrom-Json
 if($network){
  $args=$args.Replace('--service b8f17f92-eba9-4ed8-871f-93601ed34276','--listen '+$network.listen+' --tls-cert "'+$network.guest_certificate+'" --tls-key "'+$network.guest_key+'"')
  if($network.PSObject.Properties.Name -contains 'congestion'){
   if($network.congestion -notin @('cubic','bbr')){throw 'Invalid QUIC congestion controller'}
   $args+=' --quic-congestion '+$network.congestion
  }
 }
 $hostProcess=Start-Process $exe -ArgumentList $args -WindowStyle Hidden -PassThru -RedirectStandardError (Join-Path $out 'host.stderr.log')
 $started=@{pid=$hostProcess.Id;start_ticks=$hostProcess.StartTime.ToUniversalTime().Ticks;exe=$exe;out=$out;app_before=$window}
 $started|ConvertTo-Json -Depth 8|Set-Content -LiteralPath 'C:\AnyRemoteLab\scripts\selected-host-__ID__.started.json'
 if('__PRIVILEGED__' -eq 'True'){return $started}
 $deadline=[DateTime]::UtcNow.AddSeconds(15)
 while($true){
  if(Test-Path $ready){try{$r=Get-Content $ready -Raw|ConvertFrom-Json;if($r.host_pid){break}}catch{}}
  $left=[int]($deadline-[DateTime]::UtcNow).TotalMilliseconds;if($left -le 0){throw 'Host startup deadline; inspect owned process'}
  $null=$watcher.WaitForChanged([IO.WatcherChangeTypes]::All,$left)
 }
 $started.ready=$r
 $started
}finally{$watcher.Dispose()}
'@
$script=$script.Replace('__PID__',[string]$TargetPid).Replace('__HWND__',[string]$TargetWindow).Replace('__EXPECTED__',$expected).Replace('__ID__',$id).Replace('__LEAF__',$leaf).Replace('__HASH__',$hash).Replace('__REMOTE__',$(if($RemoteDisplay){'--sync-remote-display'}else{''}))
if($null -ne $RemoteDisplayIndex){$script=$script.Replace('--sync-remote-display',('--sync-remote-display --remote-display-index '+$RemoteDisplayIndex))}
$script=$script.Replace('__IME__',$imeEncoded)
$script=$script.Replace('__MIC__',$micEncoded)
$script=$script.Replace('__NETWORK__',$networkEncoded)
$script=$script.Replace('__AGENT__',$agentLeaf).Replace('__AGENTHASH__',$agentHash)
$script=$script.Replace('__LOOPBACK__',$(if($LabLoopback){'--lab-loopback'}else{''}))
$script=$script.Replace('__AGENT_ENABLED__',[string](-not $DisableWindowAgent))
$script=$script.Replace('__PRIVILEGED__',[string][bool]$PrivilegedInput)
# Allow cold PowerShell/Add-Type startup on the small lab VM. The host's own
# ready-file wait remains bounded; this adds no pacing to capture or input.
@{state='starting';exe="C:\AnyRemoteLab\scripts\$leaf";receipt="C:\AnyRemoteLab\scripts\selected-host-$id.started.json";binary_sha256=$hash}|ConvertTo-Json|Set-Content -LiteralPath $Record
$r=& "$PSScriptRoot\Invoke-LabInteractiveTask.ps1" @interactiveParameters -Script $script -TimeoutSeconds 90
$record=$Record
$r|ConvertTo-Json -Depth 10|Set-Content $record
if($PrivilegedInput){
 $helperScript=@'
$exe='C:\AnyRemoteLab\scripts\__HELPER__'
if((Get-FileHash $exe).Hash -cne '__HASH__'){throw 'Privileged input helper hash mismatch'}
$out=[Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('__OUT__'))
$args='--pipe "\\.\pipe\AnyRemote.Input.__ID__" --client-pid __CLIENT__ --root-pid __ROOT__ --root-hwnd __HWND__ --out "'+$out+'\helper.json"'
$p=Start-Process $exe -ArgumentList $args -WindowStyle Hidden -PassThru
@{pid=$p.Id;start_ticks=$p.StartTime.ToUniversalTime().Ticks;exe=$exe;report=($out+'\helper.json')}
'@
 $helperScript=$helperScript.Replace('__HELPER__',$helperLeaf).Replace('__HASH__',$helperHash).Replace('__ID__',$id).Replace('__CLIENT__',[string]$r.pid).Replace('__ROOT__',[string]$TargetPid).Replace('__HWND__',[string]$TargetWindow).Replace('__OUT__',[Convert]::ToBase64String([Text.Encoding]::UTF8.GetBytes($r.out)))
 $helper=& "$PSScriptRoot\Invoke-LabInteractiveTask.ps1" @interactiveParameters -Script $helperScript -Elevated -TimeoutSeconds 30
 $r|Add-Member input_helper $helper
 $r|ConvertTo-Json -Depth 10|Set-Content $record
 $readyScript=@'
$out=[Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('__OUT__'))
$ready=Join-Path $out 'ready.json'
$w=[IO.FileSystemWatcher]::new($out);$w.EnableRaisingEvents=$true
try{
 $deadline=[DateTime]::UtcNow.AddSeconds(20)
 while($true){
  if(Test-Path $ready){try{$value=Get-Content $ready -Raw|ConvertFrom-Json;if($value.host_pid){$value;break}}catch{}}
  $left=[int]($deadline-[DateTime]::UtcNow).TotalMilliseconds
  if($left-le0){throw ('Host not ready: '+(Get-Content (Join-Path $out 'host.stderr.log') -Raw))}
  $null=$w.WaitForChanged([IO.WatcherChangeTypes]::All,$left)
 }
}finally{$w.Dispose()}
'@
 $ready=& "$PSScriptRoot\Invoke-LabInteractiveTask.ps1" @interactiveParameters -Script $readyScript.Replace('__OUT__',[Convert]::ToBase64String([Text.Encoding]::UTF8.GetBytes($r.out))) -TimeoutSeconds 30
 $r|Add-Member ready $ready
}
$r|Add-Member binary_sha256 $hash
$r|ConvertTo-Json -Depth 8|Set-Content $record
$r|Add-Member record $record
$r
