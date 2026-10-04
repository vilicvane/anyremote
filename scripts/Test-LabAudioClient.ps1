#Requires -Version 7.0
param(
 [Parameter(Mandatory)][string]$ApplicationRecord,
 [Parameter(Mandatory)][string]$Out,
 [string]$Binary=(Join-Path (Split-Path $PSScriptRoot) 'target/release/anyremote-app-client.exe')
)
# Real VM -> Hyper-V socket -> hidden host client -> WASAPI process-loopback.
# Never switches the host desktop or sends host keyboard/mouse input.
$ErrorActionPreference='Stop'
. "$PSScriptRoot/LabIsolatedClient.ps1"
$repo=Split-Path $PSScriptRoot
$app=Get-Content $ApplicationRecord -Raw|ConvertFrom-Json
if(Test-Path $Out){throw 'Fresh test output required'}
$Out=(New-Item -ItemType Directory $Out).FullName
$args='--vm 027e6e7d-f556-4fe7-8f75-f117f18c4428 --service b8f17f92-eba9-4ed8-871f-93601ed34276 --token-file "'+$repo+'\artifacts\app-demo-20261001-01\session-token.txt" --out "'+$Out+'\client" --frameless'
$viewer=[IsolatedViewer]::new((Resolve-Path $Binary),$args,$repo)
$h=0;$capture=$null;$results=[Collections.Generic.List[object]]::new()
function State { Get-Content "$Out/client/client-status.json" -Raw|ConvertFrom-Json }
function WaitReady {
 $w=[IO.FileSystemWatcher]::new($Out);$w.IncludeSubdirectories=$true;$w.EnableRaisingEvents=$true;$deadline=[DateTime]::UtcNow.AddSeconds(20)
 try { while($true){
  if(Test-Path "$Out/client/client-status.json"){$s=State;if($s.connected -and $s.viewport_ready -and $null-eq$s.viewport_failed_generation -and $s.geometry.applied_viewport_request_generation-ge$s.viewport.request_generation -and $s.audio.source[0]-eq$app.pid -and $s.audio.status-eq'ready (PCM)'){return $s}}
  $left=[int]($deadline-[DateTime]::UtcNow).TotalMilliseconds
  if($left-le0){throw ('Audio client readiness deadline: '+($s|ConvertTo-Json -Depth 5 -Compress))}
  $null=$w.WaitForChanged([IO.WatcherChangeTypes]::All,$left)
 }}finally{$w.Dispose()}
}
function ToggleMute {
 $f=[IsolatedViewer]::FrameOn($viewer.Name,$viewer.Pid,$h)
 $null=[IsolatedViewer]::ClickOn($viewer.Name,$h,($f.Client.Right-[int](170*$f.Dpi/96)),($f.Client.Bottom-[int](35*$f.Dpi/96)))
}
function Listen([string]$name,[bool]$expectSound,[bool]$play) {
 $dir="$Out/$name";$gateName='Local\AnyRemotePlayback-'+[guid]::NewGuid().ToString('N')
 $gate=[Threading.EventWaitHandle]::new($false,[Threading.EventResetMode]::ManualReset,$gateName)
 try {
  $script:capture=Start-Process "$repo/target/release/examples/audio_probe.exe" -ArgumentList ('capture --pid '+$viewer.Pid+' --seconds 4 --out "'+$dir+'" --signal-event '+$gateName) -WindowStyle Hidden -PassThru -RedirectStandardOutput "$Out/$name.json" -RedirectStandardError "$Out/$name.err"
  if(-not $gate.WaitOne(15000)){throw 'Playback capture readiness deadline'}
  if($play){
   # Coordinates are from the fixed local fixture at 100% browser zoom,
   # including the full Edge toolbar, scaled by the negotiated source DPI.
   $ready=WaitReady
   $dpi=$ready.geometry.actual_dpi
   $null=[IsolatedViewer]::ClickOn($viewer.Name,$h,[int](200*$dpi/96),[int](220*$dpi/96))
  }
  if(-not $capture.WaitForExit(10000)){throw 'Capture did not finish'}
  if($capture.ExitCode-ne0){throw (Get-Content "$Out/$name.err" -Raw)}
  $summary=Get-Content "$dir/summary.json" -Raw|ConvertFrom-Json
  $passed=if($expectSound){$summary.peak_i16-gt100}else{$summary.peak_i16-le2}
  $results.Add(@{case=$name;passed=$passed;expected_sound=$expectSound;capture=$summary;client=(State).audio})
  $results|ConvertTo-Json -Depth 7|Set-Content "$Out/results.json"
  if(-not $passed){throw "Unexpected audio in case $name"}
 }finally{$gate.Dispose();if($capture -and -not $capture.HasExited){$capture.Kill();$capture.WaitForExit()}}
}
try {
 $null=WaitReady
 $h=[IsolatedViewer]::Find($viewer.Name,$viewer.Pid)
 if(-not $h){throw 'Hidden client window missing'}
 Listen 'audible' $true $true
 ToggleMute
 Listen 'muted' $false $true
 ToggleMute
 Listen 'unmuted-no-backlog' $false $false
 Listen 'unmuted' $true $true
}finally{
 if(-not $h){$h=[IsolatedViewer]::Find($viewer.Name,$viewer.Pid)}
 if($h){$null=[IsolatedViewer]::SendOn($viewer.Name,$h,0x10,0,0)}
 $p=Get-Process -Id $viewer.Pid -ErrorAction SilentlyContinue
 if($p -and -not $p.WaitForExit(15000)){throw 'Audio client failed to stop after disconnect'}
 $viewer.Dispose()
}
$results|Select-Object case,passed,@{n='peak';e={$_.capture.peak_i16}}
