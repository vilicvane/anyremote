#Requires -Version 7.0
param([Parameter(Mandatory)][string]$FixtureRecord)
$ErrorActionPreference='Stop'
$record=Get-Content -LiteralPath $FixtureRecord -Raw|ConvertFrom-Json
$fixture=$record.guest.fixture
$id=[Guid]::NewGuid().ToString('N')
$code=@'
$ErrorActionPreference='Stop'
try {
 Add-Type @"
using System;using System.Runtime.InteropServices;
public static class DemoForeground {
 [DllImport("user32.dll")] public static extern bool ShowWindow(IntPtr hwnd,int show);
 [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr hwnd);
 [DllImport("user32.dll")] public static extern IntPtr GetForegroundWindow();
 [DllImport("user32.dll")] public static extern uint GetWindowThreadProcessId(IntPtr hwnd,out uint pid);
}
"@
 $fixturePid=[uint32]0
 $null=[DemoForeground]::GetWindowThreadProcessId([IntPtr]__HWND__,[ref]$fixturePid)
 if($fixturePid -ne __PID__ -or (Get-Process -Id $fixturePid).ProcessName -ne 'anyremote-text-fixture'){throw 'Fixture identity changed'}
 $original=Get-Content C:\AnyRemoteLab\session-demo-v11\fixture.json -Raw|ConvertFrom-Json
 $originalPid=[uint32]0
 $null=[DemoForeground]::GetWindowThreadProcessId([IntPtr]$original.main_hwnd,[ref]$originalPid)
 if($originalPid -ne $original.pid -or (Get-Process -Id $originalPid).ProcessName -ne 'anyremote-text-fixture'){throw 'Original fixture identity changed'}
 # The session runner restores this original placement and visibility on exit.
 [void][DemoForeground]::ShowWindow([IntPtr]$original.main_hwnd,0)
 [void][DemoForeground]::SetForegroundWindow([IntPtr]__HWND__)
 $result=@{foreground=[DemoForeground]::GetForegroundWindow().ToInt64();expected=__HWND__}
}catch{$result=@{error=$_.ToString()}}
$file=Join-Path $env:TEMP 'foreground-__ID__.json'
$result|ConvertTo-Json|Set-Content ($file+'.tmp')
Move-Item -LiteralPath ($file+'.tmp') -Destination $file
'@
$code=$code.Replace('__ID__',$id).Replace('__PID__',[string][uint32]$fixture.pid).Replace('__HWND__',[string][uint64]$fixture.main_hwnd)
$encoded=[Convert]::ToBase64String([Text.Encoding]::Unicode.GetBytes($code))
$guest=@'
$ErrorActionPreference='Stop'
if($env:COMPUTERNAME -cne 'ANYREMOTE-LAB'){throw 'Dedicated VM only'}
$file=Join-Path $env:TEMP 'foreground-__ID__.json'
$watcher=[IO.FileSystemWatcher]::new((Split-Path $file),(Split-Path $file -Leaf))
$eventId='foreground-__ID__'
$null=Register-ObjectEvent $watcher -EventName Renamed -SourceIdentifier $eventId
$watcher.EnableRaisingEvents=$true
$scheduler=New-Object -ComObject Schedule.Service;$scheduler.Connect();$folder=$scheduler.GetFolder('\AnyRemoteLab')
$d=$scheduler.NewTask(0)
$d.Principal.UserId='S-1-5-21-2021229005-4121690276-505559181-1000';$d.Principal.LogonType=3;$d.Principal.RunLevel=0
$d.Settings.ExecutionTimeLimit='PT1M';$d.Settings.DisallowStartIfOnBatteries=$false;$d.Settings.StopIfGoingOnBatteries=$false
$a=$d.Actions.Create(0);$a.Path='C:\AnyRemoteLab\pwsh\pwsh.exe';$a.Arguments='-NoProfile -WindowStyle Hidden -EncodedCommand __ENCODED__'
$name='FramelessFocus-__ID__'
try{
 $task=$folder.RegisterTaskDefinition($name,$d,0x12,$d.Principal.UserId,$null,3);$null=$task.Run($null)
 if(-not(Test-Path $file)){$null=Wait-Event -SourceIdentifier $eventId -Timeout 15}
 if(-not(Test-Path $file)){throw 'Fixture activation deadline'}
 Get-Content -LiteralPath $file -Raw
}finally{
 Unregister-Event -SourceIdentifier $eventId
 Remove-Event -SourceIdentifier $eventId -ErrorAction SilentlyContinue
 $watcher.Dispose()
 $folder.DeleteTask($name,0)
}
'@
$guest=$guest.Replace('__ID__',$id).Replace('__ENCODED__',$encoded)
$reply=& "$PSScriptRoot\Invoke-LabVmRequest.ps1" -Action guestInvoke -Arguments @{script=$guest} -TimeoutSeconds 25
$result=$reply.output|ConvertFrom-Json
if(($result.PSObject.Properties.Name -contains 'error') -or $result.foreground -ne $result.expected){throw ($result|ConvertTo-Json -Compress)}
$result
