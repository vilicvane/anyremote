$ErrorActionPreference='Stop'
$dir='__DIRECTORY__';$token='__TOKEN__'
$path=Join-Path $dir 'executed.jsonl'
Add-Type @'
using System;using System.IO;using System.Threading;
public sealed class JumpListSignal:IDisposable {
 public readonly AutoResetEvent Signal=new AutoResetEvent(false);readonly FileSystemWatcher watcher;
 public JumpListSignal(string directory){watcher=new FileSystemWatcher(directory,"executed.jsonl");watcher.Created+=(_,e)=>Signal.Set();watcher.Changed+=(_,e)=>Signal.Set();watcher.EnableRaisingEvents=true;}
 public void Dispose(){watcher.Dispose();Signal.Dispose();}
}
'@
$watch=[JumpListSignal]::new($dir)
try {
 $before=if(Test-Path $path){@(Get-Content $path).Count}else{0}
 $si=[Diagnostics.ProcessStartInfo]::new('C:\AnyRemoteLab\jumplist-20261011\anyremote-jumplist-probe.exe')
 $si.UseShellExecute=$false;$si.CreateNoWindow=$true;$si.RedirectStandardOutput=$true;$si.RedirectStandardError=$true
 foreach($arg in @('execute',$dir,$token)){$si.ArgumentList.Add($arg)}
 $p=[Diagnostics.Process]::Start($si);$stdout=$p.StandardOutput.ReadToEndAsync();$stderr=$p.StandardError.ReadToEndAsync()
 if(-not$p.WaitForExit(10000)){throw 'Execution timeout'};if($p.ExitCode-ne0){throw $stderr.Result}
 $clock=[Diagnostics.Stopwatch]::StartNew()
 while($true) {
  $lines=if(Test-Path $path){@(Get-Content $path)}else{@()}
  $receipt=$null
  if($lines.Count-gt$before){try{$receipt=$lines[-1]|ConvertFrom-Json -ErrorAction Stop}catch{}}
  if($receipt){break}
  $remaining=10000-[int]$clock.ElapsedMilliseconds;if($remaining-le0){throw 'No execution receipt'}
  $null=$watch.Signal.WaitOne($remaining)
 }
 if($receipt.token-ne$token){throw 'Unexpected task receipt'}
 @{token=$token;before=$before;after=$lines.Count;receipt=$receipt}
}finally{$watch.Dispose()}
