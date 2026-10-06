#Requires -Version 7.0
[CmdletBinding()]
param([string]$BinaryDirectory=(Join-Path (Split-Path $PSScriptRoot) 'target/release'),[switch]$AnimateVideo,[string]$NetworkRecord,[string]$ProviderPath,[string]$MicrophoneEndpoint)
# Requires the VM's lab audio endpoint. Uses a fresh full Edge browser profile.
$ErrorActionPreference='Stop'
. "$PSScriptRoot/LabEnvironment.ps1"
$repo=Split-Path $PSScriptRoot
$id=[guid]::NewGuid().ToString('N')
$leaf="audio-fixture-$id.html"
Copy-Item (Join-Path $repo 'examples/audio-fixture.html') (Join-Path $repo "artifacts/lab-vm/exchange/files/$leaf")
$null=& "$PSScriptRoot/Invoke-LabVmRequest.ps1" -Action copyToGuest -Arguments @{hostFile=$leaf;guestPath="C:\AnyRemoteLab\scripts\$leaf"}
$guest=@'
$ErrorActionPreference='Stop'
. C:\AnyRemoteLab\scripts\thirdparty-window-diagnostics-v2.ps1
$profile=Join-Path $env:LOCALAPPDATA 'AnyRemoteAudioDemo-__ID__'
$edge='C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe'
$uri=[Uri]::new('C:\AnyRemoteLab\scripts\__LEAF__').AbsoluteUri
if('__ANIMATE__' -eq 'yes'){$uri+='?animation'}
if(Test-Path $profile){throw 'Fresh browser profile required'}
$p=Start-Process $edge -ArgumentList @('--no-first-run','--no-default-browser-check','--disable-background-mode','--autoplay-policy=no-user-gesture-required',('"--user-data-dir='+$profile+'"'),'--new-window',$uri) -WindowStyle Normal -PassThru
$window=[LabWindows]::Wait($p.Id,'Chrome_WidgetWin_1','AnyRemote audio',15000)
@{pid=$p.Id;exe=$edge;window=$window;profile=$profile;fixture=$uri}
'@
$app=& "$PSScriptRoot/Invoke-LabInteractiveTask.ps1" -Script $guest.Replace('__ID__',$id).Replace('__LEAF__',$leaf).Replace('__ANIMATE__',$(if($AnimateVideo){'yes'}else{'no'})) -TimeoutSeconds 30
$app|Add-Member -NotePropertyName lab_config -NotePropertyValue $env:ANYREMOTE_LAB_CONFIG
$record=Join-Path $repo "artifacts/audio-demo-$id.json"
$app|ConvertTo-Json -Depth 6|Set-Content $record
& "$PSScriptRoot/Start-LabThirdPartyDemo.ps1" -ApplicationRecord $record -ImeAgentDll 'C:\AnyRemoteLab\scripts\ime-native-28-anyremote_ime_bridge.dll' -Title $(if($NetworkRecord){'Edge QUIC'}else{'Edge Audio'}) -BinaryDirectory $BinaryDirectory -NetworkRecord $NetworkRecord -ProviderPath $ProviderPath -MicrophoneEndpoint $MicrophoneEndpoint
