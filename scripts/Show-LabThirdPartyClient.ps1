#Requires -Version 7.0
[CmdletBinding()]
param([Parameter(Mandatory)][string]$Record,[switch]$Frameless,[switch]$Exchange,[ValidateRange(0,240)][int]$MaxFps=60)
$ErrorActionPreference='Stop'
. "$PSScriptRoot/LabEnvironment.ps1"
$repo=Split-Path $PSScriptRoot -Parent
$run=Get-Content -LiteralPath $Record -Raw|ConvertFrom-Json
Use-LabRecord $run
$lab=Get-LabConfiguration
if(Get-Process anyremote-app-client -ErrorAction SilentlyContinue){throw 'Close the existing client before showing this APP'}
. "$PSScriptRoot/LabVisibleClient.ps1"
$client=Start-LabVisibleClient -Run $run -Out (Join-Path (Split-Path $Record) 'client') -Frameless:$Frameless -Exchange:$Exchange -MaxFps $MaxFps
$run|Add-Member client_pid $client.client_pid
$run|Add-Member client_start_ticks $client.client_start_ticks
$run|Add-Member max_fps $MaxFps
$run|ConvertTo-Json -Depth 14|Set-Content $Record
$pwsh=(Get-Process -Id $PID).Path
$watcher=Start-Process $pwsh -ArgumentList @('-NoProfile','-WindowStyle','Hidden','-File',('"'+(Join-Path $PSScriptRoot 'Watch-LabThirdPartyClient.ps1')+'"'),'-Record',('"'+(Resolve-Path $Record).Path+'"')) -WindowStyle Hidden -PassThru
@{client_pid=$client.client_pid;watcher_pid=$watcher.Id;record=$Record;title=('AnyRemote - '+$run.title);frameless=[bool]$Frameless}
