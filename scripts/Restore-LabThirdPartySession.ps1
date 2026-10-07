#Requires -Version 7.0
[CmdletBinding()]
param([Parameter(Mandatory)][string]$Record)
$ErrorActionPreference='Stop'
$run=Get-Content -LiteralPath $Record -Raw|ConvertFrom-Json
. "$PSScriptRoot/LabEnvironment.ps1"
Use-LabRecord $run
$sessionResult=& "$PSScriptRoot\Stop-LabSessionClient.ps1" -RunName $run.session.run
$sessionResult|Set-Content (Join-Path (Split-Path $Record) 'session-restoration.json')
$sessionResult=$sessionResult|ConvertFrom-Json
$baselineFailed=$sessionResult.cleanup_errors.Count -or -not $sessionResult.app_restoration.verified
$encoded=[Convert]::ToBase64String([Text.Encoding]::UTF8.GetBytes(($run|ConvertTo-Json -Depth 12 -Compress)))
$script=@'
. C:\AnyRemoteLab\scripts\thirdparty-window-diagnostics-v2.ps1
$record=[Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('__RECORD__'))|ConvertFrom-Json
Add-Type @"
using System;using System.Runtime.InteropServices;
public static class AppRestore {
 [DllImport("kernel32.dll")] public static extern uint WTSGetActiveConsoleSessionId();
 [DllImport("user32.dll",SetLastError=true)] public static extern bool SetWindowPos(IntPtr h,IntPtr after,int x,int y,int w,int hgt,uint flags);
}
"@
$held=@(1,2,4,5,6,16,17,18,91,92,160,161,162,163,164,165|Where-Object {([int][LabWindows]::GetAsyncKeyState($_)-band 32768)-ne 0})
if($held.Count){throw 'Input remains held; leaving host alive for cleanup'}
$hosts=@($record.host)
if($record.PSObject.Properties.Name -contains 'additional_hosts'){$hosts+=@($record.additional_hosts)}
$helperReports=@()
foreach($sourceHost in $hosts){
 $hostProcess=Get-Process -Id $sourceHost.pid -ErrorAction SilentlyContinue
 if($hostProcess){if($hostProcess.Path -cne $sourceHost.exe){throw 'Host PID was reused'};Stop-Process -Id $hostProcess.Id;$hostProcess.WaitForExit()}
 $helperReport=$null
 if($sourceHost.PSObject.Properties.Name -contains 'input_helper'){
  $helper=$sourceHost.input_helper
  $p=Get-Process -Id $helper.pid -ErrorAction SilentlyContinue
  if($p){if($p.Path-cne$helper.exe){throw 'Input helper PID was reused'};if(-not$p.WaitForExit(10000)){throw 'Input helper is still cleaning up'}}
  $helperReport=Get-Content $helper.report -Raw|ConvertFrom-Json
  if($helperReport.error-or$helperReport.pending_releases-ne0){throw ('Input helper cleanup: '+($helperReport|ConvertTo-Json -Compress))}
  $helperReports+=@($helperReport)
 }
}
$results=@()
foreach($app in $record.apps){
 try {
  $before=$app.window;$current=[LabWindows]::Read($before.Hwnd)
  if($current.Pid -ne $before.Pid){$results+=@{hwnd=$before.Hwnd;status='original_window_closed'};continue}
  if((Get-Process -Id $before.Pid).SessionId -ne [AppRestore]::WTSGetActiveConsoleSessionId()){throw 'APP session is not the console'}
  $null=[LabWindows]::Restore($before.Hwnd,$before.Pid,$app.placement)
  $b=$before.Bounds
  $flags=0x14 -bor $(if($before.Visible){0x40}else{0x80})
  if(-not [AppRestore]::SetWindowPos([IntPtr]$before.Hwnd,[IntPtr]::Zero,$b.Left,$b.Top,($b.Right-$b.Left),($b.Bottom-$b.Top),$flags)){throw 'Restore original outer bounds failed'}
  $after=[LabWindows]::Read($before.Hwnd)
  $verified=$after.Visible -eq $before.Visible -and $after.Dpi -eq $before.Dpi -and $after.Client.Right -eq $before.Client.Right -and $after.Client.Bottom -eq $before.Client.Bottom -and $after.Bounds.Left -eq $before.Bounds.Left -and $after.Bounds.Top -eq $before.Bounds.Top -and $after.Bounds.Right -eq $before.Bounds.Right -and $after.Bounds.Bottom -eq $before.Bounds.Bottom
  $results+=@{before=$before;after=$after;verified=$verified}
 }catch{$results+=@{hwnd=$app.window.Hwnd;error=$_.Exception.Message}}
}
@{apps=$results;held_keys=$held;host_stopped=$true;input_helper=$helperReport;input_helpers=$helperReports;hosts_stopped=$hosts.Count}
'@
$result=& "$PSScriptRoot\Invoke-LabInteractiveTask.ps1" -Script $script.Replace('__RECORD__',$encoded)
$result|ConvertTo-Json -Depth 12|Set-Content (Join-Path (Split-Path $Record) 'app-restoration.json')
if(@($result.apps|Where-Object {$_.error -or ($_.PSObject.Properties.Name -contains 'verified' -and -not $_.verified)}).Count){throw 'APP restoration differs; inspect app-restoration.json'}
if($baselineFailed){throw 'APP cleanup finished, but the session fixture restoration failed; inspect session-restoration.json'}
$result
