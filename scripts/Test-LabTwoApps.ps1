#Requires -Version 7.0
param([Parameter(Mandatory)][string]$Record,[Parameter(Mandatory)][string]$NetworkRecord,[Parameter(Mandatory)][string]$SecondNetworkRecord,[Parameter(Mandatory)][string]$Out)
$ErrorActionPreference='Stop'
. "$PSScriptRoot/LabEnvironment.ps1"
. "$PSScriptRoot/LabIsolatedClient.ps1"
. "$PSScriptRoot/LabNetworkArguments.ps1"
$run=Get-Content $Record -Raw|ConvertFrom-Json;Use-LabRecord $run
if(Test-Path $Out){throw 'Fresh evidence required'};$Out=(New-Item -ItemType Directory $Out).FullName
$viewers=@();$windows=@();$checks=[Collections.Generic.List[object]]::new()
function State([int]$i){try{Get-Content "$Out/$i/client-status.json" -Raw|ConvertFrom-Json}catch{}}
function WaitState([int]$i,[scriptblock]$condition){$w=[IO.FileSystemWatcher]::new($Out);$w.IncludeSubdirectories=$true;$w.EnableRaisingEvents=$true;$end=[DateTime]::UtcNow.AddSeconds(25);try{while($true){$s=State $i;if($s-and(&$condition $s)){return $s};$left=[int]($end-[DateTime]::UtcNow).TotalMilliseconds;if($left-le0){throw "APP $i state deadline: $condition"};$null=$w.WaitForChanged([IO.WatcherChangeTypes]::All,$left)}}finally{$w.Dispose()}}
function Key([int]$i,[int]$vk,[int]$scan,[bool]$down){$flags=if($down){1L}else{0xc0000001L};$null=[IsolatedViewer]::SendOn($viewers[$i].Name,$windows[$i],$(if($down){0x100}else{0x101}),$vk,($flags-bor($scan-shl16)))}
function Shortcut([int]$i,[int]$vk,[int]$scan){Key $i 0x11 0x1d $true;Key $i $vk $scan $true;Key $i $vk $scan $false;Key $i 0x11 0x1d $false}
try{
 foreach($i in 0..1){$transport=if($i-eq0){Get-LabClientTransportArguments $NetworkRecord}else{Get-LabClientTransportArguments $SecondNetworkRecord};$v=[IsolatedViewer]::new($run.client_binary,($transport+' --out "'+$Out+'/'+$i+'" --frameless'),(Split-Path $PSScriptRoot));$viewers+=$v;$null=WaitState $i {param($s)$s.connected-and$s.viewport_ready};$windows+=[IsolatedViewer]::Find($v.Name,$v.Pid)}
 $first=State 0;$second=State 1
 if($first.source_pid-eq$second.source_pid){throw 'Expected independent source processes'}
 foreach($i in @(0,1,0,1)){
  $other=1-$i;$old=(State $other).window.title
  $null=[IsolatedViewer]::ClickOn($viewers[$i].Name,$windows[$i],150,160)
  Shortcut $i 0x54 0x14
  $s=WaitState $i {param($s)$s.window.title-like'New tab*'}
  if((State $other).window.title-cne$old){throw 'Keyboard crossed into the other APP'}
  if(@($s.surfaces|Where-Object pid -eq (State $other).source_pid).Count){throw 'Capture leaked another APP process'}
  Shortcut $i 0x57 0x11
  $restored=WaitState $i {param($s)$s.window.title-notlike'New tab*'}
  $checks.Add(@{app=$i;source_pid=$s.source_pid;opened=$s.window.title;restored=$restored.window.title;other_unchanged=$old;input_rejected=$restored.input_rejected})
 }
 @{passed=$true;cases=$checks;first_source=$first.source_pid;second_source=$second.source_pid;transport=@('quic','quic')}|ConvertTo-Json -Depth 8|Set-Content "$Out/result.json"
 'Two independent APPs: four alternating native keyboard operations isolated successfully'
}catch{$failure=$_;$_|Out-String|Set-Content "$Out/error.txt"}finally{
 $cleanup=[Collections.Generic.List[string]]::new()
 foreach($viewer in $viewers){
  try{
   # Startup can fail before its HWND is added to $windows. Find and close that
   # owned client as well; one failed cleanup must not skip the other process.
   $window=[IsolatedViewer]::Find($viewer.Name,$viewer.Pid)
   if($window){$null=[IsolatedViewer]::SendOn($viewer.Name,$window,0x10,0,0)}
   $p=Get-Process -Id $viewer.Pid -ErrorAction SilentlyContinue
   if($p-and-not$p.WaitForExit(10000)){throw "Client $($viewer.Pid) did not stop"}
  }catch{$cleanup.Add($_.ToString())}finally{$viewer.Dispose()}
 }
 if($cleanup.Count){$cleanup|Set-Content "$Out/cleanup-errors.txt"}
}
if($failure){throw $failure}
if($cleanup.Count){throw 'Client cleanup incomplete; inspect cleanup-errors.txt'}
