# Independent source fixture: never installs the interception DLL.
param([Parameter(Mandatory)][string]$Out)
$ErrorActionPreference='Stop'
if($env:COMPUTERNAME -cne 'ANYREMOTE-LAB'){throw 'Dedicated VM only'}
$null=New-Item -ItemType Directory -Path $Out
$env:ANYREMOTE_THUMBBAR_LOG=$Out
. "$PSScriptRoot/Lab-Fixture.ps1"
$watcher=[ThumbbarLogSignal]::new($Out);$p=$null;$window=$null
try {
 $p=Start-Process "$PSScriptRoot/thumbbar-fixture.exe" -ArgumentList icons -PassThru -WindowStyle Normal
 $log=Join-Path $Out "$($p.Id).jsonl"
 $window=(WaitRecord $log window $watcher).hwnd
 $null=WaitRecord $log taskbar_created $watcher
 $null=Control value $window 75 100
 $rows=@()
 foreach($case in @(@('normal',2),@('paused',8),@('error',4),@('indeterminate',1),@('none',0))) {
  $null=Control state $window $case[1]
  $si=[Diagnostics.ProcessStartInfo]::new("$PSScriptRoot/thumbbar-uia.exe")
  $si.UseShellExecute=$false;$si.CreateNoWindow=$true
  $file=Join-Path $Out ($case[0]+'.json')
  $si.ArgumentList.Add($file);$si.ArgumentList.Add('snapshot-only')
  $probe=[Diagnostics.Process]::Start($si)
  if(-not$probe.WaitForExit(15000)){throw 'UIA diagnostic timeout'}
  if($probe.ExitCode){throw 'UIA diagnostic failed'}
  $data=Get-Content $file -Raw|ConvertFrom-Json
  if($data.error){throw $data.error}
  $observed=@($data.rows|Where-Object {($_.name-like'thumbbar-fixture*') -or ($_.class-like'*ProgressBar*')})
  $rows+=@{state=$case[0];rows=$observed}
 }
 $p.Refresh()
 @{pid=$p.Id;hwnd=$window;hook_loaded=@($p.Modules|Where-Object ModuleName -eq anyremote_thumbbar_probe.dll).Count-gt0;
   cases=$rows}|ConvertTo-Json -Depth 12|Set-Content "$Out/uia-cases.json"
} finally {
 if($window -and -not$p.HasExited){$null=Control close $window}
 if($p -and -not$p.WaitForExit(10000)){throw 'Fixture did not exit'}
 $watcher.Dispose()
}
