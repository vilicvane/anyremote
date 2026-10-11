Add-Type @'
using System;
using System.IO;
using System.Threading;
public sealed class ThumbbarLogSignal : IDisposable {
 public readonly AutoResetEvent Changed = new AutoResetEvent(false);
 readonly FileSystemWatcher watcher;
 public ThumbbarLogSignal(string path) {
  watcher = new FileSystemWatcher(path, "*.jsonl");
  watcher.Created += (_, e) => Changed.Set();
  watcher.Changed += (_, e) => Changed.Set();
  watcher.Error += (_, e) => Changed.Set();
  watcher.EnableRaisingEvents = true;
 }
 public void Dispose() { watcher.Dispose(); Changed.Dispose(); }
}
'@
function Control([string]$Command,[long]$Window,[string]$Value='',[string]$Total='') {
 $si=[Diagnostics.ProcessStartInfo]::new((Join-Path $PSScriptRoot 'thumbbar-control.exe'))
 $si.UseShellExecute=$false;$si.CreateNoWindow=$true;$si.RedirectStandardOutput=$true;$si.RedirectStandardError=$true
 foreach($arg in @($Command,[string]$Window,$Value,$Total)) {if($arg){$si.ArgumentList.Add($arg)}}
 $p=[Diagnostics.Process]::Start($si)
 $stdout=$p.StandardOutput.ReadToEndAsync();$stderr=$p.StandardError.ReadToEndAsync()
 if(-not$p.WaitForExit(10000)){throw 'Controller did not exit'}
 if($p.ExitCode-ne0){throw $stderr.Result}
 return $stdout.Result.Trim()
}

function ExportProgress([string]$Log,[string]$Destination,[switch]$FromStart) {
 $si=[Diagnostics.ProcessStartInfo]::new((Join-Path $PSScriptRoot 'thumbbar-export.exe'))
 $si.UseShellExecute=$false;$si.CreateNoWindow=$true;$si.RedirectStandardOutput=$true;$si.RedirectStandardError=$true
 foreach($arg in @($Log,$Destination)){$si.ArgumentList.Add($arg)}
 if($FromStart){$si.ArgumentList.Add('--from-first-publication')}
 $p=[Diagnostics.Process]::Start($si);$output=$p.StandardOutput.ReadToEndAsync();$errors=$p.StandardError.ReadToEndAsync()
 if(-not$p.WaitForExit(10000)){throw 'Exporter timeout'}
 if($p.ExitCode-ne0){throw $errors.Result}
 Get-Content $Destination -Raw|ConvertFrom-Json
}
function WaitRecord([string]$Path,[string]$Kind,[ThumbbarLogSignal]$Watcher) {
 $clock=[Diagnostics.Stopwatch]::StartNew()
 while($true) {
  if(Test-Path $Path) {
   $stream=[IO.File]::Open($Path,[IO.FileMode]::Open,[IO.FileAccess]::Read,([IO.FileShare]::ReadWrite -bor [IO.FileShare]::Delete))
   try {$reader=[IO.StreamReader]::new($stream);$lines=$reader.ReadToEnd().Split("`n")}finally {$stream.Dispose()}
   foreach($line in $lines) {
    try {$value=$line|ConvertFrom-Json -ErrorAction Stop}catch {continue}
    if($value.kind -eq $Kind){return $value}
   }
  }
  $remaining=10000-[int]$clock.ElapsedMilliseconds
  if($remaining-le0){throw "No $Kind in $Path"}
  $null=$Watcher.Changed.WaitOne($remaining)
 }
}
