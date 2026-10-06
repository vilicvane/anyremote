#Requires -Version 7.0
param(
 [Parameter(Mandatory)][string]$Binary,
 [Parameter(Mandatory)][string]$Out,
 [string]$NetworkRecord,
 [ValidateRange(1,64)][int]$Samples=12,
 [int[][]]$Sizes=@(@(1600,1000),@(3840,1956)),
 [int[]]$InputPoint=@(300,250),
 [string]$ClientArguments=''
)
# Dedicated video-latency-fixture.html only. Never activates the host desktop.
# The oracle measures committed input to DirectComposition submission of the
# matching pixels. It excludes monitor scanout and physical keyboard/IME time.
$ErrorActionPreference='Stop'
. "$PSScriptRoot/LabEnvironment.ps1"
. "$PSScriptRoot/LabNetworkArguments.ps1"
$lab=Get-LabConfiguration
. "$PSScriptRoot/LabIsolatedClient.ps1"
$repo=Split-Path $PSScriptRoot
if(Test-Path $Out){throw 'Fresh evidence directory required'}
$Out=(New-Item -ItemType Directory $Out).FullName
$args=(Get-LabClientTransportArguments $NetworkRecord)+' --out "'+$Out+'" --enable-diagnostic-commit --frameless'
$args+=' --diagnostic-pixel-samples '+$ClientArguments
$viewer=[IsolatedViewer]::new((Resolve-Path $Binary),$args,$repo)
$h=0
$records=[Collections.Generic.List[object]]::new()
function ReadShared([string]$path){
 $f=[IO.File]::Open($path,'Open','Read',([IO.FileShare]::ReadWrite -bor [IO.FileShare]::Delete))
 $r=[IO.StreamReader]::new($f);try{$r.ReadToEnd()}finally{$r.Dispose()}
}
function State {ReadShared "$Out/client-status.json"|ConvertFrom-Json}
function WaitFor([scriptblock]$predicate){
 $watch=[IO.FileSystemWatcher]::new($Out);$watch.EnableRaisingEvents=$true
 $deadline=[DateTime]::UtcNow.AddSeconds(30)
 try{while($true){
  $result=& $predicate;if($result){return $result}
  $left=[int]($deadline-[DateTime]::UtcNow).TotalMilliseconds
  if($left-le0){
   $state=State
   if($state.window.title -like '*AnyRemote video latency - Native*'){
    $script=@'
Add-Type -TypeDefinition 'using System;using System.Runtime.InteropServices;using System.Text;public class NativeOracle { [DllImport("user32.dll",CharSet=CharSet.Unicode)]public static extern IntPtr GetProp(IntPtr h,string n); [DllImport("user32.dll")]public static extern IntPtr GetDlgItem(IntPtr h,int id); [DllImport("user32.dll",CharSet=CharSet.Unicode)]public static extern IntPtr SendMessage(IntPtr h,uint m,IntPtr w,StringBuilder b); }'
$h=[IntPtr]__HWND__;$beforeUnits=[NativeOracle]::GetProp($h,'AnyRemotePaintedUnits').ToInt64()-1;$beforePixel=[NativeOracle]::GetProp($h,'AnyRemotePaintedPixel').ToInt64()-1;$e=[NativeOracle]::GetDlgItem($h,100);$b=[Text.StringBuilder]::new(2048);$null=[NativeOracle]::SendMessage($e,13,[IntPtr]2048,$b)
@{units=$b.Length;before_units=$beforeUnits;before_pixel=$beforePixel;painted_units=[NativeOracle]::GetProp($h,'AnyRemotePaintedUnits').ToInt64()-1;painted_pixel=[NativeOracle]::GetProp($h,'AnyRemotePaintedPixel').ToInt64()-1}
'@
    try { & "$PSScriptRoot/Invoke-LabInteractiveTask.ps1" -Script $script.Replace('__HWND__',[string]$state.source_hwnd)|ConvertTo-Json|Set-Content "$Out/source-paint-diagnostic.json" } catch { $_.Exception.Message | Set-Content "$Out/source-paint-diagnostic-error.txt" }
   }
    $state|ConvertTo-Json -Depth 12|Set-Content "$Out/timeout-state.json"
    throw "Video latency observation timed out: $predicate"
  }
  $null=$watch.WaitForChanged([IO.WatcherChangeTypes]::All,$left)
 }}finally{$watch.Dispose()}
}
function Diagnostic([string]$action,[string]$id,[string]$text=''){
 $s=State
 $data=@{action=$action;source_pid=$s.source_pid;source_hwnd=$s.source_hwnd;commit_id=$id;utf16=@($text.ToCharArray()|ForEach-Object{[int]$_})}|ConvertTo-Json -Compress
 if([IsolatedViewer]::ImeOn($viewer.Name,$viewer.Pid,$h,$data)-ne1){throw "Diagnostic $action was refused"}
}
function MatchesPixels($paint,[bool]$black){
 if($paint.pixel_samples){
  if($paint.pixel_samples.Count-ne9){throw 'Incomplete sampled pixel evidence'}
  $i=0
  foreach($dy in @(-8,0,8)){foreach($dx in @(-8,0,8)){
   $p=$paint.pixel_samples[$i++]
   if($p.x-ne([int][Math]::Floor($paint.width/2)+$dx)-or$p.y-ne([int][Math]::Floor($paint.height/2)+$dy)-or$p.bgra.Count-ne4){throw 'Incorrect sampled pixel coordinates'}
   if($p.bgra[3]-ne255){return $false}
   foreach($c in $p.bgra[0..2]){if(($black-and$c-gt12)-or(-not$black-and$c-lt243)){return $false}}
  }}
  return $true
 }
 if(-not $paint.image -or -not(Test-Path "$Out/$($paint.image)")){return $false}
 $f=[IO.File]::OpenRead("$Out/$($paint.image)")
 try{
  if($f.Length-ne([long]$paint.width*$paint.height*4)){throw 'Incomplete pixel evidence'}
  $b=[byte[]]::new(4)
  foreach($dy in @(-8,0,8)){foreach($dx in @(-8,0,8)){
   $x=[int]($paint.width/2)+$dx;$y=[int]($paint.height/2)+$dy
   $null=$f.Seek(([long]$y*$paint.width+$x)*4,'Begin');$f.ReadExactly($b)
   if($b[3]-ne255){return $false}
   foreach($c in $b[0..2]){if(($black-and$c-gt12)-or(-not$black-and$c-lt243)){return $false}}
  }}
  return $true
 }finally{$f.Dispose()}
}
function CommitAndObserve([string]$action,[string]$text,[bool]$black){
 $id=[guid]::NewGuid().ToString('N')
 Diagnostic $action $id $text
 $answer=WaitFor {
  if(-not(Test-Path "$Out/client-trace.jsonl")){return}
  $lines=(ReadShared "$Out/client-trace.jsonl").Split("`n")
  $events=@($lines|Select-Object -SkipLast 1|Where-Object{$_}|ForEach-Object{$_|ConvertFrom-Json})
  $commit=$events|Where-Object{ $_.event-eq'commit_enqueue'-and$_.commit_id-eq$id }|Select-Object -First 1
  if(-not $commit){return}
  if(-not $commit.accepted){throw 'Commit rejected'}
  $ack=$events|Where-Object{$_.event-eq'input_ack'-and$_.commit_ids-contains$id}|Select-Object -First 1
  if(-not$ack){return}
  if(@($ack.accepted|Where-Object{-not$_.accepted}).Count){throw 'Remote commit rejected'}
  foreach($paint in @($events|Where-Object{$_.event-eq'frame_painted'-and$_.commit_id-eq$id}|Sort-Object t_us)){
   if($paint.image_dropped-or$paint.image_error-or$paint.evidence_dropped_before-gt$commit.evidence_dropped_start){throw 'Pixel evidence lost'}
   if(MatchesPixels $paint $black){return @{commit_id=$id;passed=$true;input_to_present_ms=($paint.t_us-$commit.entry_us)/1000;submission_latency=$paint.submission_latency;frame_id=$paint.frame_id;width=$paint.width;height=$paint.height;paint_us=$paint.paint_duration_us;image=$paint.image;pixel_samples=$paint.pixel_samples}}
  }
 }
 Diagnostic finish $id
 return $answer
}
try{
 $null=WaitFor {if(Test-Path "$Out/client-status.json"){$s=State;if($s.connected-and$s.viewport_ready-and$s.window.title-like'*AnyRemote video latency*'){$s}}}
 $h=[IsolatedViewer]::Find($viewer.Name,$viewer.Pid)
 foreach($size in $Sizes){
  $frame=[IsolatedViewer]::FrameOn($viewer.Name,$viewer.Pid,$h)
  $width=$size[0]+($frame.Window.Right-$frame.Window.Left)-$frame.Client.Right
  $height=$size[1]+[int](78*$frame.Dpi/96)+($frame.Window.Bottom-$frame.Window.Top)-$frame.Client.Bottom
  $null=[IsolatedViewer]::ResizeOn($viewer.Name,$viewer.Pid,$h,$width,$height)
  $null=WaitFor {$s=State;if($s.viewport_ready-and$s.viewport.physical_width-eq$size[0]-and$s.geometry.applied_viewport_request_generation-ge$s.viewport.request_generation){$s}}
  $beforeClick=State
  $null=[IsolatedViewer]::ClickOn($viewer.Name,$h,$InputPoint[0],$InputPoint[1])
  $null=WaitFor {$s=State;if($s.input_accepted-ge($beforeClick.input_accepted+2)-and$s.pointer_state.gesture_id-gt$beforeClick.pointer_state.gesture_id-and-not$s.pointer_state.held-and$s.viewport_ready-and$s.keyboard_client.synchronized-and-not$s.keyboard_client.reset_pending){$s}}
  $null=CommitAndObserve clear '' $false
  for($i=1;$i-le$Samples;$i++){
   $result=CommitAndObserve commit 'x' (($i%2)-eq1)
   $records.Add($result)
  }
 }
}finally{
 $records|ConvertTo-Json -Depth 5|Set-Content "$Out/results.json"
 if(-not$h){$h=[IsolatedViewer]::Find($viewer.Name,$viewer.Pid)}
 if($h){$null=[IsolatedViewer]::SendOn($viewer.Name,$h,0x10,0,0)}
 $p=Get-Process -Id $viewer.Pid -ErrorAction SilentlyContinue
 if($p-and-not$p.WaitForExit(10000)){throw 'Latency client did not exit'}
 $viewer.Dispose()
}
$records|Group-Object width|ForEach-Object{
 $values=@($_.Group.input_to_present_ms|Sort-Object)
 $middle=[int][Math]::Floor($values.Count/2)
 $median=if($values.Count%2){$values[$middle]}else{($values[$middle-1]+$values[$middle])/2}
 [pscustomobject]@{width=$_.Name;samples=$values.Count;median_ms=$median;p95_ms=$values[[int][Math]::Ceiling($values.Count*0.95)-1];maximum_ms=$values[-1]}
}
