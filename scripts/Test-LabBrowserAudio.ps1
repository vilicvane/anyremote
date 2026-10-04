#Requires -Version 7.0
param(
 [Parameter(Mandatory)][string]$Binary,
 [Parameter(Mandatory)][string]$Fixture,
 [Parameter(Mandatory)][string]$Out,
 [switch]$TwoWindows
)
# Run inside the dedicated VM. Owns a fresh browser profile, never other Edge windows.
$ErrorActionPreference='Stop'
if($env:COMPUTERNAME-cne'ANYREMOTE-LAB'){throw 'Dedicated VM only'}
$exe=(Resolve-Path $Binary).Path
$fixtureUri=[Uri]::new((Resolve-Path $Fixture).Path).AbsoluteUri
if(Test-Path $Out){throw 'Use a fresh browser audio directory'}
$Out=[IO.Path]::GetFullPath($Out)
$profile=$Out+'-profile'
if(Test-Path $profile){throw 'Browser profile already exists'}
$edge='C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe'
$browserArgs=@('--no-first-run','--no-default-browser-check','--disable-background-mode','--autoplay-policy=no-user-gesture-required',('"--user-data-dir='+$profile+'"'))
$gateName='Local\AnyRemoteEdgeAudio-'+[guid]::NewGuid().ToString('N')
$gate=[Threading.EventWaitHandle]::new($false,[Threading.EventResetMode]::ManualReset,$gateName)
$capture=$null;$browser=$null;$triggers=@()
try {
 $browser=Start-Process $edge -ArgumentList ($browserArgs+@('--app='+$fixtureUri)) -WindowStyle Hidden -PassThru
 $null=$browser.WaitForInputIdle(15000)
 $root=Get-CimInstance Win32_Process -Filter ('ProcessId='+$browser.Id)
 if($root.ExecutablePath-cne$edge -or $root.CommandLine-notlike('*'+$profile+'*')){throw 'Browser identity differs'}
 $captureArgs='capture --pid '+$browser.Id+' --seconds 8 --out "'+$Out+'" --signal-event '+$gateName
 $capture=Start-Process $exe -ArgumentList $captureArgs -WindowStyle Hidden -PassThru -RedirectStandardOutput ($Out+'.json') -RedirectStandardError ($Out+'.err')
 if(-not $gate.WaitOne(15000)){throw 'Capture start deadline'}
 foreach($frequency in $(if($TwoWindows){@(440,880)}else{@(440)})){
  $triggers+=Start-Process $edge -ArgumentList ($browserArgs+@('--app='+$fixtureUri+'?autoplay&frequency='+$frequency)) -WindowStyle Hidden -PassThru
 }
 if(-not $capture.WaitForExit(18000)){throw 'Capture completion deadline'}
 if($capture.ExitCode-ne0){throw (Get-Content ($Out+'.err') -Raw)}
 $summary=Get-Content (Join-Path $Out 'summary.json') -Raw|ConvertFrom-Json
 $result=@{capture=$summary;browser_pid=$browser.Id;browser_parent=$root.ParentProcessId;two_windows=[bool]$TwoWindows;session=(Get-Process -Id $PID).SessionId;out=$Out}
 $result|ConvertTo-Json -Depth 5|Set-Content (Join-Path $Out 'browser.json')
 if($summary.peak_i16-lt100){throw 'Browser produced no captured test tone'}
 $result
}finally{
 if($capture-and-not $capture.HasExited){$capture.Kill();$capture.WaitForExit()}
 foreach($p in $triggers){if(-not $p.HasExited){$p.Kill($true);$p.WaitForExit()}}
 if($browser-and-not $browser.HasExited){$browser.Kill($true);$browser.WaitForExit()}
 $gate.Dispose()
}
