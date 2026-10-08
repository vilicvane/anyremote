#Requires -Version 7.0
[CmdletBinding()]
param([Parameter(Mandatory)][string]$Record,[switch]$Frameless,[switch]$Exchange,[ValidateRange(0,240)][int]$MaxFps=60)
$ErrorActionPreference='Stop'
. "$PSScriptRoot/LabEnvironment.ps1"
. "$PSScriptRoot/LabVisibleClient.ps1"
$run=Get-Content -LiteralPath $Record -Raw|ConvertFrom-Json
Use-LabRecord $run
if($run.members.Count -lt 2){throw 'A prepared demo group is required'}
if($run.PSObject.Properties.Name -contains 'clients'){throw 'Group has already been shown; prepare a fresh run'}
if(Get-Process anyremote-app-client -ErrorAction SilentlyContinue){throw 'Another demo client is running outside this group'}
$clients=@();$watcher=$null
try{
 foreach($i in 0..($run.members.Count-1)){
  $member=$run.members[$i]
  $config=@{client_binary=$run.client_binary;client_sha256=$run.client_sha256;network_record=$member.network_record;title=$member.title;content_scale_percent=$run.content_scale_percent}
  if($member.content_scale_percent){$config.content_scale_percent=$member.content_scale_percent}
  # Windows WebAuthn is a session-wide channel: one explicit owner, never a race
  # between APP connections to claim its exclusive named pipe.
  $clients+=@(Start-LabVisibleClient -Run $config -Out (Join-Path (Split-Path $Record) "client-$i") -Frameless:$Frameless -Exchange:$Exchange -NoPasskey:($i -ne 0) -MaxFps $MaxFps)
  $run|Add-Member clients $clients -Force
  $run|ConvertTo-Json -Depth 16|Set-Content $Record
 }
 $pwsh=(Get-Process -Id $PID).Path
 $watcher=Start-Process $pwsh -ArgumentList @('-NoProfile','-WindowStyle','Hidden','-File',('"'+(Join-Path $PSScriptRoot 'Watch-LabThirdPartyClient.ps1')+'"'),'-Record',('"'+(Resolve-Path $Record).Path+'"')) -WindowStyle Hidden -PassThru
 $readyWatch=[IO.FileSystemWatcher]::new((Split-Path $Record));$readyWatch.IncludeSubdirectories=$true;$readyWatch.EnableRaisingEvents=$true
 try{
  $deadline=[DateTime]::UtcNow.AddSeconds(30)
  while($true){
   $ready=0
   foreach($client in $clients){
    $file=Join-Path $client.out 'client-status.json'
    if(Test-Path $file){
     $stream=[IO.File]::Open($file,'Open','Read',([IO.FileShare]::ReadWrite-bor[IO.FileShare]::Delete));$reader=[IO.StreamReader]::new($stream)
     try{$state=$reader.ReadToEnd()|ConvertFrom-Json}finally{$reader.Dispose()}
     if(-not$state.running){throw $state.message}
     if($state.connected-and$state.viewport_ready){$ready++}
    }
   }
   if($ready-eq$clients.Count){break}
   $left=[int]($deadline-[DateTime]::UtcNow).TotalMilliseconds;if($left-le0){throw 'Group client readiness deadline'}
   $null=$readyWatch.WaitForChanged([IO.WatcherChangeTypes]::All,$left)
  }
 }finally{$readyWatch.Dispose()}
 [LabClientLauncher]::Tile([uint32[]]@($clients|ForEach-Object client_pid))
 @{clients=$clients;watcher_pid=$watcher.Id;record=$Record}
}catch{
 $failure=$_
 foreach($c in $clients){$p=Get-Process -Id $c.client_pid -ErrorAction SilentlyContinue;if($p-and$p.StartTime.ToUniversalTime().Ticks-eq$c.client_start_ticks){Stop-Process -Id $p.Id;$p.WaitForExit()}}
 # Once started, the watcher is the sole restoration owner, including failure.
 if($watcher){$null=$watcher.WaitForExit(60000)}else{try{$null=& "$PSScriptRoot/Restore-LabThirdPartySession.ps1" -Record $Record}catch{$_|Out-String|Set-Content (Join-Path (Split-Path $Record) 'group-show-cleanup-error.txt')}}
 throw $failure
}
