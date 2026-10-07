#Requires -Version 7.0
[CmdletBinding()]
param(
 [Parameter(Mandatory)][string]$Manifest,
 [string]$BinaryDirectory=(Join-Path (Split-Path $PSScriptRoot) 'target/quic-demo/release'),
 [string]$ProviderPath,
 [string]$ImeAgentDll='C:\AnyRemoteLab\scripts\ime-native-28-anyremote_ime_bridge.dll'
)
# A group has one remote session and several independently addressed APP hosts.
$ErrorActionPreference='Stop'
$members=@(Get-Content -LiteralPath $Manifest -Raw|ConvertFrom-Json)
if($members.Count -lt 2 -or $members.Count -gt 8){throw 'A demo group requires 2..8 APPs'}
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
$run=& "$PSScriptRoot/Start-LabThirdPartyDemo.ps1" @args
$run.additional_hosts=@();$run.members=@(@{title=$first.title;network_record=(Resolve-Path $first.network_record).Path;host=$run.host})
try{
 foreach($m in $members|Select-Object -Skip 1){
  $app=Get-Content -LiteralPath $m.application_record -Raw|ConvertFrom-Json
  $hostArgs=@{TargetPid=$app.pid;TargetWindow=$app.window.Hwnd;ExpectedExecutable=$app.exe;Binary=(Join-Path $BinaryDirectory 'anyremote-app-host.exe');ImeAgentDll=$ImeAgentDll;NetworkRecord=$m.network_record;PrivilegedInput=[bool]$m.privileged_input;RemoteDisplay=$true}
  if($m.microphone_endpoint){$hostArgs.MicrophoneEndpoint=$m.microphone_endpoint}
  $appHost=& "$PSScriptRoot/Start-LabSelectedAppHost.ps1" @hostArgs
  $run.additional_hosts+=@($appHost)
  $run.members+=@(@{title=$m.title;network_record=(Resolve-Path $m.network_record).Path;host=$appHost})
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
