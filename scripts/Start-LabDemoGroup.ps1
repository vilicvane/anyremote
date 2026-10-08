#Requires -Version 7.0
[CmdletBinding()]
param(
 [Parameter(Mandatory)][string]$Manifest,
 [string]$BinaryDirectory=(Join-Path (Split-Path $PSScriptRoot) 'target/quic-demo/release'),
 [string]$ProviderPath,
 [switch]$IndependentDisplays,
 [string]$ImeAgentDll='C:\AnyRemoteLab\scripts\ime-native-28-anyremote_ime_bridge.dll'
)
# A group has one remote session and several independently addressed APP hosts.
$ErrorActionPreference='Stop'
$members=@(Get-Content -LiteralPath $Manifest -Raw|ConvertFrom-Json)
if($members.Count -lt 2 -or $members.Count -gt 8){throw 'A demo group requires 2..8 APPs'}
if($IndependentDisplays -and $members.Count -gt 4){throw 'The lab driver supports at most four independent displays'}
$endpoints=@();$identities=@();$processes=@()
foreach($m in $members){
 $network=Get-Content -LiteralPath $m.network_record -Raw|ConvertFrom-Json
 if($network.listen -in $endpoints){throw 'Each APP requires its own QUIC listening endpoint'}
 $endpoints+=$network.listen
 $app=Get-Content -LiteralPath $m.application_record -Raw|ConvertFrom-Json
 if($app.pid -in $processes){throw 'Use one connection per APP process; its related windows share that connection'}
 $processes+=$app.pid
 $identity="$($app.pid):$($app.window.Hwnd)"
 if($identity -in $identities){throw 'Duplicate APP window'};$identities+=$identity
}
$first=$members[0]
$args=@{ApplicationRecord=$first.application_record;AdditionalRecords=@($members|Select-Object -Skip 1|ForEach-Object application_record);ImeAgentDll=$ImeAgentDll;BinaryDirectory=$BinaryDirectory;NetworkRecord=$first.network_record;Title=$first.title;PrivilegedInput=[bool]$first.privileged_input}
if($first.microphone_endpoint){$args.MicrophoneEndpoint=$first.microphone_endpoint}
if($ProviderPath){$args.ProviderPath=$ProviderPath}
if($IndependentDisplays){$args.RemoteDisplayIndex=0}
$run=& "$PSScriptRoot/Start-LabThirdPartyDemo.ps1" @args
$run.additional_hosts=@();$run.members=@(@{title=$first.title;network_record=(Resolve-Path $first.network_record).Path;host=$run.host;content_scale_percent=$first.content_scale_percent})
try{
 if($IndependentDisplays){
  $probe=Join-Path $BinaryDirectory 'examples/remote_display_topology.exe'
  $leaf='topology-'+[Guid]::NewGuid().ToString('N')+'.exe'
  $destination='C:\AnyRemoteLab\scripts\'+$leaf
  Copy-Item $probe (Join-Path (Split-Path $PSScriptRoot) ('artifacts/lab-vm/exchange/files/'+$leaf))
  $null=& "$PSScriptRoot/Invoke-LabVmRequest.ps1" -Action copyToGuest -Arguments @{hostFile=$leaf;guestPath=$destination}
  $dpis=(@(96)*$members.Count)-join ','
  $output=$destination+'.json'
  $configure="`$p=Start-Process '$destination' -ArgumentList '--dpis $dpis --out $output' -WindowStyle Hidden -Wait -PassThru; Get-Content '$output' -Raw"
  $topology=(& "$PSScriptRoot/Invoke-LabInteractiveTask.ps1" -Script $configure)|ConvertFrom-Json
  if(-not $topology.ok){throw $topology.error}
  $run.display_topology=$topology.result
 }
 for($i=1;$i -lt $members.Count;$i++){
  $m=$members[$i]
  $app=Get-Content -LiteralPath $m.application_record -Raw|ConvertFrom-Json
  $hostArgs=@{TargetPid=$app.pid;TargetWindow=$app.window.Hwnd;ExpectedExecutable=$app.exe;Binary=(Join-Path $BinaryDirectory 'anyremote-app-host.exe');ImeAgentDll=$ImeAgentDll;NetworkRecord=$m.network_record;PrivilegedInput=[bool]$m.privileged_input;RemoteDisplay=$true}
  if($m.microphone_endpoint){$hostArgs.MicrophoneEndpoint=$m.microphone_endpoint}
  if($IndependentDisplays){$hostArgs.RemoteDisplayIndex=$i}
  $appHost=& "$PSScriptRoot/Start-LabSelectedAppHost.ps1" @hostArgs
  $run.additional_hosts+=@($appHost)
  $run.members+=@(@{title=$m.title;network_record=(Resolve-Path $m.network_record).Path;host=$appHost;content_scale_percent=$m.content_scale_percent})
  # Persist each acquired process before acquiring the next resource.
  $run|ConvertTo-Json -Depth 16|Set-Content $run.record
 }
 $run|ConvertTo-Json -Depth 16|Set-Content $run.record
 $run
}catch{
 $failure=$_
 $run|ConvertTo-Json -Depth 16|Set-Content $run.record
 try{$null=& "$PSScriptRoot/Restore-LabThirdPartySession.ps1" -Record $run.record}catch{$_|Out-String|Set-Content (Join-Path (Split-Path $run.record) 'group-startup-cleanup-error.txt')}
 throw $failure
}
