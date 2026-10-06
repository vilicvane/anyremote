#Requires -Version 7.0
param([string]$NetworkRecord,
 [string]$Binary=(Join-Path (Split-Path $PSScriptRoot) 'target/release/anyremote-app-client.exe'),
 [Parameter(Mandatory)][string]$Out,
 [ValidateSet('h264','lz4')][string[]]$Codecs=@('h264','lz4'),
 [ValidateScript({$_ -eq 0 -or ($_ -ge 16 -and $_ -le 51)})][int]$VideoQp=18,
 [ValidateRange(100000,100000000)][int]$VideoBitrate=12000000,
 [switch]$SoftwareDecode,
 [switch]$RequireHardwareEncode,
 [ValidateRange(1,16)][int]$VideoInFlight=2,
 [ValidateRange(0,240)][int]$MaxFps=60,
 [int[][]]$Sizes=@(@(1600,1000),@(3840,1956),@(1001,1001)),
 [ValidateRange(60,3600)][int]$ObservationFrames=600
)
# Run against Start-LabAudioDemo -AnimateVideo. All host actions stay on an
# inactive desktop; never uses host SendInput, SwitchDesktop, or pacing sleeps.
$ErrorActionPreference='Stop'
. "$PSScriptRoot/LabEnvironment.ps1"
. "$PSScriptRoot/LabNetworkArguments.ps1"
$lab=Get-LabConfiguration
. "$PSScriptRoot/LabIsolatedClient.ps1"
$repo=Split-Path $PSScriptRoot
if(Test-Path $Out){throw 'Fresh output directory required'}
$Out=(New-Item -ItemType Directory $Out).FullName
$records=[Collections.Generic.List[object]]::new()
foreach($codec in $Codecs){
 $dir=Join-Path $Out $codec
 $null=New-Item -ItemType Directory $dir
 $args=(Get-LabClientTransportArguments $NetworkRecord)+' --out "'+$dir+'" --video-codec '+$codec+' --video-qp '+$VideoQp+' --video-bitrate '+$VideoBitrate+' --frameless'
 if($SoftwareDecode){$args+=' --software-decode'}
 if($PSBoundParameters.ContainsKey('VideoInFlight') -or -not $NetworkRecord){$args+=' --video-in-flight '+$VideoInFlight}
 $args+=' --max-fps '+$MaxFps
 $viewer=[IsolatedViewer]::new((Resolve-Path $Binary),$args,$repo)
 $h=0
 function WaitState([scriptblock]$condition){
  $watch=[IO.FileSystemWatcher]::new($dir);$watch.EnableRaisingEvents=$true
  $deadline=[DateTime]::UtcNow.AddSeconds([Math]::Max(30,$ObservationFrames/10+20))
  try{while($true){
   if(Test-Path "$dir/client-status.json"){
    try {
     $file=[IO.File]::Open("$dir/client-status.json",[IO.FileMode]::Open,[IO.FileAccess]::Read,([IO.FileShare]::ReadWrite -bor [IO.FileShare]::Delete))
     $reader=[IO.StreamReader]::new($file)
     try {$s=$reader.ReadToEnd()|ConvertFrom-Json}finally{$reader.Dispose()}
     if(-not $s.running){throw "Client stopped: $($s.message)"}
     if(& $condition $s){return $s}
    } catch [IO.IOException] { } # Atomic telemetry replacement; await the next file event.
   }
   $left=[int]($deadline-[DateTime]::UtcNow).TotalMilliseconds
   if($left-le0){throw ('Video state deadline: '+($s|ConvertTo-Json -Depth 5 -Compress))}
   $null=$watch.WaitForChanged([IO.WatcherChangeTypes]::All,$left)
  }}finally{$watch.Dispose()}
 }
 try{
  $ready=WaitState {param($s) $s.connected -and $s.viewport_ready -and $s.video.frame.codec-eq$codec}
  $h=[IsolatedViewer]::Find($viewer.Name,$viewer.Pid)
  if(-not $h){throw 'Missing client root'}
  foreach($size in $Sizes){
   $frame=[IsolatedViewer]::FrameOn($viewer.Name,$viewer.Pid,$h)
   $width=$size[0]+($frame.Window.Right-$frame.Window.Left)-$frame.Client.Right
   $height=$size[1]+[int](78*$frame.Dpi/96)+($frame.Window.Bottom-$frame.Window.Top)-$frame.Client.Bottom
   $null=[IsolatedViewer]::ResizeOn($viewer.Name,$viewer.Pid,$h,$width,$height)
   @{requested=@($width,$height);before=$frame;after=[IsolatedViewer]::FrameOn($viewer.Name,$viewer.Pid,$h);target=$size}|ConvertTo-Json -Depth 5|Set-Content "$dir/resize.json"
   $ready=WaitState {param($s) $s.viewport_ready -and $s.viewport.physical_width-eq$size[0] -and $s.viewport.physical_height-eq$size[1] -and $s.geometry.applied_viewport_request_generation-ge$s.viewport.request_generation}
   $first=$ready.video
   $end=WaitState {param($s) $s.video.frames-ge($first.frames+$ObservationFrames)}
   $last=$end.video
   if($last.requested_max_fps -ne $MaxFps){throw 'Client capture limit was not negotiated'}
   if($last.frame.codec-ne$codec -or $last.fallback){throw 'Video codec fell back'}
   if($codec-eq'h264'-and$RequireHardwareEncode-and$last.frame.backend-notlike'hardware:*'){throw ('Hardware encoder required, selected: '+$last.frame.backend)}
   if($codec-eq'h264'-and$SoftwareDecode-and$last.frame.decoder_backend-notlike'software:*'){throw 'Software decoder override was ignored'}
   if($end.input_rejected-ne0 -or $end.input_dropped-ne0){throw 'Video resize rejected input'}
   if(-not $end.submission_latency -or $end.submission_latency.capture_to_submit_ms -le 0){throw 'Submission latency estimate is unavailable'}
   $seconds=$last.elapsed_seconds-$first.elapsed_seconds
   if($MaxFps -gt 0 -and (($last.frames-$first.frames)/$seconds) -gt ($MaxFps*1.05)){throw 'Observed capture rate exceeds the configured limit'}
   $record=@{case="$codec-$($size[0])x$($size[1])";passed=$true;max_fps=$MaxFps;frame_latency=$end.frame_latency;submission_latency=$end.submission_latency;frame_latency_status=$end.frame_latency_status;seconds=$seconds;frames=($last.frames-$first.frames);fps=(($last.frames-$first.frames)/$seconds);mbps=(($last.bytes-$first.bytes)*8/$seconds/1000000);video=$last.frame;geometry=$end.geometry}
   $records.Add($record)
   $records|ConvertTo-Json -Depth 9|Set-Content "$Out/results.json"
  }
  # A separate menu surface must remain usable without interrupting main H.264.
  $before=$end.video.frames
  $point=300 -bor (400 -shl 16)
  $null=[IsolatedViewer]::SendOn($viewer.Name,$h,0x204,2,$point)
  $null=[IsolatedViewer]::SendOn($viewer.Name,$h,0x205,0,$point)
  $menu=WaitState {param($s) $s.surfaces.Count-gt0 -and $s.video.frames-gt$before}
  $records.Add(@{case="$codec-context-menu";passed=$true;surfaces=$menu.surfaces;video=$menu.video.frame})
  $null=[IsolatedViewer]::SendOn($viewer.Name,$h,0x100,0x1b,1)
  $null=[IsolatedViewer]::SendOn($viewer.Name,$h,0x101,0x1b,0xc0000001)
  $null=WaitState {param($s) $s.surfaces.Count-eq0}
 }finally{
  if(-not $h){$h=[IsolatedViewer]::Find($viewer.Name,$viewer.Pid)}
  if($h){$null=[IsolatedViewer]::SendOn($viewer.Name,$h,0x10,0,0)}
  $p=Get-Process -Id $viewer.Pid -ErrorAction SilentlyContinue
  if($p -and -not $p.WaitForExit(10000)){throw 'Video client did not stop'}
  $viewer.Dispose()
 }
 $trace=@(Get-Content "$dir/client-trace.jsonl"|ForEach-Object{$_|ConvertFrom-Json})
 if(@($trace|Where-Object event -eq 'composition_error').Count){throw 'Client composition failed'}
 if(-not @($trace|Where-Object event -eq 'frame_painted').Count){throw 'No presented video'}
 $records|ConvertTo-Json -Depth 9|Set-Content "$Out/results.json"
}
$records|Select-Object case,passed,fps,mbps
