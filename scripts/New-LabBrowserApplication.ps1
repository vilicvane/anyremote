#Requires -Version 7.0
param([Parameter(Mandatory)][string]$Uri,[Parameter(Mandatory)][string]$TitlePart)
$ErrorActionPreference='Stop'
if(-not[Uri]::new($Uri).IsAbsoluteUri-or$Uri.Contains('"')){throw 'Expected an absolute browser URL without quotes'}
. "$PSScriptRoot/LabEnvironment.ps1"
$id=[guid]::NewGuid().ToString('N')
$data=[Convert]::ToBase64String([Text.Encoding]::UTF8.GetBytes((@{uri=$Uri;title=$TitlePart;id=$id}|ConvertTo-Json -Compress)))
$script=@'
. C:\AnyRemoteLab\scripts\thirdparty-window-diagnostics-v2.ps1
$data=[Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('__DATA__'))|ConvertFrom-Json
$profile=Join-Path $env:LOCALAPPDATA ('AnyRemoteAcceptance-'+$data.id)
$exe='C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe'
if(Test-Path $profile){throw 'Fresh browser profile required'}
$p=Start-Process $exe -ArgumentList @('--no-first-run','--no-default-browser-check','--disable-background-mode',('"--user-data-dir='+$profile+'"'),'--new-window',('"'+$data.uri+'"')) -WindowStyle Hidden -PassThru
$window=[LabWindows]::Wait($p.Id,'Chrome_WidgetWin_1',$data.title,20000)
@{pid=$p.Id;exe=$exe;window=$window;profile=$profile;uri=$data.uri}
'@
$app=& "$PSScriptRoot/Invoke-LabInteractiveTask.ps1" -Script $script.Replace('__DATA__',$data) -TimeoutSeconds 35
$app|Add-Member lab_config $env:ANYREMOTE_LAB_CONFIG
$record=Join-Path (Split-Path $PSScriptRoot) "artifacts/browser-application-$id.json"
$app|ConvertTo-Json -Depth 8|Set-Content $record
$app|Add-Member record $record
$app
