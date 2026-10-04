#Requires -Version 7.0
param(
 [string]$Binary=(Join-Path (Split-Path $PSScriptRoot) 'target/release/examples/audio_probe.exe'),
 [Parameter(Mandatory)][string]$Out,
 [switch]$ChildProcess
)
# Plays two quiet, two-second tones. Captures only the selected test process tree.
# A named event starts both signals after WASAPI capture is ready; no polling.
$ErrorActionPreference='Stop'
$exe=(Resolve-Path $Binary).Path
if(Test-Path $Out){throw 'Use a fresh audio result directory'}
$Out=(New-Item -ItemType Directory $Out).FullName
if(-not ('AudioSpectrum' -as [type])){
 Add-Type @'
using System;
public static class AudioSpectrum {
 public static double Amplitude(byte[] pcm,double frequency) {
  int n=pcm.Length/4;double re=0,im=0;
  for(int i=0;i<n;i++){double x=BitConverter.ToInt16(pcm,i*4);double p=i*frequency*2*Math.PI/48000;re+=x*Math.Cos(p);im-=x*Math.Sin(p);}
  return 2*Math.Sqrt(re*re+im*im)/Math.Max(1,n);
 }
}
'@
}
$gateName='Local\AnyRemoteAudio-'+[guid]::NewGuid().ToString('N')
$gate=[Threading.EventWaitHandle]::new($false,[Threading.EventResetMode]::ManualReset,$gateName)
$readyNames=@(($gateName+'-a'),($gateName+'-b'))
$ready=@($readyNames|ForEach-Object{[Threading.EventWaitHandle]::new($false,[Threading.EventResetMode]::ManualReset,$_)})
$processes=@()
try {
 if($ChildProcess){
  # The selected parent owns no audio stream; only its descendant renders.
  $script="& '$($exe.Replace("'","''"))' tone --frequency 440 --seconds 2 --wait-event '$gateName' --ready-event '$($readyNames[0])'"
  $encoded=[Convert]::ToBase64String([Text.Encoding]::Unicode.GetBytes($script))
  $a=Start-Process (Get-Process -Id $PID).Path -ArgumentList @('-NoProfile','-EncodedCommand',$encoded) -WindowStyle Hidden -PassThru -RedirectStandardOutput "$Out/tone-440.json" -RedirectStandardError "$Out/tone-440.err"
 }else{
  $a=Start-Process $exe -ArgumentList @('tone','--frequency','440','--seconds','2','--wait-event',$gateName,'--ready-event',$readyNames[0]) -WindowStyle Hidden -PassThru -RedirectStandardOutput "$Out/tone-440.json" -RedirectStandardError "$Out/tone-440.err"
 }
 $processes+=$a
 $b=Start-Process $exe -ArgumentList @('tone','--frequency','880','--seconds','2','--wait-event',$gateName,'--ready-event',$readyNames[1]) -WindowStyle Hidden -PassThru -RedirectStandardOutput "$Out/tone-880.json" -RedirectStandardError "$Out/tone-880.err"
 $processes+=$b
 $deadline=[DateTime]::UtcNow.AddSeconds(20)
 foreach($event in $ready){
  $left=[int]($deadline-[DateTime]::UtcNow).TotalMilliseconds
  if($left-le0 -or -not $event.WaitOne($left)){throw 'Tone initialization deadline'}
 }
 & $exe capture --pid $a.Id --seconds 4 --out "$Out/capture" --signal-event $gateName | Set-Content "$Out/capture-output.json"
 if($LASTEXITCODE -ne 0){throw 'Process capture failed'}
 foreach($p in $processes){if(-not $p.WaitForExit(5000)){throw 'Tone did not finish'};if($p.ExitCode-ne0){throw "Tone failed: $($p.Id)"}}
 $bytes=[IO.File]::ReadAllBytes("$Out/capture/audio.s16le")
 $wanted=[AudioSpectrum]::Amplitude($bytes,440)
 $unrelated=[AudioSpectrum]::Amplitude($bytes,880)
 $passed=$wanted-gt100 -and $unrelated-lt($wanted/100)
 $result=@{passed=$passed;selected_pid=$a.Id;unrelated_pid=$b.Id;child_process=[bool]$ChildProcess;wanted_amplitude=$wanted;unrelated_amplitude=$unrelated;isolation_db=20*[Math]::Log10($wanted/[Math]::Max($unrelated,0.00001));capture=(Get-Content "$Out/capture/summary.json" -Raw|ConvertFrom-Json)}
 $result|ConvertTo-Json -Depth 5|Set-Content "$Out/result.json"
 if(-not $passed){throw 'Captured tone missing or unrelated process leaked'}
 $result
}finally{
 foreach($p in $processes){if(-not $p.HasExited){$p.Kill($true);$p.WaitForExit()}}
 $gate.Dispose()
 foreach($event in $ready){$event.Dispose()}
}
