#Requires -Version 7.0
param(
 [Parameter(Mandatory)][string]$Binary,
 [Parameter(Mandatory)][string]$TokenFile,
 [Parameter(Mandatory)][string]$Out,
 [string]$IsolatedTools = "$PSScriptRoot/../LabIsolatedClient.ps1"
)
# Reads native IMM placement before composition, on a never-activated VM desktop.
# The recorder supplies deterministic remote carets; this does not inspect the
# actual system candidate popup or claim real APP/physical monitor coverage.
$ErrorActionPreference='Stop'
if($env:COMPUTERNAME -ne 'ANYREMOTE-LAB'){throw 'Dedicated VM only'}
if(Test-Path -LiteralPath $Out){throw 'Use a fresh output directory'}
. $IsolatedTools
$null=New-Item -ItemType Directory -Path $Out
$results=[Collections.Generic.List[object]]::new()
function ReadShared([string]$path){
 $f=[IO.File]::Open($path,'Open','Read',([IO.FileShare]::ReadWrite -bor [IO.FileShare]::Delete))
 try{$r=[IO.StreamReader]::new($f);$r.ReadToEnd()}finally{if($r){$r.Dispose()}else{$f.Dispose()}}
}
function WaitFile([string]$leaf,[scriptblock]$condition){
 $w=[IO.FileSystemWatcher]::new($Out,$leaf);$w.EnableRaisingEvents=$true
 $deadline=[DateTime]::UtcNow.AddSeconds(8)
 try{
  while($true){
   $path=Join-Path $Out $leaf
   if(Test-Path -LiteralPath $path){$v=& $condition (ReadShared $path);if($null -ne $v){return $v}}
   $left=[int]($deadline-[DateTime]::UtcNow).TotalMilliseconds
   if($left -le 0){throw "Condition expired: $leaf"}
   $null=$w.WaitForChanged([IO.WatcherChangeTypes]::All,$left)
  }
 }finally{$w.Dispose()}
}
function State{(ReadShared (Join-Path $Out 'client-status.json'))|ConvertFrom-Json}
function Probe([string]$name){
 $s=State;$id=[Guid]::NewGuid().ToString('N')
 $json=@{action='ime_position_probe';commit_id=$id;source_pid=$s.source_pid;source_hwnd=$s.source_hwnd;utf16=@()}|ConvertTo-Json -Compress
 if([IsolatedViewer]::ImeOn($viewer.Name,$viewer.Pid,$h,$json) -ne 1){throw 'Probe rejected'}
 $e=WaitFile 'client-trace.jsonl' {param($raw)
  # Ignore a trailing partial telemetry line while its writer is active.
  foreach($line in ($raw -split "`n")){try{$v=$line|ConvertFrom-Json -ErrorAction Stop}catch{continue};if($v.commit_id -eq $id){return $v}}
 }
 $ok=$e.focused -and -not $e.composing -and $e.source -eq 'remote_caret' -and $e.candidate_ok -and $e.composition_ok -and $e.candidate_style -eq 128 -and $e.composition_style -eq 2 -and (($e.candidate_area -join ',') -ceq ($e.expected -join ',')) -and (($e.composition_point -join ',') -ceq ($e.expected[0..1] -join ','))
 $results.Add(@{case=$name;passed=[bool]$ok;data=$e})
 $results|ConvertTo-Json -Depth 12|Set-Content (Join-Path $Out 'results.json')
 if(-not $ok){throw "Stale native IME position: $name"}
 $e
}
function ClickField([bool]$second){
 # Keep an aspect-correct image large enough to hit these fixture coordinates.
 $size=[IsolatedViewer]::ClientOn($viewer.Name,$h)
 $dpi=[IsolatedViewer]::GetDpiForWindow([IntPtr]$h)
 $imageHeight=$size.Bottom-[int](54*$dpi/96)
 # The image is fitted into the client area above the status bar.
 $scale=[Math]::Min($size.Right/800.0,$imageHeight/500.0)
 $x=[int](($size.Right-800*$scale)/2+250*$scale)
 $y=[int](($imageHeight-500*$scale)/2+$(if($second){300}else{120})*$scale)
 $null=[IsolatedViewer]::ClickOn($viewer.Name,$h,$x,$y)
 $expectedX=if($second){240}else{40}
 $null=WaitFile 'client-status.json' {param($raw) $s=$raw|ConvertFrom-Json;if($s.caret.x -eq $expectedX){$s}}
}
$args='--vm 027e6e7d-f556-4fe7-8f75-f117f18c4428 --service b8f17f92-eba9-4ed8-871f-93601ed34276 --token-file "'+$TokenFile+'" --out "'+$Out+'" --lab-ime-record --enable-diagnostic-commit'
$viewer=[IsolatedViewer]::new($Binary,$args,(Split-Path $Binary))
$h=0
try{
 $null=WaitFile 'client-status.json' {param($raw) $s=$raw|ConvertFrom-Json;if($s.connected -and $s.caret){$s}}
 $h=[IsolatedViewer]::Find($viewer.Name,$viewer.Pid)
 if(-not $h){throw 'Recorder window missing'}
 $null=[IsolatedViewer]::FocusOn($viewer.Name,$viewer.Pid,$h)
 $null=Probe 'initial-focus-before-composition'
 ClickField $true
 $null=Probe 'different-field-before-first-composition'
 ClickField $false
 $null=Probe 'return-to-first-field-before-composition'
 $null=[IsolatedViewer]::ResizeOn($viewer.Name,$viewer.Pid,$h,1200,850)
 $null=Probe 'resize-before-composition'
 $before=Probe 'before-window-move'
 $null=[IsolatedViewer]::MoveOn($viewer.Name,$viewer.Pid,$h,80,100)
 $after=Probe 'move-before-composition'
 if(($after.client_origin -join ',') -eq ($before.client_origin -join ',')){throw 'Move did not change the screen origin'}
 foreach($dpi in @(96,144,192)){
  $null=[IsolatedViewer]::DpiOn($viewer.Name,$viewer.Pid,$h,$dpi)
  $null=Probe "dpi-message-$dpi-before-composition"
 }
 $null=[IsolatedViewer]::FocusOn($viewer.Name,$viewer.Pid,$h,$false)
 $null=[IsolatedViewer]::FocusOn($viewer.Name,$viewer.Pid,$h)
 $null=Probe 'refocus-before-composition'
 $results
}finally{
 if($h){$null=[IsolatedViewer]::SendOn($viewer.Name,$h,0x10,0,0)}
 $process=Get-Process -Id $viewer.Pid -ErrorAction SilentlyContinue
 if($process -and -not $process.WaitForExit(5000)){throw 'Hidden recorder did not exit'}
 $viewer.Dispose()
}
