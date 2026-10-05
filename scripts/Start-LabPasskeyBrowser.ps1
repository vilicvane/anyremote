#Requires -Version 7.0
param([Parameter(Mandatory)][string]$Root)
$ErrorActionPreference='Stop'
if($env:COMPUTERNAME-cne'ANYREMOTE-LAB'){throw 'Dedicated VM only'}
$Root=(Resolve-Path $Root).Path
$server=Start-Process C:\AnyRemoteLab\pwsh\pwsh.exe -ArgumentList @('-NoProfile','-WindowStyle','Hidden','-File',($Root+'\Serve-LabPasskeyFixture.ps1'),'-Root',$Root) -WindowStyle Hidden -PassThru -RedirectStandardError ($Root+'\server.err')
. C:\AnyRemoteLab\scripts\thirdparty-window-diagnostics-v2.ps1
$profile=Join-Path $env:LOCALAPPDATA ('AnyRemotePasskey-'+[guid]::NewGuid().ToString('N'))
$edge='C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe'
$p=Start-Process $edge -ArgumentList @('--no-first-run','--no-default-browser-check','--disable-background-mode',('--user-data-dir="'+$profile+'"'),('--load-extension="'+$Root+'\extension"'),'--new-window','http://localhost:8765/passkey') -WindowStyle Normal -PassThru
$window=[LabWindows]::Wait($p.Id,'Chrome_WidgetWin_1','AnyRemote Passkey',15000)
@{pid=$p.Id;exe=$edge;window=$window;profile=$profile;server_pid=$server.Id}
