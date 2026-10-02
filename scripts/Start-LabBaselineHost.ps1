#Requires -Version 7.0
[CmdletBinding()]
param(
 [Parameter(Mandatory)][string]$BaselineRecord,
 [string]$Binary=(Join-Path (Split-Path $PSScriptRoot -Parent) 'target\checkpoint-v12\debug\anyremote-app-host.exe')
)
$ErrorActionPreference='Stop'
$repo=Split-Path $PSScriptRoot -Parent
$baseline=Get-Content -LiteralPath $BaselineRecord -Raw|ConvertFrom-Json
$id=[Guid]::NewGuid().ToString('N');$leaf="baseline-host-$id.exe";$hash=(Get-FileHash $Binary).Hash
Copy-Item $Binary (Join-Path $repo "artifacts\lab-vm\exchange\files\$leaf")
$null=& "$PSScriptRoot\Invoke-LabVmRequest.ps1" -Action copyToGuest -Arguments @{hostFile=$leaf;guestPath="C:\AnyRemoteLab\scripts\$leaf"}
$script=@'
try {
 $ErrorActionPreference='Stop';if($env:COMPUTERNAME -cne 'ANYREMOTE-LAB'){throw 'Dedicated VM only'}
 $exe='C:\AnyRemoteLab\scripts\__LEAF__';if((Get-FileHash $exe).Hash -cne '__HASH__'){throw 'Hash mismatch'}
 $p=Get-Process -Id __PID__;if($p.ProcessName -ne 'anyremote-text-fixture' -or $p.SessionId -ne 2){throw 'Unexpected baseline process'}
 $out=Join-Path $env:TEMP 'baseline-host-__ID__';$null=New-Item -ItemType Directory $out;$ready=Join-Path $out 'ready.json'
 $w=New-Object IO.FileSystemWatcher $out,'ready.json';$eventId='BaselineHost-__ID__'
 $null=Register-ObjectEvent $w Created -SourceIdentifier $eventId;$w.EnableRaisingEvents=$true
 $s=New-Object -ComObject Schedule.Service;$s.Connect();$f=$s.GetFolder('\AnyRemoteLab');$d=$s.NewTask(0)
 $sid='S-1-5-21-2021229005-4121690276-505559181-1000';$d.Principal.UserId=$sid;$d.Principal.LogonType=3;$d.Principal.RunLevel=0
 $d.Settings.ExecutionTimeLimit='PT30M';$d.Settings.DisallowStartIfOnBatteries=$false;$d.Settings.StopIfGoingOnBatteries=$false
 $a=$d.Actions.Create(0);$a.Path=$exe;$a.Arguments='--hwnd __HWND__ --pid __PID__ --service b8f17f92-eba9-4ed8-871f-93601ed34276 --token-file C:\AnyRemoteLab\app-demo-b8f17f92\session-token.txt --out "'+$out+'" --seconds 1500 --sync-remote-display'
 $task=$f.RegisterTaskDefinition($eventId,$d,0x12,$sid,$null,3)
 try {
  $null=$task.Run($null);if(-not(Test-Path $ready)){$null=Wait-Event $eventId -Timeout 15}
  if(-not(Test-Path $ready)){throw ('Host readiness failed; task='+$task.LastTaskResult)}
  @{task=$eventId;exe=$exe;out=$out;ready=(Get-Content $ready -Raw|ConvertFrom-Json)}|ConvertTo-Json -Depth 5 -Compress
 }finally{Unregister-Event $eventId;$w.Dispose()}
}catch{@{error=$_.Exception.Message;stack=$_.ScriptStackTrace}|ConvertTo-Json -Compress}
'@
$script=$script.Replace('__ID__',$id).Replace('__LEAF__',$leaf).Replace('__HASH__',$hash).Replace('__PID__',[string][uint32]$baseline.pid).Replace('__HWND__',[string][uint64]$baseline.hwnd)
$reply=& "$PSScriptRoot\Invoke-LabVmRequest.ps1" -Action guestInvoke -Arguments @{script=$script} -TimeoutSeconds 30
$result=$reply.output|ConvertFrom-Json
if($result.PSObject.Properties.Name -contains 'error'){throw $result.error}
$result|Add-Member -NotePropertyName binary_sha256 -NotePropertyValue $hash
$record=Join-Path $repo "artifacts\baseline-host-$id.json"
$result|ConvertTo-Json -Depth 6|Set-Content $record
$result|Add-Member -NotePropertyName record -NotePropertyValue $record
$result|ConvertTo-Json -Depth 6
