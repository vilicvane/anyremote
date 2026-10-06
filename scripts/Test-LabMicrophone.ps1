#Requires -Version 7.0
param([string]$NetworkRecord,
 [Parameter(Mandatory)][string]$Out,
 [Parameter(Mandatory)][string]$CaptureEndpoint,
 [string]$BinaryDirectory=(Join-Path (Split-Path $PSScriptRoot) 'target/gpu-pipeline/release')
)
# Real client source -> Opus -> VM virtual cable -> WASAPI capture. The source
# is a quiet, known process tone, never an ambient microphone. No host input.
$ErrorActionPreference='Stop'
. "$PSScriptRoot/LabEnvironment.ps1"
. "$PSScriptRoot/LabNetworkArguments.ps1"
. "$PSScriptRoot/LabIsolatedClient.ps1"
$repo=Split-Path $PSScriptRoot
$lab=Get-LabConfiguration
if(Test-Path $Out){throw 'Fresh output directory required'}
$Out=(New-Item -ItemType Directory $Out).FullName
$id=[guid]::NewGuid().ToString('N')
$gateName='Local\AnyRemoteMicTone-'+$id
$readyName='Local\AnyRemoteMicReady-'+$id
$finishName='Local\AnyRemoteMicFinish-'+$id
$gate=[Threading.EventWaitHandle]::new($false,'ManualReset',$gateName)
$ready=[Threading.EventWaitHandle]::new($false,'ManualReset',$readyName)
$finish=[Threading.EventWaitHandle]::new($false,'ManualReset',$finishName)
$tone=$null;$viewer=$null;$h=0
function State {
 $f=[IO.File]::Open("$Out/client/client-status.json",'Open','Read',([IO.FileShare]::ReadWrite -bor [IO.FileShare]::Delete))
 $r=[IO.StreamReader]::new($f)
 try{$r.ReadToEnd()|ConvertFrom-Json}finally{$r.Dispose()}
}
function WaitState([scriptblock]$Condition) {
 $w=[IO.FileSystemWatcher]::new($Out);$w.IncludeSubdirectories=$true;$w.EnableRaisingEvents=$true
 $deadline=[DateTime]::UtcNow.AddSeconds(25);$s=$null
 try{while($true){
  if(Test-Path "$Out/client/client-status.json"){$s=State;if(&$Condition $s){return $s}}
  $left=[int]($deadline-[DateTime]::UtcNow).TotalMilliseconds
  if($left-le0){throw ('Microphone state deadline: '+($s.microphone|ConvertTo-Json -Compress -Depth 4))}
  $null=$w.WaitForChanged([IO.WatcherChangeTypes]::All,$left)
 }}finally{$w.Dispose()}
}
function Toggle {
 $f=[IsolatedViewer]::FrameOn($viewer.Name,$viewer.Pid,$h)
 $null=[IsolatedViewer]::ClickOn($viewer.Name,$h,($f.Client.Right-[int](402*$f.Dpi/96)),($f.Client.Bottom-[int](35*$f.Dpi/96)))
}
function Record([string]$Name,[int]$Seconds) {
 $payload=@{id=$id;name=$Name;seconds=$Seconds;endpoint=$CaptureEndpoint}|ConvertTo-Json -Compress
 $g=@'
$a=ConvertFrom-Json '__PAYLOAD__'
$dir=Join-Path 'C:\AnyRemoteLab\microphone-tests' ('mic-'+$a.id+'-'+$a.name)
$eventName='Local\MicCapture-'+$a.id+'-'+$a.name
$e=[Threading.EventWaitHandle]::new($false,'ManualReset',$eventName)
try{
 $p=Start-Process C:\AnyRemoteLab\microphone-probe.exe -ArgumentList ('capture-device --endpoint '+$a.endpoint+' --seconds '+$a.seconds+' --out "'+$dir+'" --signal-event '+$eventName) -WindowStyle Hidden -PassThru -RedirectStandardError ($dir+'.err') -RedirectStandardOutput ($dir+'.json')
 if(-not $e.WaitOne(15000)){throw ('VM capture activation failed: '+(Get-Content ($dir+'.err') -Raw))}
 @{path=$dir;pid=$p.Id}
}finally{$e.Dispose()}
'@
 & "$PSScriptRoot/Invoke-LabInteractiveTask.ps1" -Script $g.Replace('__PAYLOAD__',$payload)
}
function Collect($Recording,[string]$Name) {
 $g=@'
$dir='__PATH__';$path=Join-Path $dir 'summary.json'
$w=New-Object IO.FileSystemWatcher $dir,'summary.json';$w.EnableRaisingEvents=$true
try{if(-not(Test-Path $path)){$null=$w.WaitForChanged([IO.WatcherChangeTypes]::All,30000)};if(-not(Test-Path $path)){throw 'VM recording deadline'}}finally{$w.Dispose()}
Get-Content $path -Raw
'@
 $summary=(& "$PSScriptRoot/Invoke-LabVmRequest.ps1" -Action guestInvoke -Arguments @{script=$g.Replace('__PATH__',$Recording.path)}).output|ConvertFrom-Json
 $leaf='mic-'+$id+'-'+$Name+'.s16le'
 $null=& "$PSScriptRoot/Invoke-LabVmRequest.ps1" -Action copyFromGuest -Arguments @{guestPath=($Recording.path+'\audio.s16le');hostFile=$leaf}
 Copy-Item (Join-Path $repo "artifacts/lab-vm/exchange/files/$leaf") "$Out/$Name.s16le"
 $summary|ConvertTo-Json|Set-Content "$Out/$Name.json"
 $summary
}
try{
 $tone=Start-Process "$BinaryDirectory/examples/audio_probe.exe" -ArgumentList "tone --seconds 3 --wait-event $gateName --ready-event $readyName --finish-event $finishName" -WindowStyle Hidden -PassThru -RedirectStandardError "$Out/tone.err" -RedirectStandardOutput "$Out/tone.json"
 if(-not $ready.WaitOne(15000)){throw 'Tone source readiness deadline'}
 $arguments=(Get-LabClientTransportArguments $NetworkRecord)+' --out "'+$Out+'\client" --frameless --microphone-test-process '+$tone.Id
 $viewer=[IsolatedViewer]::new((Resolve-Path "$BinaryDirectory/anyremote-app-client.exe"),$arguments,$repo)
 $s=WaitState {param($s) $s.connected -and $s.viewport_ready -and $s.microphone.remote.available -and $s.microphone.remote.epoch-ge1}
 if($s.microphone.enabled -or $s.microphone.capture_open -or $s.microphone.captured_frames){throw 'Microphone opened before opt-in'}
 $h=[IsolatedViewer]::Find($viewer.Name,$viewer.Pid)
 Toggle
 $null=WaitState {param($s) $s.microphone.capture_open -and $s.microphone.remote.enabled}
 $recording=Record 'on-then-off' 15
 $null=$gate.Set()
 $null=WaitState {param($s) $s.microphone.remote.peak-gt100}
 Toggle
 $s=WaitState {param($s) -not$s.microphone.enabled -and -not$s.microphone.capture_open -and -not$s.microphone.remote.enabled}
 $s.microphone|ConvertTo-Json -Depth 5|Set-Content "$Out/off-state.json"
 $on=Collect $recording 'on-then-off'
 if($on.peak_i16-lt100){throw 'No forwarded tone reached the virtual microphone'}
 Toggle
 $null=WaitState {param($s) $s.microphone.capture_open -and $s.microphone.remote.enabled}
 $silence=Collect (Record 'reenabled-no-backlog' 3) 'reenabled-no-backlog'
 if($silence.peak_i16-gt8){throw 'Old microphone audio replayed on re-enable'}
 for($i=0;$i-lt9;$i++){Toggle}
 $s=WaitState {param($s) -not$s.microphone.enabled -and -not$s.microphone.capture_open -and -not$s.microphone.remote.enabled}
 $s.microphone|ConvertTo-Json -Depth 5|Set-Content "$Out/rapid-off-state.json"
 Toggle
 $null=WaitState {param($s) $s.microphone.capture_open -and $s.microphone.remote.enabled}
 $null=[IsolatedViewer]::SendOn($viewer.Name,$h,0x10,0,0)
 $p=Get-Process -Id $viewer.Pid -ErrorAction SilentlyContinue
 if($p-and-not$p.WaitForExit(15000)){throw 'Client failed to release microphone on close'}
 $quiet=Collect (Record 'disconnected' 3) 'disconnected'
 if($quiet.peak_i16-gt8){throw 'Virtual microphone remained audible after disconnect'}
 @{passed=$true;cases=@('default-off','forwarded-tone','off-releases-capture','reenabled-no-backlog','rapid-toggle','disconnect-silence');source='process-loopback';on=$on;reenabled=$silence;disconnected=$quiet}|ConvertTo-Json -Depth 5|Set-Content "$Out/result.json"
 Get-Content "$Out/result.json"
}finally{
 $null=$gate.Set();$null=$finish.Set()
 if($viewer){$p=Get-Process -Id $viewer.Pid -ErrorAction SilentlyContinue;if($p){if($h){$null=[IsolatedViewer]::SendOn($viewer.Name,$h,0x10,0,0)};if(-not$p.WaitForExit(15000)){$p.Kill()}};$viewer.Dispose()}
 if($tone -and -not$tone.WaitForExit(5000)){$tone.Kill()}
 $gate.Dispose();$ready.Dispose();$finish.Dispose()
}

