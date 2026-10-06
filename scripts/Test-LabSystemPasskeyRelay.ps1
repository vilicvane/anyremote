#Requires -Version 7.0
param([string]$NetworkRecord,[Parameter(Mandatory)][string]$Record,[Parameter(Mandatory)][string]$Out,[string]$BrowserRecord)
$ErrorActionPreference='Stop'
. "$PSScriptRoot/LabEnvironment.ps1"
. "$PSScriptRoot/LabNetworkArguments.ps1"
. "$PSScriptRoot/LabIsolatedClient.ps1"
$demo=Get-Content -LiteralPath $Record -Raw|ConvertFrom-Json
Use-LabRecord $demo
$lab=Get-LabConfiguration
if(Test-Path -LiteralPath $Out){throw 'Fresh output directory required'}
$Out=(New-Item -ItemType Directory -Path $Out).FullName
$arguments=(Get-LabClientTransportArguments $NetworkRecord)+' --out "'+$Out+'\client" --frameless --passkey-capabilities-only'
$viewer=[IsolatedViewer]::new($demo.client_binary,$arguments,(Split-Path $PSScriptRoot))
$window=0
try {
 $watch=[IO.FileSystemWatcher]::new($Out);$watch.IncludeSubdirectories=$true;$watch.EnableRaisingEvents=$true
 $deadline=[DateTime]::UtcNow.AddSeconds(35)
 try{while($true){
  $path=Join-Path $Out 'client/client-status.json'
  if(Test-Path $path){
   $f=[IO.File]::Open($path,'Open','Read',([IO.FileShare]::ReadWrite-bor[IO.FileShare]::Delete));$reader=[IO.StreamReader]::new($f)
   try{$status=$reader.ReadToEnd()|ConvertFrom-Json}finally{$reader.Dispose()}
   if($status.connected -and $status.viewport_ready){break}
  }
  $left=[int]($deadline-[DateTime]::UtcNow).TotalMilliseconds
  if($left-le0){throw 'Client connection deadline'}
  $null=$watch.WaitForChanged([IO.WatcherChangeTypes]::All,$left)
 }}finally{$watch.Dispose()}
 $script=@'
& C:\AnyRemoteLab\system-webauthn-probe.exe --out (Join-Path $env:TEMP native-passkey-relay.json) --exercise-get --exercise-create
if($LASTEXITCODE-ne0){throw "Native probe exited with $LASTEXITCODE"}
'@
 $probe=& "$PSScriptRoot/Invoke-LabInteractiveTask.ps1" -Script $script -TimeoutSeconds 30|ConvertFrom-Json
 $probe|ConvertTo-Json -Depth 8|Set-Content (Join-Path $Out 'native-result.json')
 if($probe.assertion.hresult -ne '0x800704EC' -or $probe.registration.hresult -ne '0x800704EC'){throw 'Native create/get did not return the Host authentication guard'}
 $browserResult=$null
 if($BrowserRecord){
  $browser=Get-Content $BrowserRecord -Raw|ConvertFrom-Json
  if($browser.browser_extension){throw 'Browser must not load the Passkey extension'}
  $nonce=[Guid]::NewGuid().ToString('N')
  $script=@'
. C:\AnyRemoteLab\scripts\thirdparty-window-diagnostics-v2.ps1
$process=Get-CimInstance Win32_Process -Filter 'ProcessId=__PID__'
if($process.CommandLine -match '--load-extension'){throw 'Unexpected browser extension'}
Start-Process 'C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe' -ArgumentList @('--user-data-dir="__PROFILE__"','http://localhost:__PORT__/passkey?selftest=__NONCE__&run=once')
$window=[LabWindows]::Wait(__PID__,'Chrome_WidgetWin_1','AnyRemote Passkey selftest __NONCE__',20000)
@{title=$window.Title;passed=$window.Title.Contains('__NONCE__ PASS')}
'@
  $browserResult=& "$PSScriptRoot/Invoke-LabInteractiveTask.ps1" -Script $script.Replace('__PID__',[string]$browser.pid).Replace('__PROFILE__',$browser.profile).Replace('__PORT__',[string]$browser.port).Replace('__NONCE__',$nonce) -TimeoutSeconds 30
  $browserResult|ConvertTo-Json -Depth 6|Set-Content (Join-Path $Out 'browser-result.json')
 }
 $events=@(Get-Content "$Out/client/client-trace.jsonl"|ForEach-Object {$_|ConvertFrom-Json}|Where-Object event -eq passkey)
 $events|ConvertTo-Json -Depth 6|Set-Content (Join-Path $Out 'passkey-events.json')
 if(-not @($events|Where-Object phase -eq system_capabilities_complete).Count){throw 'Native capability query did not reach Host'}
 if(-not @($events|Where-Object phase -eq system_authentication_guard).Count){throw 'Native authentication request did not reach Host guard'}
 if($BrowserRecord -and (@($events|Where-Object phase -eq system_authentication_guard).Count-lt4 -or -not $browserResult.passed)){throw 'Browser registration and assertion did not both reach Host guard'}
 if(@($events|Where-Object phase -eq system_native_start).Count){throw 'Unexpected real authenticator invocation'}
 @{native_capability_roundtrip=$true;native_assertion_roundtrip=$true;native_registration_roundtrip=$true;browser=$browserResult;host_authentication_disabled=$true;browser_extension_used=$false;probe=$probe}|ConvertTo-Json -Depth 8|Set-Content (Join-Path $Out 'result.json')
 Get-Content (Join-Path $Out 'result.json') -Raw
}finally{
 $window=[IsolatedViewer]::Find($viewer.Name,$viewer.Pid)
 if($window){$null=[IsolatedViewer]::SendOn($viewer.Name,$window,0x10,0,0)}
 $p=Get-Process -Id $viewer.Pid -ErrorAction SilentlyContinue
 if($p -and -not $p.WaitForExit(15000)){throw 'Native Passkey client did not stop'}
 $viewer.Dispose()
}
