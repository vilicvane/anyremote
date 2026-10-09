#Requires -Version 7.0
[CmdletBinding()]
param(
 [string]$Binary = (Join-Path (Split-Path $PSScriptRoot -Parent) 'target\checkpoint-v12\debug\anyremote-text-fixture.exe'),
 [ValidateRange(1,65535)][Nullable[int]]$SessionId
)
$ErrorActionPreference='Stop'
$repo=Split-Path $PSScriptRoot -Parent
$id=[Guid]::NewGuid().ToString('N')
$leaf="baseline-$id.exe"
$hash=(Get-FileHash $Binary).Hash
Copy-Item $Binary (Join-Path $repo "artifacts\lab-vm\exchange\files\$leaf")
$null=& "$PSScriptRoot\Invoke-LabVmRequest.ps1" -Action copyToGuest -Arguments @{hostFile=$leaf;guestPath="C:\AnyRemoteLab\scripts\$leaf"}
$guest=@'
try {
 $ErrorActionPreference='Stop'
 if($env:COMPUTERNAME -cne 'ANYREMOTE-LAB'){throw 'Dedicated VM only'}
 $source='C:\AnyRemoteLab\scripts\__LEAF__';if((Get-FileHash $source).Hash -cne '__HASH__'){throw 'Hash mismatch'}
 $state='C:\AnyRemoteLab\session-demo-v11\fixture.json'
 if(Test-Path $state){
  $old=Get-Content $state -Raw|ConvertFrom-Json
  if(Get-Process -Id $old.pid -ErrorAction SilentlyContinue){throw 'Previous fixture PID still exists'}
  Move-Item -LiteralPath $state -Destination ($state+'.before-__ID__')
 }
 $dir='C:\AnyRemoteLab\baseline-__ID__';$null=New-Item -ItemType Directory $dir
 $exe=$dir+'\anyremote-text-fixture.exe';Copy-Item $source $exe
 $w=New-Object IO.FileSystemWatcher (Split-Path $state),'fixture.json'
 $eventId='Baseline-__ID__';$null=Register-ObjectEvent $w Renamed -SourceIdentifier $eventId;$w.EnableRaisingEvents=$true
 $s=New-Object -ComObject Schedule.Service;$s.Connect();$folder=$s.GetFolder('\AnyRemoteLab');$d=$s.NewTask(0)
 $sid=(Get-LocalUser -Name 'AnyRemoteLab').SID.Value;$d.Principal.UserId=$sid;$d.Principal.LogonType=3;$d.Principal.RunLevel=0
 $d.Settings.ExecutionTimeLimit='PT2H';$d.Settings.DisallowStartIfOnBatteries=$false;$d.Settings.StopIfGoingOnBatteries=$false
 $a=$d.Actions.Create(0);$a.Path=$exe;$a.Arguments='--state-file "'+$state+'" --activate';$a.WorkingDirectory=$dir
 $task=$folder.RegisterTaskDefinition($eventId,$d,0x12,$sid,$null,3)
 try {
  __RUN_TASK__
  if(-not(Test-Path $state)){$null=Wait-Event -SourceIdentifier $eventId -Timeout 15}
  if(-not(Test-Path $state)){throw ('Baseline not ready; task result='+$task.LastTaskResult)}
  $r=Get-Content $state -Raw|ConvertFrom-Json
  @{pid=$r.pid;hwnd=$r.main_hwnd;running=$r.running;task=$eventId;exe=$exe;state=$state}|ConvertTo-Json -Compress
 }finally{Unregister-Event $eventId;$w.Dispose()}
}catch{@{error=$_.Exception.Message;stack=$_.ScriptStackTrace}|ConvertTo-Json -Compress}
'@
$guest=$guest.Replace('__ID__',$id).Replace('__LEAF__',$leaf).Replace('__HASH__',$hash)
$guest=$guest.Replace('__RUN_TASK__',$(if($null -ne $SessionId){'$null=$task.RunEx($null,4,'+$SessionId+',$null)'}else{'$null=$task.Run($null)'}))
$reply=& "$PSScriptRoot\Invoke-LabVmRequest.ps1" -Action guestInvoke -Arguments @{script=$guest} -TimeoutSeconds 30
$result=$reply.output|ConvertFrom-Json
if($result.PSObject.Properties.Name -contains 'error'){throw $result.error}
$out=Join-Path $repo "artifacts\baseline-$id.json"
$result|ConvertTo-Json|Set-Content $out
$result|Add-Member -NotePropertyName record -NotePropertyValue $out
$result|ConvertTo-Json
