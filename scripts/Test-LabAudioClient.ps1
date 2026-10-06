#Requires -Version 7.0
param([string]$NetworkRecord,
 [Parameter(Mandatory)][string]$ApplicationRecord,
 [Parameter(Mandatory)][string]$Out,
 [string]$Binary=(Join-Path (Split-Path $PSScriptRoot) 'target/release/anyremote-app-client.exe')
)
# Real VM -> Hyper-V socket -> hidden host client -> WASAPI process-loopback.
# Never switches the host desktop or sends host keyboard/mouse input.
$ErrorActionPreference='Stop'
. "$PSScriptRoot/LabEnvironment.ps1"
. "$PSScriptRoot/LabNetworkArguments.ps1"
$lab=Get-LabConfiguration
. "$PSScriptRoot/LabIsolatedClient.ps1"
$repo=Split-Path $PSScriptRoot
if(-not ('PlaybackSpectrum' -as [type])){
 Add-Type @'
using System;
public static class PlaybackSpectrum {
 public static double[] Measure(byte[] pcm) {
  int frames=pcm.Length/4;double energy=0,re=0,im=0;
  for(int i=0;i<frames;i++){
   double l=BitConverter.ToInt16(pcm,i*4),r=BitConverter.ToInt16(pcm,i*4+2);
   energy+=l*l+r*r;
   double p=i*440*2*Math.PI/48000;re+=l*Math.Cos(p);im-=l*Math.Sin(p);
  }
  return new[]{Math.Sqrt(energy/Math.Max(1,frames*2)),2*Math.Sqrt(re*re+im*im)/Math.Max(1,frames)};
 }
}
'@
}
$app=Get-Content $ApplicationRecord -Raw|ConvertFrom-Json
if(Test-Path $Out){throw 'Fresh test output required'}
$Out=(New-Item -ItemType Directory $Out).FullName
$args=(Get-LabClientTransportArguments $NetworkRecord)+' --out "'+$Out+'\client" --frameless'
$viewer=[IsolatedViewer]::new((Resolve-Path $Binary),$args,$repo)
$h=0;$capture=$null;$results=[Collections.Generic.List[object]]::new()
function State {
 $f=[IO.File]::Open("$Out/client/client-status.json",'Open','Read',([IO.FileShare]::ReadWrite -bor [IO.FileShare]::Delete))
 $r=[IO.StreamReader]::new($f)
 try{$r.ReadToEnd()|ConvertFrom-Json}finally{$r.Dispose()}
}
function WaitReady {
 $w=[IO.FileSystemWatcher]::new($Out);$w.IncludeSubdirectories=$true;$w.EnableRaisingEvents=$true;$deadline=[DateTime]::UtcNow.AddSeconds(20)
 try { while($true){
  if(Test-Path "$Out/client/client-status.json"){$s=State;if($s.connected -and $s.viewport_ready -and $null-eq$s.viewport_failed_generation -and $s.geometry.applied_viewport_request_generation-ge$s.viewport.request_generation -and $s.audio.source[0]-eq$app.pid -and $s.audio.status-eq'ready' -and $s.audio.active.revision-eq$s.audio.requested.revision -and $s.audio.active.profile-eq$s.audio.requested.profile){return $s}}
  $left=[int]($deadline-[DateTime]::UtcNow).TotalMilliseconds
  if($left-le0){throw ('Audio client readiness deadline: '+($s|ConvertTo-Json -Depth 5 -Compress))}
  $null=$w.WaitForChanged([IO.WatcherChangeTypes]::All,$left)
 }}finally{$w.Dispose()}
}
function ToggleMute {
 $f=[IsolatedViewer]::FrameOn($viewer.Name,$viewer.Pid,$h)
 $null=[IsolatedViewer]::ClickOn($viewer.Name,$h,($f.Client.Right-[int](170*$f.Dpi/96)),($f.Client.Bottom-[int](35*$f.Dpi/96)))
}
function ToggleCodec {
 $f=[IsolatedViewer]::FrameOn($viewer.Name,$viewer.Pid,$h)
 $null=[IsolatedViewer]::ClickOn($viewer.Name,$h,($f.Client.Right-[int](286*$f.Dpi/96)),($f.Client.Bottom-[int](35*$f.Dpi/96)))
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
  $spectrum=[PlaybackSpectrum]::Measure([IO.File]::ReadAllBytes("$dir/audio.s16le"))
  # Bound both the noise floor and the known 440 Hz signal. PCM conversion and
  # lossy coding need not produce exact zero; 8 PCM units is below -72 dBFS.
  $passed=if($expectSound){$summary.peak_i16-gt100 -and $spectrum[1]-gt100}else{$summary.peak_i16-le8 -and $spectrum[0]-le2 -and $spectrum[1]-lt0.1}
  $state=State
  if($state.input_rejected-ne0 -or $state.input_dropped-ne0){throw 'Test pointer input was rejected or dropped'}
  if($state.audio.codec-eq'pcm'){$expectedBitrate=1536}else{$expectedBitrate=128}
  if([Math]::Abs($state.audio.payload_kbps-$expectedBitrate)-gt0.01){throw 'Audio payload bitrate differs from selected format'}
  $results.Add(@{case=$name;passed=$passed;expected_sound=$expectSound;capture=$summary;rms_i16=$spectrum[0];tone_440_amplitude=$spectrum[1];client=$state.audio})
  $results|ConvertTo-Json -Depth 7|Set-Content "$Out/results.json"
  if(-not $passed){throw "Unexpected audio in case $name"}
 }finally{$gate.Dispose();if($capture -and -not $capture.HasExited){$capture.Kill();$capture.WaitForExit()}}
}
try {
 $null=WaitReady
 $h=[IsolatedViewer]::Find($viewer.Name,$viewer.Pid)
 if(-not $h){throw 'Hidden client window missing'}
 foreach($profile in @('opus5','opus10','pcm')){
  $s=WaitReady
  if($s.audio.codec-ne$profile){throw 'Codec switch acknowledged a different profile'}
  Listen "$profile-audible" $true $true
  ToggleMute
  Listen "$profile-muted" $false $true
  ToggleMute
  Listen "$profile-unmuted-no-backlog" $false $false
  Listen "$profile-unmuted" $true $true
  ToggleCodec
 }
 # Exercise coalescing while muted. No old generation may be played on resume.
 ToggleMute
 for($i=0;$i-lt7;$i++){ToggleCodec}
 $s=WaitReady
 if($s.audio.codec-ne'opus10' -or -not $s.audio.muted){throw 'Rapid codec switching lost the final mode or mute state'}
 ToggleMute
 Listen 'rapid-switch-no-backlog' $false $false
 Listen 'rapid-switch-audible' $true $true
}finally{
 if(-not $h){$h=[IsolatedViewer]::Find($viewer.Name,$viewer.Pid)}
 if($h){$null=[IsolatedViewer]::SendOn($viewer.Name,$h,0x10,0,0)}
 $p=Get-Process -Id $viewer.Pid -ErrorAction SilentlyContinue
 if($p -and -not $p.WaitForExit(15000)){throw 'Audio client failed to stop after disconnect'}
 $viewer.Dispose()
}
$results|Select-Object case,passed,@{n='peak';e={$_.capture.peak_i16}}
