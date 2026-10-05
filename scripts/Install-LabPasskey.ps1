#Requires -Version 7.0
param([Parameter(Mandatory)][string]$Root)
$ErrorActionPreference='Stop'
if($env:COMPUTERNAME-cne'ANYREMOTE-LAB'){throw 'Dedicated VM only'}
$Root=(Resolve-Path $Root).Path
$extension=Join-Path $Root 'extension'
$origin=(Get-Content (Join-Path $extension 'origin.txt') -Raw).Trim()
if($origin-cnotmatch '^chrome-extension://[a-p]{32}/$'){throw 'Invalid extension identity'}
$binary=Join-Path $Root 'anyremote-passkey-bridge.exe'
if(-not(Test-Path $binary)){throw 'Native bridge missing'}
$manifest=Join-Path $Root 'com.anyremote.passkey.json'
@{name='com.anyremote.passkey';description='AnyRemote session Passkey bridge';path=$binary;type='stdio';allowed_origins=@($origin)}|ConvertTo-Json -Depth 3|Set-Content $manifest
$key='HKCU:\Software\Microsoft\Edge\NativeMessagingHosts\com.anyremote.passkey'
$null=New-Item $key -Force
Set-Item $key -Value $manifest
@{manifest=$manifest;extension=$extension;origin=$origin}
