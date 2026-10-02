#Requires -Version 7.0
[CmdletBinding()]
param(
 [string]$Binary = (Join-Path (Split-Path $PSScriptRoot -Parent) 'target\checkpoint-v12\debug\examples\multiwindow_probe.exe'),
 [switch]$ActivationStudy,
 [switch]$SettingsForeground,
 [switch]$SettingsOnly,
 [string]$BaselineRecord,
 [switch]$HideBaseline,
 [switch]$ShowBaseline,
 [switch]$MaximizeBaseline,
 [switch]$Elevated
)
$ErrorActionPreference='Stop'
$repo=Split-Path $PSScriptRoot -Parent
$id=[Guid]::NewGuid().ToString('N')
$leaf="multiwindow-$id.exe"
$out=Join-Path $repo "artifacts\multiwindow\$id"
$null=New-Item -ItemType Directory -Path $out
$hash=(Get-FileHash -LiteralPath $Binary).Hash
Copy-Item -LiteralPath $Binary -Destination (Join-Path $repo "artifacts\lab-vm\exchange\files\$leaf")
$null=& "$PSScriptRoot\Invoke-LabVmRequest.ps1" -Action copyToGuest -Arguments @{hostFile=$leaf;guestPath="C:\AnyRemoteLab\scripts\$leaf"}
$script=@'
$ErrorActionPreference='Stop'
try {
 if($env:COMPUTERNAME -cne 'ANYREMOTE-LAB'){throw 'Dedicated VM only'}
 $exe='C:\AnyRemoteLab\scripts\__LEAF__'
 if((Get-FileHash $exe).Hash -cne '__HASH__'){throw 'Binary hash mismatch'}
 $out=Join-Path $env:TEMP 'multiwindow-__ID__'
 $null=New-Item -ItemType Directory -Path $out
 $report=Join-Path $out 'report.json'
 $watcher=[IO.FileSystemWatcher]::new($out,'report.json')
 $eventId='multiwindow-__ID__'
 $null=Register-ObjectEvent $watcher -EventName Renamed -SourceIdentifier $eventId
 $watcher.EnableRaisingEvents=$true
 $scheduler=New-Object -ComObject Schedule.Service;$scheduler.Connect()
 $folder=$scheduler.GetFolder('\AnyRemoteLab');$d=$scheduler.NewTask(0)
 $sid='S-1-5-21-2021229005-4121690276-505559181-1000'
 $d.Principal.UserId=$sid;$d.Principal.LogonType=3;$d.Principal.RunLevel=__RUNLEVEL__
 $d.Settings.ExecutionTimeLimit='PT2M';$d.Settings.DisallowStartIfOnBatteries=$false;$d.Settings.StopIfGoingOnBatteries=$false
 $a=$d.Actions.Create(0);$a.Path=$exe;$a.Arguments='--out "'+$out+'" __EXTRA__'
 $taskName='Multiwindow-__ID__'
 try {
  $task=$folder.RegisterTaskDefinition($taskName,$d,0x12,$sid,$null,3);$null=$task.Run($null)
  if(-not(Test-Path $report)){$null=Wait-Event -SourceIdentifier $eventId -Timeout 75}
  if(-not(Test-Path $report)){throw 'Probe report deadline; inspect owned processes before retrying'}
  @{out=$out;report=(Get-Content $report -Raw|ConvertFrom-Json);files=@(Get-ChildItem $out -File|Select-Object -ExpandProperty Name)}|ConvertTo-Json -Depth 40 -Compress
 }finally{
  Unregister-Event -SourceIdentifier $eventId
  Remove-Event -SourceIdentifier $eventId -ErrorAction SilentlyContinue
  $watcher.Dispose()
  $folder.DeleteTask($taskName,0)
 }
}catch{@{error=$_.ToString();stack=$_.ScriptStackTrace}|ConvertTo-Json -Compress}
'@
$extra=@();if($ActivationStudy){$extra+='--activation-study'};if($SettingsForeground){$extra+='--settings-foreground'}
if($SettingsOnly){$extra+='--settings-only'}
if($BaselineRecord){$baseline=Get-Content -LiteralPath $BaselineRecord -Raw|ConvertFrom-Json;$extra+=@('--baseline-hwnd',[string][uint64]$baseline.hwnd,'--baseline-pid',[string][uint32]$baseline.pid)}
if($HideBaseline){$extra+='--hide-baseline'};if($ShowBaseline){$extra+='--show-baseline'}
if($MaximizeBaseline){$extra+='--maximize-baseline'}
$script=$script.Replace('__LEAF__',$leaf).Replace('__HASH__',$hash).Replace('__ID__',$id).Replace('__RUNLEVEL__',[string][int][bool]$Elevated).Replace('__EXTRA__',($extra -join ' '))
$reply=& "$PSScriptRoot\Invoke-LabVmRequest.ps1" -Action guestInvoke -Arguments @{script=$script} -TimeoutSeconds 90
$result=$reply.output|ConvertFrom-Json
$result|ConvertTo-Json -Depth 45|Set-Content -LiteralPath (Join-Path $out 'result.json')
if($result.PSObject.Properties.Name -contains 'error'){throw $result.error}
$result.report|ConvertTo-Json -Depth 40|Set-Content -LiteralPath (Join-Path $out 'report.json')
foreach($name in $result.files){
 if($name -notmatch '^[a-z0-9-]+\.png$'){continue}
 $hostFile="$id-$name"
 $null=& "$PSScriptRoot\Invoke-LabVmRequest.ps1" -Action copyFromGuest -Arguments @{guestPath=($result.out+'\'+$name);hostFile=$hostFile} -TimeoutSeconds 20
 Copy-Item -LiteralPath (Join-Path $repo "artifacts\lab-vm\exchange\files\$hostFile") -Destination (Join-Path $out $name)
}
@{binary_sha256=$hash;guest_executable="C:\AnyRemoteLab\scripts\$leaf";guest_out=$result.out;captured_utc=[DateTime]::UtcNow.ToString('o')}|ConvertTo-Json|Set-Content (Join-Path $out 'run.json')
Write-Output (Join-Path $out 'report.json')
if($result.report.PSObject.Properties.Name -contains 'error'){throw $result.report.error}
if(-not $result.report.passed){throw 'Multiwindow observations differ from expectations; inspect report'}
