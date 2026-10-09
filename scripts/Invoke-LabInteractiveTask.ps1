#Requires -Version 7.0
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$Script,
    [ValidateRange(5,120)][int]$TimeoutSeconds = 30,
    [ValidateRange(1,65535)][Nullable[int]]$SessionId,
    [switch]$Elevated
)
# Run one ordinary-user diagnostic on the dedicated VM's interactive desktop.
# Results use an atomic rename and FileSystemWatcher, never periodic polling.
$ErrorActionPreference = 'Stop'
$id = [Guid]::NewGuid().ToString('N')
$payload = [Convert]::ToBase64String([Text.Encoding]::UTF8.GetBytes($Script))
$wrapper = @'
$ErrorActionPreference='Stop'
$resultPath=Join-Path $env:TEMP 'interactive-__ID__.json'
try {
 if($env:COMPUTERNAME -cne 'ANYREMOTE-LAB'){throw 'Dedicated VM only'}
 $script=[Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('__PAYLOAD__'))
 $result=@{ok=$true;output=@(& ([scriptblock]::Create($script)))}
}catch{$result=@{ok=$false;error=$_.ToString();stack=$_.ScriptStackTrace}}
$result|ConvertTo-Json -Depth 35|Set-Content -LiteralPath ($resultPath+'.pending') -Encoding utf8
[IO.File]::Move($resultPath+'.pending',$resultPath)
'@
$wrapper = $wrapper.Replace('__ID__',$id).Replace('__PAYLOAD__',$payload)
$encoded = [Convert]::ToBase64String([Text.Encoding]::UTF8.GetBytes($wrapper))
$guest = @'
try {
 $ErrorActionPreference='Stop';if($env:COMPUTERNAME -cne 'ANYREMOTE-LAB'){throw 'Dedicated VM only'}
 $report=Join-Path $env:TEMP 'interactive-__ID__.json';$name='Interactive-__ID__'
 $scriptPath=Join-Path $env:TEMP 'interactive-__ID__.ps1'
 # A script file avoids Windows' command-line length limit for diagnostics
 # that include several complete window/session records.
 [IO.File]::WriteAllBytes($scriptPath,[Convert]::FromBase64String('__ENCODED__'))
 $w=New-Object IO.FileSystemWatcher (Split-Path $report),(Split-Path $report -Leaf)
 $null=Register-ObjectEvent $w Renamed -SourceIdentifier $name;$w.EnableRaisingEvents=$true
 $s=New-Object -ComObject Schedule.Service;$s.Connect();$f=$s.GetFolder('\AnyRemoteLab');$d=$s.NewTask(0)
 $sid=(Get-LocalUser -Name 'AnyRemoteLab').SID.Value
 $d.Principal.UserId=$sid;$d.Principal.LogonType=3;$d.Principal.RunLevel=__RUNLEVEL__
 $d.Settings.ExecutionTimeLimit='PT3M';$d.Settings.DisallowStartIfOnBatteries=$false;$d.Settings.StopIfGoingOnBatteries=$false
 $a=$d.Actions.Create(0);$a.Path='C:\AnyRemoteLab\pwsh\pwsh.exe';$a.Arguments='-NoProfile -WindowStyle Hidden -File "'+$scriptPath+'"'
 try {
  $task=$f.RegisterTaskDefinition($name,$d,0x12,$sid,$null,3)
  __RUN_TASK__
  if(-not(Test-Path $report)){$null=Wait-Event $name -Timeout __TIMEOUT__}
  if(-not(Test-Path $report)){throw ('Interactive outcome unknown; task='+$name+' result='+$task.LastTaskResult)}
  # Windows PowerShell's worker stdout can lose non-ASCII text. Preserve the
  # complete UTF-8 result as ASCII through that existing management channel.
  $stream=[IO.File]::Open($report,[IO.FileMode]::Open,[IO.FileAccess]::Read,([IO.FileShare]::ReadWrite -bor [IO.FileShare]::Delete))
  try {$bytes=[IO.MemoryStream]::new();$stream.CopyTo($bytes);@{payload=[Convert]::ToBase64String($bytes.ToArray())}|ConvertTo-Json -Compress}
  finally {$stream.Dispose();if($bytes){$bytes.Dispose()}}
 }finally{
  Unregister-Event $name;$w.Dispose();$f.DeleteTask($name,0)
  # Preserve the script if the task's outcome is unknown.
  if(Test-Path $report){Remove-Item -LiteralPath $scriptPath}
 }
}catch{@{ok=$false;error=$_.Exception.Message}|ConvertTo-Json -Compress}
'@
$guest=$guest.Replace('__ID__',$id).Replace('__ENCODED__',$encoded).Replace('__TIMEOUT__',[string]$TimeoutSeconds)
$guest=$guest.Replace('__RUNLEVEL__',$(if($Elevated){'1'}else{'0'}))
$guest=$guest.Replace('__RUN_TASK__',$(if($null -ne $SessionId){'$null=$task.RunEx($null,4,'+$SessionId+',$null)'}else{'$null=$task.Run($null)'}))
$reply=& "$PSScriptRoot\Invoke-LabVmRequest.ps1" -Action guestInvoke -Arguments @{script=$guest} -TimeoutSeconds ($TimeoutSeconds+10)
$result=$reply.output|ConvertFrom-Json
if($result.PSObject.Properties.Name -contains 'payload'){
    $result=[Text.Encoding]::UTF8.GetString([Convert]::FromBase64String($result.payload))|ConvertFrom-Json
}
if(-not $result.ok){throw $result.error}
$result.output
