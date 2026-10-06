#Requires -Version 7.0
param([Parameter(Mandatory)][string]$ApplicationRecord,[Parameter(Mandatory)][string]$Out,[string]$BinaryDirectory=(Join-Path (Split-Path $PSScriptRoot) 'target/gpu-pipeline/release'))
$ErrorActionPreference='Stop'
. "$PSScriptRoot/LabEnvironment.ps1"
. "$PSScriptRoot/LabIsolatedClient.ps1"
$app=Get-Content $ApplicationRecord -Raw|ConvertFrom-Json;Use-LabRecord $app;$lab=Get-LabConfiguration
if(Test-Path $Out){throw 'Fresh output directory required'}
$Out=(New-Item -ItemType Directory $Out).FullName
$arguments='--vm '+$lab.vm_id+' --service b8f17f92-eba9-4ed8-871f-93601ed34276 --token-file "'+$lab.token_file+'" --out "'+$Out+'\client" --frameless --passkey-capabilities-only'
$viewer=[IsolatedViewer]::new((Resolve-Path "$BinaryDirectory/anyremote-app-client.exe"),$arguments,(Split-Path $PSScriptRoot))
$h=0
try{
 $w=[IO.FileSystemWatcher]::new($Out);$w.IncludeSubdirectories=$true;$w.EnableRaisingEvents=$true;$deadline=[DateTime]::UtcNow.AddSeconds(25)
 try{while($true){
  $path="$Out/client/client-status.json"
  if(Test-Path $path){$f=[IO.File]::Open($path,'Open','Read',([IO.FileShare]::ReadWrite -bor [IO.FileShare]::Delete));$r=[IO.StreamReader]::new($f);try{$s=$r.ReadToEnd()|ConvertFrom-Json}finally{$r.Dispose()};if($s.connected -and $s.viewport_ready){break}}
  $left=[int]($deadline-[DateTime]::UtcNow).TotalMilliseconds;if($left-le0){throw 'Client connection deadline'}
  $null=$w.WaitForChanged([IO.WatcherChangeTypes]::All,$left)
 }}finally{$w.Dispose()}
 $h=[IsolatedViewer]::Find($viewer.Name,$viewer.Pid)
 $g=@'
. C:\AnyRemoteLab\scripts\thirdparty-window-diagnostics-v2.ps1
Start-Process 'C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe' -ArgumentList @('--user-data-dir="__PROFILE__"','http://localhost:8765/passkey?selftest=__NONCE__&run=once')
$window=[LabWindows]::Wait(__PID__,'Chrome_WidgetWin_1','AnyRemote Passkey selftest __NONCE__',20000)
@{title=$window.Title;passed=$window.Title.Contains('__NONCE__ PASS');browser_pid=__PID__}
'@
 $nonce=[Guid]::NewGuid().ToString('N')
 $result=& "$PSScriptRoot/Invoke-LabInteractiveTask.ps1" -Script $g.Replace('__PROFILE__',$app.profile).Replace('__PID__',[string]$app.pid).Replace('__NONCE__',$nonce) -TimeoutSeconds 35
 $events=@(Get-Content "$Out/client/client-trace.jsonl" | ForEach-Object {$_|ConvertFrom-Json} | Where-Object event -eq 'passkey')
 if(-not @($events|Where-Object phase -eq 'capabilities_complete').Count){throw 'Browser did not complete a capability query on Host'}
 if(@($events|Where-Object phase -eq 'native_start').Count){throw 'Unattended probe unexpectedly entered authentication'}
 $result | Add-Member host_capabilities_roundtrip $true
 $result | Add-Member native_authentication_started $false
 $result|ConvertTo-Json|Set-Content "$Out/result.json"
 if(-not$result.passed){throw ('Passkey self-test failed: '+$result.title)}
 $result
}finally{
 if(-not$h){$h=[IsolatedViewer]::Find($viewer.Name,$viewer.Pid)}
 if($h){$null=[IsolatedViewer]::SendOn($viewer.Name,$h,0x10,0,0)}
 $p=Get-Process -Id $viewer.Pid -ErrorAction SilentlyContinue
 if($p -and -not$p.WaitForExit(15000)){throw 'Passkey client failed to stop'}
 $viewer.Dispose()
}
