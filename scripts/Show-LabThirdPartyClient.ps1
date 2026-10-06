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
$exe=$run.client_binary
if(-not $exe -or (Get-FileHash -LiteralPath $exe).Hash -cne $run.client_sha256){throw 'Prepare a new demo with its matching, verified client binary'}
$out=Join-Path (Split-Path $Record) 'client'
if(Test-Path $out){throw 'Client output exists; prepare a new demo run'}
$args=@('--vm',$lab.vm_id,'--service','b8f17f92-eba9-4ed8-871f-93601ed34276','--token-file',($lab.token_file),'--out',$out,'--window-title',('AnyRemote - '+$run.title))
if($run.network_record){
 $network=Get-Content -LiteralPath $run.network_record -Raw|ConvertFrom-Json
 $args=@('--connect',$network.connect,'--server-cert',$network.certificate,'--token-file',$lab.token_file,'--out',$out,'--window-title',('AnyRemote - '+$run.title))
 if($network.PSObject.Properties.Name -contains 'congestion'){
  if($network.congestion -notin @('cubic','bbr')){throw 'Invalid QUIC congestion controller'}
  $args+=@('--quic-congestion',$network.congestion)
 }
}
if($run.content_scale_percent){$args+=@('--content-scale-percent',[string]$run.content_scale_percent)}
if($Frameless){$args+='--frameless'}
if($Exchange){$args+='--exchange'}
$args+=@('--max-fps',[string]$MaxFps)
. "$PSScriptRoot/LabClientLauncher.ps1"
$client=Get-Process -Id ([LabClientLauncher]::Start($exe,$args,$repo))
$run|Add-Member client_pid $client.Id
$run|Add-Member client_start_ticks $client.StartTime.ToUniversalTime().Ticks
$run|Add-Member max_fps $MaxFps
$run|ConvertTo-Json -Depth 14|Set-Content $Record
$pwsh=(Get-Process -Id $PID).Path
$watcher=Start-Process $pwsh -ArgumentList @('-NoProfile','-WindowStyle','Hidden','-File',('"'+(Join-Path $PSScriptRoot 'Watch-LabThirdPartyClient.ps1')+'"'),'-Record',('"'+(Resolve-Path $Record).Path+'"')) -WindowStyle Hidden -PassThru
@{client_pid=$client.Id;watcher_pid=$watcher.Id;record=$Record;title=('AnyRemote - '+$run.title);frameless=[bool]$Frameless}
