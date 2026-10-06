#Requires -Version 7.0
param([Parameter(Mandatory)][string]$Fixture,[Parameter(Mandatory)][string]$Out,[string]$BinaryDirectory=(Join-Path (Split-Path $PSScriptRoot -Parent) 'target/quic-demo/release'))
$ErrorActionPreference='Stop'
$f=Get-Content $Fixture -Raw|ConvertFrom-Json
$repo=Split-Path $PSScriptRoot -Parent
$id=[Guid]::NewGuid().ToString('N')
foreach($entry in @(@{source='examples/privileged_input_probe.exe';leaf="input-probe-$id.exe"},@{source='anyremote-input-helper.exe';leaf="lease-helper-$id.exe"})){
 $entry.hash=(Get-FileHash (Join-Path $BinaryDirectory $entry.source)).Hash
 Copy-Item (Join-Path $BinaryDirectory $entry.source) (Join-Path $repo "artifacts/lab-vm/exchange/files/$($entry.leaf)")
 $null=& "$PSScriptRoot/Invoke-LabVmRequest.ps1" -Action copyToGuest -Arguments @{hostFile=$entry.leaf;guestPath="C:\AnyRemoteLab\scripts\$($entry.leaf)"}
 if($entry.source-like'examples/*'){$probe=$entry}else{$helper=$entry}
}
$start=@'
$dir=Join-Path $env:LOCALAPPDATA 'AnyRemoteLease-__ID__';$null=New-Item -ItemType Directory $dir
$exe='C:\AnyRemoteLab\scripts\__PROBE__';if((Get-FileHash $exe).Hash-cne'__HASH__'){throw 'Probe hash mismatch'}
$p=Start-Process $exe -ArgumentList ('--pipe "\\.\pipe\AnyRemote.Input.__ID__" --out "'+$dir+'\probe.json"') -WindowStyle Hidden -PassThru
@{pid=$p.Id;exe=$exe;out=$dir}
'@
$p=& "$PSScriptRoot/Invoke-LabInteractiveTask.ps1" -Script $start.Replace('__ID__',$id).Replace('__PROBE__',$probe.leaf).Replace('__HASH__',$probe.hash)
$finish=@'
. C:\AnyRemoteLab\scripts\thirdparty-window-diagnostics-v2.ps1
$out='__OUT__';$ready=$out+'\probe.json'
$watch=[IO.FileSystemWatcher]::new($out);$watch.EnableRaisingEvents=$true
$exe='C:\AnyRemoteLab\scripts\__HELPER__';if((Get-FileHash $exe).Hash-cne'__HASH__'){throw 'Helper hash mismatch'}
# The fixture's OPEN message activates its High native editor in this VM only.
[void][LabWindows]::PostMessageW([IntPtr]__CHILD__,0x8033,[IntPtr]::Zero,[IntPtr]::Zero)
$helperProcess=Start-Process $exe -ArgumentList ('--pipe "\\.\pipe\AnyRemote.Input.__ID__" --client-pid __CLIENT__ --root-pid __PID__ --root-hwnd __ROOT__ --out "'+$out+'\helper.json"') -WindowStyle Hidden -PassThru
try{
 $end=[DateTime]::UtcNow.AddSeconds(20)
 while(-not(Test-Path $ready)){
  if(Test-Path ($out+'\probe.error.json')){throw (Get-Content ($out+'\probe.error.json') -Raw)}
  $left=[int]($end-[DateTime]::UtcNow).TotalMilliseconds;if($left-le0){throw 'Probe did not hold Control'}
  $null=$watch.WaitForChanged([IO.WatcherChangeTypes]::All,$left)
 }
 $before=[int][LabWindows]::GetAsyncKeyState(0x11)
 $client=Get-Process -Id __CLIENT__;if($client.Path-cne'__CLIENTEXE__'){throw 'Probe PID reused'}
 $client.Kill();$client.WaitForExit()
 if(-not$helperProcess.WaitForExit(10000)){throw 'Helper did not stop after client crash'}
 # SendInput acknowledges insertion, not dispatch of both surrogate WM_CHARs.
 # Wait for the independent APP oracle's complete text through native file events.
 $state='__CHILDSTATE__';$oracle=[IO.FileSystemWatcher]::new((Split-Path $state));$oracle.EnableRaisingEvents=$true
 try{
  $end=[DateTime]::UtcNow.AddSeconds(15)
  while($true){
   $text=(Get-Content $state -Raw|ConvertFrom-Json).text
   if($text-ceq'中文🙂'){break}
   $left=[int]($end-[DateTime]::UtcNow).TotalMilliseconds;if($left-le0){throw 'Complete Unicode text was not received by APP'}
   $null=$oracle.WaitForChanged([IO.WatcherChangeTypes]::All,$left)
  }
 }finally{$oracle.Dispose()}
 @{probe=(Get-Content $ready -Raw|ConvertFrom-Json);helper=(Get-Content ($out+'\helper.json') -Raw|ConvertFrom-Json);before=$before;after=[int][LabWindows]::GetAsyncKeyState(0x11);text=$text}
}finally{$watch.Dispose()}
'@
$finish=$finish.Replace('__OUT__',$p.out).Replace('__HELPER__',$helper.leaf).Replace('__HASH__',$helper.hash).Replace('__ID__',$id).Replace('__CLIENT__',[string]$p.pid).Replace('__CLIENTEXE__',$p.exe).Replace('__PID__',[string]$f.pid).Replace('__ROOT__',[string]$f.window.Hwnd).Replace('__CHILD__',[string]$f.child.state.hwnd)
$finish=$finish.Replace('__CHILDSTATE__',$f.child.state_file)
$result=& "$PSScriptRoot/Invoke-LabInteractiveTask.ps1" -Script $finish -Elevated -TimeoutSeconds 45
$result|ConvertTo-Json -Depth 12|Set-Content $Out
if($result.before-ge0-or$result.after-lt0-or$result.helper.cleanup_released-ne1-or$result.helper.pending_releases-ne0-or$result.helper.error){throw 'Privileged input crash cleanup failed; inspect report'}
if($result.text-cne'中文🙂'){throw 'Unicode text did not reach the High editor'}
$result
