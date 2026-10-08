#Requires -Version 7.0
[CmdletBinding()]
param([Parameter(Mandatory)][string]$Record,[Parameter(Mandatory)][string]$Out)
# Two real QUIC clients on a never-activated Host desktop. All injected input
# goes through their normal input protocol to native EDIT controls in the VM.
$ErrorActionPreference='Stop'
. "$PSScriptRoot/LabEnvironment.ps1"
. "$PSScriptRoot/LabNetworkArguments.ps1"
. "$PSScriptRoot/LabIsolatedClient.ps1"
$run=Get-Content $Record -Raw|ConvertFrom-Json
Use-LabRecord $run
if($run.members.Count -ne 2 -or -not $run.display_topology){throw 'Prepare a two-display group first'}
if(Test-Path $Out){throw 'Fresh evidence directory required'}
$Out=(New-Item -ItemType Directory $Out).FullName
$viewers=@{};$windows=@{};$outputs=@{};$checks=@();$failure=$null;$cleanup=@()
function State([int]$i){
 $path=Join-Path $outputs[$i] 'client-status.json'
 if(Test-Path $path){
  $stream=[IO.File]::Open($path,'Open','Read',([IO.FileShare]::ReadWrite -bor [IO.FileShare]::Delete))
  $reader=[IO.StreamReader]::new($stream)
  try{$reader.ReadToEnd()|ConvertFrom-Json}finally{$reader.Dispose()}
 }
}
function WaitState([int]$i,[scriptblock]$condition){
 $watch=[IO.FileSystemWatcher]::new($Out);$watch.IncludeSubdirectories=$true;$watch.EnableRaisingEvents=$true
 $deadline=[DateTime]::UtcNow.AddSeconds(30)
 try{
  while($true){
   $state=State $i
   if($state -and (&$condition $state)){return $state}
   if($state -and -not $state.running){throw $state.message}
   $left=[int]($deadline-[DateTime]::UtcNow).TotalMilliseconds
   if($left -le 0){$state|ConvertTo-Json -Depth 15|Set-Content "$Out/timeout-$i.json";throw "Client $i state deadline: $condition"}
   $null=$watch.WaitForChanged([IO.WatcherChangeTypes]::All,$left)
  }
 }finally{$watch.Dispose()}
}
function StartClient([int]$i,[int]$scale,[string]$suffix){
 $outputs[$i]=Join-Path $Out $suffix
 $args=(Get-LabClientTransportArguments $run.members[$i].network_record)+' --out "'+$outputs[$i]+'" --frameless --no-passkey --max-fps 60 --content-scale-percent '+$scale
 $viewers[$i]=[IsolatedViewer]::new($run.client_binary,$args,(Split-Path $PSScriptRoot))
 $dpi=[int]($scale*96/100)
 $null=WaitState $i {param($s)$s.connected -and $s.viewport_ready -and $s.geometry.actual_dpi -eq $dpi}
 $windows[$i]=[IsolatedViewer]::Find($viewers[$i].Name,$viewers[$i].Pid)
}
function CloseClient([int]$i){
 $v=$viewers[$i]
 if($v){
  $hwnd=[IsolatedViewer]::Find($v.Name,$v.Pid)
  if($hwnd){$null=[IsolatedViewer]::SendOn($v.Name,$hwnd,0x10,0,0)}
  $p=Get-Process -Id $v.Pid -ErrorAction SilentlyContinue
  if($p -and -not $p.WaitForExit(10000)){throw 'Owned client failed to close'}
  $v.Dispose();$viewers.Remove($i)
 }
}
function Key([int]$i,[int]$vk,[int]$scan,[bool]$down){
 $flags=if($down){1L}else{0xc0000001L}
 $null=[IsolatedViewer]::SendOn($viewers[$i].Name,$windows[$i],$(if($down){0x100}else{0x101}),$vk,($flags -bor ($scan -shl 16)))
}
function NativeStates {
 $g="@((Get-Content C:\AnyRemoteLab\session-demo-v11\fixture.json -Raw|ConvertFrom-Json),(Get-Content C:\AnyRemoteLab\artifacts\multi-dpi-second.json -Raw|ConvertFrom-Json))|ConvertTo-Json -Depth 15 -Compress"
 $r=& "$PSScriptRoot/Invoke-LabVmRequest.ps1" -Action guestInvoke -Arguments @{script=$g} -TimeoutSeconds 30
 @($r.output|ConvertFrom-Json)
}
try{
 StartClient 0 100 'first-100'
 StartClient 1 150 'second-150'
 $states=NativeStates
 if(($states.dpi -join ',') -ne '96,144'){throw 'Native APP DPIs differ from the clients'}
 $checks+=@(@{case='simultaneous-100-150';apps=$states;passed=$true})
 foreach($i in 0..1){
  $before=State $i
  $null=[IsolatedViewer]::ClickOn($viewers[$i].Name,$windows[$i],100,180)
  $null=[IsolatedViewer]::FocusOn($viewers[$i].Name,$viewers[$i].Pid,$windows[$i])
  Key $i 0x11 0x1d $true;Key $i 0x41 0x1e $true;Key $i 0x41 0x1e $false;Key $i 0x11 0x1d $false
  $vk=if($i -eq 0){0x41}else{0x42};$scan=if($i -eq 0){0x1e}else{0x30}
  Key $i $vk $scan $true;Key $i $vk $scan $false
  $null=WaitState $i {param($s)$s.input_accepted -ge $before.input_accepted+9 -and $s.viewport_ready}
 }
 $states=NativeStates
 if($states[0].text -cne 'a' -or $states[1].text -cne 'b'){throw 'Text input did not reach the two independent APPs'}
 $checks+=@(@{case='native-input-on-both-displays';apps=$states;passed=$true})
 CloseClient 0
 $remaining=State 1
 if(-not $remaining.viewport_ready -or $remaining.geometry.actual_dpi -ne 144){throw 'Other client was disturbed by disconnect'}
 StartClient 0 200 'first-200'
 $states=NativeStates
 if(($states.dpi -join ',') -ne '192,144' -or $states[1].text -cne 'b'){throw 'Independent DPI reconnect changed the other APP'}
 $checks+=@(@{case='reconnect-first-at-200-other-remains-150';apps=$states;passed=$true})
 foreach($command in @(0xf030,0xf120,0xf020,0xf120)){
  $expected=if($command -eq 0xf030){'maximized'}elseif($command -eq 0xf020){'minimized'}else{'normal'}
  $null=[IsolatedViewer]::SendOn($viewers[0].Name,$windows[0],0x112,$command,0)
  $null=WaitState 0 {param($s)$s.window.mode -eq $expected -and ($expected -eq 'minimized' -or $s.viewport_ready)}
  if((State 1).geometry.actual_dpi -ne 144){throw 'Window state command altered other APP DPI'}
 }
 $checks+=@(@{case='window-state-isolated';passed=$true})
}catch{$failure=$_.ToString()}finally{
 foreach($i in @(0,1)){try{CloseClient $i}catch{$cleanup+=@($_.ToString())}}
}
$result=@{passed=($null -eq $failure -and $cleanup.Count -eq 0);cases=$checks;failure=$failure;cleanup_errors=$cleanup}
$result|ConvertTo-Json -Depth 25|Set-Content "$Out/results.json"
$result
if(-not$result.passed){throw 'Independent DPI client validation failed; inspect results.json'}
