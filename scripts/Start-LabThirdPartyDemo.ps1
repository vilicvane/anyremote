#Requires -Version 7.0
[CmdletBinding()]
param(
 [Parameter(Mandatory)][string]$ApplicationRecord,
 [Parameter(Mandatory)][string]$ImeAgentDll,
 [string]$MicrophoneEndpoint,
 [string]$NetworkRecord,
 [string]$ProviderPath,
 [switch]$PrivilegedInput,
 [string[]]$AdditionalRecords=@(),
 [ValidatePattern('^[a-zA-Z0-9 .+-]+$')][string]$Title='Third-party APP',
 [ValidateRange(100,500)][int]$ContentScalePercent,
 [ValidateRange(0,3)][Nullable[int]]$RemoteDisplayIndex,
 [string]$BinaryDirectory=(Join-Path (Split-Path $PSScriptRoot -Parent) 'target\release')
)
# Prepare a selected, already-running lab APP. Showing the host GUI is a separate step.
$ErrorActionPreference='Stop'
. "$PSScriptRoot/LabEnvironment.ps1"
$repo=Split-Path $PSScriptRoot -Parent
$hostBinary=(Resolve-Path (Join-Path $BinaryDirectory 'anyremote-app-host.exe')).Path
$clientBinary=(Resolve-Path (Join-Path $BinaryDirectory 'anyremote-app-client.exe')).Path
$clientHash=(Get-FileHash $clientBinary).Hash
$null=Resolve-Path (Join-Path $BinaryDirectory 'anyremote_window_agent.dll')
$selected=Get-Content -LiteralPath $ApplicationRecord -Raw|ConvertFrom-Json
# New APP records carry their own VM selection. Legacy records keep the caller's
# explicitly selected backend, matching the other lab entry points.
if($selected.PSObject.Properties.Name -contains 'lab_config'){Use-LabRecord $selected}
$apps=@($selected)
foreach($file in $AdditionalRecords){
 $additional=Get-Content -LiteralPath $file -Raw|ConvertFrom-Json
 if($additional.PSObject.Properties.Name -contains 'lab_config' -and [string]$additional.lab_config -cne [string]$env:ANYREMOTE_LAB_CONFIG){throw 'APP records belong to different lab configurations'}
 $apps+=$additional
}
$identities=@($apps|ForEach-Object {@{pid=$_.pid;exe=$_.exe;hwnd=$_.window.Hwnd}})
$data=[Convert]::ToBase64String([Text.Encoding]::UTF8.GetBytes((ConvertTo-Json -InputObject $identities -Depth 3 -Compress)))
$script=@'
. C:\AnyRemoteLab\scripts\thirdparty-window-diagnostics-v2.ps1
$apps=[Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('__APPS__'))|ConvertFrom-Json
foreach($app in $apps){
 $p=Get-Process -Id $app.pid
 if($p.Path -cne $app.exe){throw 'Selected APP process identity changed'}
 $w=[LabWindows]::Read($app.hwnd)
 if($w.Pid -ne $p.Id -or -not $w.Visible -or $w.Iconic){throw 'Selected APP window is unavailable'}
 @{window=$w;placement=[LabWindows]::SavePlacement($w.Hwnd)}
}
'@
$before=@(& "$PSScriptRoot\Invoke-LabInteractiveTask.ps1" -Script $script.Replace('__APPS__',$data))
$id=[Guid]::NewGuid().ToString('N');$out=Join-Path $repo "artifacts\third-party-demo\$id"
$null=New-Item -ItemType Directory $out
$record=Join-Path $out 'run.json'
$sessionArgs=@{SessionOnly=$true}
if($ProviderPath){$sessionArgs.ProviderPath=$ProviderPath}
$session=& "$PSScriptRoot\Start-LabSessionClient.ps1" @sessionArgs|ConvertFrom-Json
try {
 $appHost=& "$PSScriptRoot\Start-LabSelectedAppHost.ps1" -TargetPid $selected.pid -TargetWindow $selected.window.Hwnd -ExpectedExecutable $selected.exe -RemoteDisplay -RemoteDisplayIndex $RemoteDisplayIndex -ImeAgentDll $ImeAgentDll -Binary $hostBinary -MicrophoneEndpoint $MicrophoneEndpoint -NetworkRecord $NetworkRecord -PrivilegedInput:$PrivilegedInput
 $run=@{session=$session;host=$appHost;apps=$before;title=$Title;content_scale_percent=$ContentScalePercent;record=$record;client_binary=$clientBinary;client_sha256=$clientHash;ime_agent_dll=$ImeAgentDll;remote_display=$true;lab_config=$env:ANYREMOTE_LAB_CONFIG;microphone_endpoint=$MicrophoneEndpoint}
 if($NetworkRecord){$run.network_record=(Resolve-Path $NetworkRecord).Path}
 $run|ConvertTo-Json -Depth 14|Set-Content $record
 $run
}catch{
 $restore=& "$PSScriptRoot\Stop-LabSessionClient.ps1" -RunName $session.run
 $restore|Set-Content (Join-Path $out 'startup-restoration.json')
 throw
}
