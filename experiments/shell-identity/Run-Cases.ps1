param(
 [Parameter(Mandatory)][string]$Exe,
 [Parameter(Mandatory)][string]$Out,
 [switch]$KeepDemo
)
$ErrorActionPreference='Stop'
if(Test-Path $Out){throw 'Use a fresh evidence directory.'}
New-Item -ItemType Directory $Out|Out-Null
Add-Type @'
using System;using System.IO;using System.Threading;
public sealed class IdentityFileSignal:IDisposable {
 public readonly AutoResetEvent Changed=new AutoResetEvent(false);
 readonly FileSystemWatcher watcher;
 public IdentityFileSignal(string path){watcher=new FileSystemWatcher(path);watcher.Changed+=(_,e)=>Changed.Set();watcher.Created+=(_,e)=>Changed.Set();watcher.EnableRaisingEvents=true;}
 public void Dispose(){watcher.Dispose();Changed.Dispose();}
}
'@
function StartProbe([string[]]$Arguments,[switch]$Wait){
 $si=[Diagnostics.ProcessStartInfo]::new($Exe);$si.UseShellExecute=$false;$si.CreateNoWindow=$true
 foreach($arg in $Arguments){$si.ArgumentList.Add($arg)}
 $p=[Diagnostics.Process]::Start($si)
 if($Wait){if(-not$p.WaitForExit(10000)){throw 'Probe exceeded diagnostic deadline'};if($p.ExitCode-ne0){throw "Probe failed: $($p.ExitCode)"}}
 $p
}
function ReadEvents([string]$Path){
 if(-not(Test-Path $Path)){return @()}
 $s=[IO.File]::Open($Path,'Open','Read',([IO.FileShare]::ReadWrite-bor[IO.FileShare]::Delete))
 try{$r=[IO.StreamReader]::new($s);$text=$r.ReadToEnd()}finally{$s.Dispose()}
 foreach($line in $text.Split("`n")){if($line.Trim()){try{$line|ConvertFrom-Json -ErrorAction Stop}catch{}}}
}
function WaitWindows([string]$Path,[IdentityFileSignal]$Signal){
 $clock=[Diagnostics.Stopwatch]::StartNew()
 while($true){
  $events=@(ReadEvents $Path);$windows=@($events|Where-Object kind -eq window);$ready=@($events|Where-Object kind -eq taskbar_ready)
  if($windows.Count-eq3 -and $ready.Count-ge3){return $windows}
  $left=10000-[int]$clock.ElapsedMilliseconds;if($left-le0){throw 'Fixture did not publish three windows'}
  $null=$Signal.Changed.WaitOne($left)
 }
}
function Query([long]$Window,[string]$Name){
 $path=Join-Path $Out ($Name+'.json');$null=StartProbe @('query',"$Window",$path) -Wait
 Get-Content $path -Raw|ConvertFrom-Json
}
$events=Join-Path $Out 'events.jsonl'
$watcher=[IdentityFileSignal]::new($Out)
$process=$null;$windows=@();$passed=$false
try {
 $process=StartProbe @('fixture',$events)
 $windows=@(WaitWindows $events $watcher)
 $queries=@();for($i=0;$i-lt3;$i++){$queries+=Query $windows[$i].hwnd "initial-$i"}
 foreach($q in $queries){if(-not$q.tabs.ok -or ($q.tabs.titles-join',')-ne'Alpha,Beta,Gamma'){throw 'Initial foreign collection differs'}}
 if($queries[0].app_id-ne$queries[1].app_id -or $queries[0].app_id-eq$queries[2].app_id){throw 'Explicit grouping identity differs'}
 $first=$windows[0].hwnd
 $null=StartProbe @('control',"$first",'9') -Wait
 $changed=Query $first 'after-reorder'
 if(($changed.tabs.titles-join',')-ne'Beta,Gamma,Alpha renamed'){throw 'Rename/reorder differs'}
 $null=StartProbe @('control',"$first",'10') -Wait
 $removed=Query $first 'after-remove'
 if(($removed.tabs.titles-join',')-ne'Beta,Alpha renamed'){throw 'Removal differs'}
 $null=StartProbe @('tab-lifetime',(Join-Path $Out 'lifetime.json')) -Wait
 $life=Get-Content (Join-Path $Out 'lifetime.json') -Raw|ConvertFrom-Json
 if(-not$life.retained.ok -or $life.released.ok -or $life.count_after_release-ne1){throw 'Lifetime behavior changed; inspect evidence'}
 $record=[ordered]@{passed=$true;pid=$process.Id;start_ticks=$process.StartTime.ToUniversalTime().Ticks;exe=$Exe;events=$events;windows=$windows;foreign_initial=$queries;changed=$changed;removed=$removed;lifetime=$life;kept=[bool]$KeepDemo}
 $record|ConvertTo-Json -Depth 12|Set-Content (Join-Path $Out 'verified.json') -Encoding utf8
 $passed=$true
 $record|ConvertTo-Json -Depth 12
} finally {
 $watcher.Dispose()
 if(((-not$KeepDemo)-or(-not$passed)) -and $process){
  foreach($window in $windows){$null=StartProbe @('control',"$($window.hwnd)",'8') -Wait}
  if(-not$windows.Count -and -not$process.HasExited){$process.Kill()}
  if(-not$process.WaitForExit(10000)){throw 'Fixture did not close'}
 }
}
