param([string]$Record)
$ErrorActionPreference='Stop'
$root=Split-Path (Split-Path $PSScriptRoot)
if(-not$Record){$Record=Join-Path $root 'artifacts/taskbar-identity-20261011/modern/edge-live-record.json'}
$recordData=Get-Content -LiteralPath $Record -Raw | ConvertFrom-Json
$sourcePid=[uint32]$recordData.pid
$sourceWindow=[uint64]$recordData.hwnd
$probePath=[string]$recordData.exe
if($probePath-notmatch '^C:\\AnyRemoteLab\\shell-identity-20261011\\shell-identity-probe-\d+\.exe$'){throw 'Unexpected diagnostic executable path'}
$env:ANYREMOTE_LAB_CONFIG=Join-Path $root 'artifacts/appsandbox-migration/lab-config.json'
$script=@'
$p=Get-Process -Id SOURCE_PID -ErrorAction Stop
if($p.ProcessName-ne'msedge' -or $p.MainWindowHandle.ToInt64()-ne SOURCE_WINDOW){throw 'Recorded Edge window is no longer current; refresh the experiment record.'}
$output='C:\AnyRemoteLab\shell-identity-20261011\read-tabs-'+[guid]::NewGuid().ToString('N')+'.json'
$si=[Diagnostics.ProcessStartInfo]::new('PROBE_PATH');$si.UseShellExecute=$false;$si.CreateNoWindow=$true
foreach($a in @('query','SOURCE_WINDOW',$output)){$si.ArgumentList.Add($a)}
$query=[Diagnostics.Process]::Start($si)
if(-not$query.WaitForExit(10000)){throw 'Read exceeded its diagnostic deadline'}
if($query.ExitCode-ne0){throw 'Query failed'}
Get-Content -LiteralPath $output -Raw
'@
$script=$script.Replace('SOURCE_PID',[string]$sourcePid).Replace('SOURCE_WINDOW',[string]$sourceWindow).Replace('PROBE_PATH',$probePath)
& (Join-Path $root 'research/scripts/Invoke-LabInteractiveTask.ps1') -SessionId 1 -TimeoutSeconds 30 -Script $script
