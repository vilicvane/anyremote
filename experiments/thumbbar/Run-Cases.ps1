# Run in an ordinary interactive AnyRemoteLab session; binaries are beside this file.
param([Parameter(Mandatory)][string]$Out)
$ErrorActionPreference='Stop'
if($env:COMPUTERNAME -cne 'ANYREMOTE-LAB'){throw 'Dedicated VM only'}
$null=New-Item -ItemType Directory -Path $Out
$env:ANYREMOTE_THUMBBAR_LOG=$Out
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
function Control([string]$Command,[long]$Window,[string]$Value='') {
 $si=[Diagnostics.ProcessStartInfo]::new((Join-Path $PSScriptRoot 'thumbbar-control.exe'))
 $si.UseShellExecute=$false;$si.CreateNoWindow=$true;$si.RedirectStandardOutput=$true;$si.RedirectStandardError=$true
 foreach($arg in @($Command,[string]$Window,$Value)) {if($arg){$si.ArgumentList.Add($arg)}}
 $p=[Diagnostics.Process]::Start($si)
 $stdout=$p.StandardOutput.ReadToEndAsync();$stderr=$p.StandardError.ReadToEndAsync()
 if(-not$p.WaitForExit(10000)){throw 'Controller did not exit'}
 if($p.ExitCode-ne0){throw $stderr.Result}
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
$reports=@()
foreach($case in @(@{name='early-icons';args='icons'},@{name='early-list';args='list'},@{name='late-no-replay';args='icons auto'},@{name='late-replay';args='icons auto replay'})) {
 $watcher=[ThumbbarLogSignal]::new($Out)
 $p=$null;$window=$null
 try {
  # A visible window in the VM is necessary for the shell to create its taskbar button.
  $p=Start-Process (Join-Path $PSScriptRoot 'thumbbar-fixture.exe') -ArgumentList $case.args -PassThru -WindowStyle Normal -RedirectStandardError (Join-Path $Out ($case.name+'.err'))
  $path=Join-Path $Out ($p.Id.ToString()+'.jsonl')
  $window=(WaitRecord $path window $watcher).hwnd
  $null=WaitRecord $path taskbar_created $watcher
  if($case.name -like 'late-*'){$null=WaitRecord $path originals_destroyed $watcher}
  Control attach $window
  $null=WaitRecord $path installed $watcher
  if($case.name -like 'early-*'){Control publish $window}
  Control update $window
  if($case.name -eq 'early-list'){Control list $window}
  if($case.name -like 'late-*'){Control replay $window}
  Control click $window 701
  $null=WaitRecord $path click $watcher
  $reports+=@{name=$case.name;pid=$p.Id;hwnd=$window;log=$path}
 } finally {
  if($window -and -not$p.HasExited){Control close $window}
  if($p -and -not$p.WaitForExit(10000)){throw 'Owned fixture did not close'}
  $watcher.Dispose()
 }
}
$reports|ConvertTo-Json|Set-Content (Join-Path $Out 'cases.json')
$reports
