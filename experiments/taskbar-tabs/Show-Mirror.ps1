param([string]$Record='artifacts/taskbar-tabs-20261011/demo.json',[string]$Evidence='artifacts/taskbar-tabs-20261011/mirror-events.jsonl')
$ErrorActionPreference='Stop'
$root=Split-Path (Split-Path $PSScriptRoot -Parent) -Parent
Set-Location $root
$env:ANYREMOTE_LAB_CONFIG=(Resolve-Path artifacts/appsandbox-migration/lab-config.json).Path
$recordPath=(Resolve-Path $Record).Path
$run=Get-Content $recordPath -Raw|ConvertFrom-Json
if($run.guest_directory-notmatch'^C:\\AnyRemoteLab\\tabs-20261011(?:-[a-z0-9]+)?$' -or $run.log-notmatch'^C:\\AnyRemoteLab\\tabs-20261011(?:-[a-z0-9]+)?\\cases-[0-9]+\\[0-9]+\.jsonl$'){throw 'Unexpected fixture record'}
if(-not$run.observed_from_first_publication){throw 'Incomplete source membership'}
$out=Split-Path $recordPath
$snapshotPath=Join-Path $out 'mirror-snapshot.json'
$evidencePath=[IO.Path]::GetFullPath($Evidence,$root)
$env:ANYREMOTE_TABS_LOG=$out
function Remote([string]$Command,[long]$Target) {
 if($Command-notin@('refresh','thumbnail','peek','activate','close','change','reorder','minimize')){throw 'Unsupported mirror action'}
 $script=@'
$ErrorActionPreference='Stop'
$p=Get-Process -Id __PID__
if($p.StartTime.ToUniversalTime().Ticks-ne__TICKS__){throw 'Source identity changed'}
. '__DIRECTORY__\Lab-Fixture.ps1'
__CONTROL__
$null=ExportSnapshot '__LOG__' '__DIRECTORY__\current-snapshot.json' -FromStart
Get-Content '__DIRECTORY__\current-snapshot.json' -Raw
'@
 $control=''
 if($Command-ne'refresh'){$control='$null=Control '+$Command+' '+$Target}
 if($Command-eq'change'){
  $current=Get-Content $snapshotPath -Raw|ConvertFrom-Json
  foreach($tab in $current.tabs){$control+="`n"+'$null=Control thumbnail '+$tab.source+"`n"+'$null=Control peek '+$tab.source}
 }
 $script=$script.Replace('__PID__',[string]$run.pid).Replace('__TICKS__',[string]$run.start_ticks).Replace('__DIRECTORY__',$run.guest_directory).Replace('__LOG__',$run.log).Replace('__CONTROL__',$control)
 $result=& "$root/research/scripts/Invoke-LabInteractiveTask.ps1" -SessionId 1 -Script $script -TimeoutSeconds 30
 $json=[string]$result
 $s=$json|ConvertFrom-Json
 if(-not$s.complete){throw 'Source snapshot incomplete'}
 [IO.File]::WriteAllText($snapshotPath,$json)
 return $json
}
$initial=Remote refresh $run.hwnd
$si=[Diagnostics.ProcessStartInfo]::new((Join-Path $PSScriptRoot 'target/release/tabs-mirror.exe'))
$si.UseShellExecute=$false;$si.CreateNoWindow=$true;$si.RedirectStandardInput=$true;$si.RedirectStandardOutput=$true;$si.RedirectStandardError=$true
$si.StandardInputEncoding=[Text.UTF8Encoding]::new($false)
$si.StandardOutputEncoding=[Text.Encoding]::UTF8
$si.StandardErrorEncoding=[Text.Encoding]::UTF8
$si.ArgumentList.Add($snapshotPath)
$process=[Diagnostics.Process]::Start($si)
$errors=$process.StandardError.ReadToEndAsync()
@{pid=$process.Id;start_ticks=$process.StartTime.ToUniversalTime().Ticks;record=$recordPath}|ConvertTo-Json|Set-Content (Join-Path $out 'host-viewer.json')
try {
 while($null-ne($line=$process.StandardOutput.ReadLine())) {
  [IO.File]::AppendAllText($evidencePath,$line+"`n")
  $event=$line|ConvertFrom-Json
  if($event.kind-in@('ready','presented')){continue}
  if($event.kind-notin@('thumbnail','peek','activate','close','change','reorder','minimize')){continue}
  $target=if($event.source){[long]$event.source}else{[long]$run.hwnd}
  $current=Get-Content $snapshotPath -Raw|ConvertFrom-Json
  if($event.source-and$target-notin@($current.tabs.source)){continue}
  $json=Remote $event.kind $target
  if(-not$process.HasExited){$process.StandardInput.WriteLine($json);$process.StandardInput.Flush()}
 }
 $process.WaitForExit()
 if($process.ExitCode-ne0){throw $errors.Result}
}finally{
 if(-not$process.HasExited){$null=$process.CloseMainWindow();if(-not$process.WaitForExit(5000)){$process.Kill()}}
}
