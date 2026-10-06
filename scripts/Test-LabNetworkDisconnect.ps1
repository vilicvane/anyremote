#Requires -Version 7.0
param([Parameter(Mandatory)][string]$Record,[Parameter(Mandatory)][string]$NetworkRecord,[Parameter(Mandatory)][string]$Out)
$ErrorActionPreference='Stop'
. "$PSScriptRoot/LabEnvironment.ps1"
. "$PSScriptRoot/LabIsolatedClient.ps1"
. "$PSScriptRoot/LabNetworkImpairment.ps1"
. "$PSScriptRoot/LabNetworkArguments.ps1"
$run=Get-Content $Record -Raw|ConvertFrom-Json;Use-LabRecord $run
if(Test-Path $Out){throw 'Fresh output required'}
$Out=(New-Item -ItemType Directory $Out).FullName
$proxy=Start-LabNetworkImpairment -NetworkRecord $NetworkRecord -Out "$Out/proxy" -DelayMs 20 -JitterMs 5 -LossPermyriad 10 -BandwidthKbps 20000
$viewer=$null;$h=0
function State{if(Test-Path "$Out/client/client-status.json"){try{Get-Content "$Out/client/client-status.json" -Raw|ConvertFrom-Json}catch{}}}
function WaitState([scriptblock]$condition){$w=[IO.FileSystemWatcher]::new($Out);$w.IncludeSubdirectories=$true;$w.EnableRaisingEvents=$true;$end=[DateTime]::UtcNow.AddSeconds(35);try{while($true){$s=State;if($s-and(&$condition $s)){return $s};$left=[int]($end-[DateTime]::UtcNow).TotalMilliseconds;if($left-le0){throw 'Client state deadline'};$null=$w.WaitForChanged([IO.WatcherChangeTypes]::All,$left)}}finally{$w.Dispose()}}
try{
 $viewer=[IsolatedViewer]::new($run.client_binary,((Get-LabClientTransportArguments $proxy.record)+' --out "'+$Out+'\client" --frameless'),(Split-Path $PSScriptRoot))
 $null=WaitState {param($s)$s.connected-and$s.viewport_ready};$h=[IsolatedViewer]::Find($viewer.Name,$viewer.Pid)
 $null=[IsolatedViewer]::ClickOn($viewer.Name,$h,150,160)
 $null=[IsolatedViewer]::SendOn($viewer.Name,$h,0x100,0x11,0x1d0001)
 $held=WaitState {param($s)$s.keyboard_state.pressed.Count-eq1}
 $held|ConvertTo-Json -Depth 12|Set-Content "$Out/held.json"
 $ack=Get-Content "$Out/client/client-trace.jsonl"|ConvertFrom-Json|Where-Object {$_.event-eq'input_ack'-and$_.keyboard_state.pressed.Count-eq1}|Select-Object -Last 1
 if(-not$ack){throw 'No acknowledged held-key event'}
 $clock=[Diagnostics.Stopwatch]::StartNew();$proxy.process.StandardInput.Write('b');$proxy.process.StandardInput.Flush()
 $g=@'
$log='__LOG__';$w=[IO.FileSystemWatcher]::new((Split-Path $log),(Split-Path $log -Leaf));$eventName='AnyRemoteDisconnect-'+[Guid]::NewGuid().ToString('N')
$null=Register-ObjectEvent $w Changed -SourceIdentifier $eventName;$w.EnableRaisingEvents=$true
$end=[DateTime]::UtcNow.AddSeconds(45);$disconnected=$null
try{while(-not$disconnected){$events=@(Get-Content $log -Tail 80|ForEach-Object {try{$_|ConvertFrom-Json}catch{}});$disconnected=$events|Where-Object {$_.event-eq'disconnected'-and$_.monotonic_us-gt__SINCE__}|Select-Object -Last 1;if($disconnected){break};$left=[int][Math]::Ceiling(($end-[DateTime]::UtcNow).TotalSeconds);if($left-le0){throw 'Server did not end the blackholed connection'};$event=Wait-Event $eventName -Timeout $left;if($event){Remove-Event -EventIdentifier $event.EventIdentifier}}}finally{Unregister-Event $eventName;Get-Event -SourceIdentifier $eventName -ErrorAction SilentlyContinue|Remove-Event;$w.Dispose()}
@{disconnect=$disconnected;cleanup_pending=@($events|Where-Object {$_.event-eq'input_cleanup_pending'-and$_.monotonic_us-gt__SINCE__})}|ConvertTo-Json -Depth 7 -Compress
'@
 $release=(& "$PSScriptRoot/Invoke-LabVmRequest.ps1" -Action guestInvoke -Arguments @{script=$g.Replace('__LOG__',($run.host.out+'\host.jsonl')).Replace('__SINCE__',[string]$ack.host_timing.input_completed_us)} -TimeoutSeconds 55).output|ConvertFrom-Json
 if($release.cleanup_pending.Count){throw 'Server input cleanup failed'}
 $native=& "$PSScriptRoot/Invoke-LabInteractiveTask.ps1" -Script '. C:\AnyRemoteLab\scripts\thirdparty-window-diagnostics-v2.ps1; @{ctrl_released=([LabWindows]::GetAsyncKeyState(17)-band32768)-eq0}'
 if(-not$native.ctrl_released){throw 'Native Ctrl remained held after cleanup'}
 $report=@{observer_elapsed_ms=$clock.ElapsedMilliseconds;last_held_ack_to_server_cleanup_ms=($release.disconnect.monotonic_us-$ack.host_timing.input_completed_us)/1000;release=$release;native=$native;client=(State)}
 $report|ConvertTo-Json -Depth 15|Set-Content "$Out/result.json"
 $report|Select-Object observer_elapsed_ms,last_held_ack_to_server_cleanup_ms,release,native|ConvertTo-Json -Depth 8
}finally{
 if($viewer){if($h){$null=[IsolatedViewer]::SendOn($viewer.Name,$h,0x10,0,0)};$p=Get-Process -Id $viewer.Pid -ErrorAction SilentlyContinue;if($p-and-not$p.WaitForExit(15000)){throw 'Client did not close'};$viewer.Dispose()}
 Stop-LabNetworkImpairment $proxy|ConvertTo-Json -Depth 10|Set-Content "$Out/network.json"
}
