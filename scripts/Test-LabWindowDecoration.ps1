#Requires -Version 7.0
param([string]$NetworkRecord,
 [string]$Binary=(Join-Path (Split-Path $PSScriptRoot) 'target/release/anyremote-app-client.exe'),
 [Parameter(Mandatory)][string]$Out
)
# Real remote APP connection, with all host window actions on an inactive desktop.
$ErrorActionPreference='Stop'
. "$PSScriptRoot/LabEnvironment.ps1"
. "$PSScriptRoot/LabNetworkArguments.ps1"
$lab=Get-LabConfiguration
. "$PSScriptRoot/LabIsolatedClient.ps1"
if(Test-Path $Out){throw 'Use a fresh result directory'}
$null=New-Item -ItemType Directory $Out
$Out=(Resolve-Path $Out).Path
$repo=Split-Path $PSScriptRoot
$args=(Get-LabClientTransportArguments $NetworkRecord)+' --out "'+$Out+'" --enable-diagnostic-commit'
$viewer=[IsolatedViewer]::new((Resolve-Path $Binary),$args,$repo)
$records=[Collections.Generic.List[object]]::new();$h=0
function ReadState {
 $f=[IO.File]::Open((Join-Path $Out 'client-status.json'),'Open','Read',([IO.FileShare]::ReadWrite -bor [IO.FileShare]::Delete))
 $r=[IO.StreamReader]::new($f)
 try{$r.ReadToEnd()|ConvertFrom-Json}finally{$r.Dispose()}
}
function WaitState([scriptblock]$condition){
 $w=[IO.FileSystemWatcher]::new($Out,'client-status.json');$w.EnableRaisingEvents=$true;$end=[DateTime]::UtcNow.AddSeconds(15)
 try {while($true){if(Test-Path (Join-Path $Out 'client-status.json')){$s=ReadState;if(& $condition $s){return $s}};$left=[int]($end-[DateTime]::UtcNow).TotalMilliseconds;if($left-le0){throw ('State deadline: '+($s|ConvertTo-Json -Depth 4 -Compress))};$null=$w.WaitForChanged([IO.WatcherChangeTypes]::All,$left)}}finally{$w.Dispose()}
}
function Frame{[IsolatedViewer]::FrameOn($viewer.Name,$viewer.Pid,$h)}
function Check([bool]$condition,[string]$detail){if(-not $condition){throw $detail}}
function Save([string]$name,$data){$records.Add(@{case=$name;passed=$true;data=$data});$records|ConvertTo-Json -Depth 12|Set-Content (Join-Path $Out 'results.json')}
function Toggle([bool]$hidden){
 $a=Frame;$dpi=(ReadState).viewport.client_dpi
 $null=[IsolatedViewer]::ClickOn($viewer.Name,$h,($a.Client.Right-[int](60*$dpi/96)),($a.Client.Bottom-[int](35*$dpi/96)))
 $b=Frame
 Check (($a.Client|ConvertTo-Json -Compress)-eq($b.Client|ConvertTo-Json -Compress)) 'Caption toggle changed client dimensions'
 Check ($a.ClientX-eq$b.ClientX -and $a.ClientY-eq$b.ClientY) 'Caption toggle moved the image'
 Check (($b.Style-band 0xc40000)-eq0xc40000) 'Caption toggle removed native frame styles'
 if($hidden){
  Check (($b.ClientY-$b.Window.Top)-eq1) 'Custom title lost its physical top border'
  $point=[IsolatedViewer]::PointOn($viewer.Name,$h,0,0)
  Check ([IsolatedViewer]::SendOn($viewer.Name,$h,0x84,0,$point)-eq1) 'First image pixel became nonclient'
  $point=[IsolatedViewer]::PointOn($viewer.Name,$h,20,-1)
  Check ([IsolatedViewer]::SendOn($viewer.Name,$h,0x84,0,$point)-eq12) 'Top border cannot resize'
 }
 Save "caption-hidden-$hidden" $b
}
try {
 $initial=WaitState {param($s) $s.connected -and $s.viewport_ready -and $s.frames_received-gt0 -and $null-eq$s.viewport_failed_generation -and $s.geometry.actual_dpi-eq$s.viewport.client_dpi -and $s.geometry.applied_viewport_request_generation-ge$s.viewport.request_generation}
 $h=[IsolatedViewer]::Find($viewer.Name,$viewer.Pid)
 Check ($h-ne0) 'Client root missing'
 Save 'connected' @{geometry=$initial.geometry;window=$initial.window}
 Toggle $true
 foreach($mode in @(@('maximized',0xF030),@('normal',0xF120),@('minimized',0xF020),@('normal',0xF120))){
  $null=[IsolatedViewer]::SendOn($viewer.Name,$h,0x112,$mode[1],0)
  $v=WaitState {param($s) $s.window.mode-eq$mode[0] -and ($mode[0]-eq'minimized' -or $s.viewport_ready)}
  Check ([IsolatedViewer]::ModeOn($viewer.Name,$h)-eq$mode[0]) 'Local and remote window states differ'
  Save ('hidden-'+$mode[0]+'-'+$records.Count) @{frame=(Frame);geometry=$v.geometry}
 }
 foreach($dpi in @(96,144,192)){
  $null=[IsolatedViewer]::DpiOn($viewer.Name,$viewer.Pid,$h,$dpi)
  $v=WaitState {param($s) $s.viewport.client_dpi-eq$dpi -and $s.geometry.actual_dpi-eq$dpi -and $s.viewport_ready}
  Save "hidden-dpi-$dpi" $v.geometry
 }
 Toggle $false
 $v=ReadState
 Check ($v.input_rejected-eq$initial.input_rejected -and $v.input_dropped-eq$initial.input_dropped) 'Window operations rejected input'
}catch{
 $records.Add(@{case='failure';passed=$false;error=$_.ToString()})
 $records|ConvertTo-Json -Depth 12|Set-Content (Join-Path $Out 'results.json')
 throw
}finally{
 if($h){$null=[IsolatedViewer]::SendOn($viewer.Name,$h,0x10,0,0)}
 $p=Get-Process -Id $viewer.Pid -ErrorAction SilentlyContinue
 if($p -and -not $p.WaitForExit(5000)){throw 'Hidden client did not exit'}
 $viewer.Dispose()
}
$trace=@(Get-Content (Join-Path $Out 'client-trace.jsonl')|ForEach-Object{$_|ConvertFrom-Json})
Check (@($trace|Where-Object event -eq 'composition_error').Count-eq0) 'DWM presentation failed'
Check (@($trace|Where-Object event -eq 'frame_painted').Count-gt0) 'No image was presented'
$records|Select-Object case,passed
