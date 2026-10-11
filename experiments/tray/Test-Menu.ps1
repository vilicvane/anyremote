param([Parameter(Mandatory)][string]$Record,[Parameter(Mandatory)][string]$Out,[ValidateSet(0,1)][int]$Index=0)
$ErrorActionPreference='Stop'
if($env:COMPUTERNAME-cne'ANYREMOTE-LAB'){throw 'Dedicated VM only'}
. "$PSScriptRoot/Lab-Fixture.ps1"
$run=Get-Content $Record -Raw|ConvertFrom-Json
$source=Get-Process -Id $run.pid
if($source.ProcessName-ne'tray-fixture'-or$source.StartTime.ToUniversalTime().Ticks-ne$run.start_ticks){throw 'Fixture changed'}
function Records {
 $stream=[IO.File]::Open($run.log,[IO.FileMode]::Open,[IO.FileAccess]::Read,([IO.FileShare]::ReadWrite-bor[IO.FileShare]::Delete))
 try{$reader=[IO.StreamReader]::new($stream);$lines=$reader.ReadToEnd().Split("`n")}finally{$stream.Dispose()}
 foreach($line in $lines){if($line){try{$line|ConvertFrom-Json -ErrorAction Stop}catch{}}}
}
function Native([string[]]$Arguments) {
 $si=[Diagnostics.ProcessStartInfo]::new("$PSScriptRoot/tray-control.exe");$si.UseShellExecute=$false;$si.CreateNoWindow=$true;$si.RedirectStandardOutput=$true;$si.RedirectStandardError=$true
 foreach($a in $Arguments){$si.ArgumentList.Add($a)}
 $p=[Diagnostics.Process]::Start($si);$o=$p.StandardOutput.ReadToEndAsync();$e=$p.StandardError.ReadToEndAsync()
 if(-not$p.WaitForExit(10000)){throw 'Controller deadline'};if($p.ExitCode-ne0){throw $e.Result};$o.Result.Trim()
}
$watcher=[TrayLogSignal]::new((Split-Path $run.log));$baseline=@(Records).Count
function WaitNew([string]$Kind) {
 $clock=[Diagnostics.Stopwatch]::StartNew()
 while($true){
  $event=@(Records|Select-Object -Skip $baseline|Where-Object kind -eq $Kind)|Select-Object -First 1
  if($event){return $event}
  $remaining=10000-[int]$clock.ElapsedMilliseconds;if($remaining-le0){throw "Missing new $Kind"};$null=$watcher.Changed.WaitOne($remaining)
 }
}
try {
 $null=Native @('cancel-menu',[string]$run.hwnd)
 $baseline=@(Records).Count
 $null=Native @('callback',[string]$run.hwnd,'4','123','640','450')
 $opened=WaitNew menu_open
 $info=Native @('menu-info',[string]$run.hwnd)|ConvertFrom-Json
 $inputEvidence=Native @('menu-pointer',[string]$run.hwnd,[string]$opened.menu,[string]$Index)|ConvertFrom-Json
 $selected=WaitNew menu_selected
 $expected=@(701,4093)[$Index]
 if($selected.command-ne$expected){throw "Native menu returned $($selected.command), expected $expected"}
 $effect=if($Index-eq0){WaitNew reopened}else{WaitNew capture}
 if($Index-eq0-and($effect.reason-ne'menu'-or$effect.hwnd-ne$run.hwnd)){throw 'Original window did not reopen from menu'}
 if($Index-eq1-and($effect.tip-ne'Changed 提示'-or-not$effect.ok)){throw 'Tooltip update was not captured'}
 @{passed=$true;opened=$opened;before_input=$info;input=$inputEvidence;selected=$selected;effect=$effect}|ConvertTo-Json -Depth 5|Set-Content $Out
 @{passed=$true;command=$selected.command;hwnd=$run.hwnd}|ConvertTo-Json -Compress
}catch{
 $null=Native @('cancel-menu',[string]$run.hwnd)
 throw
}finally{$watcher.Dispose()}
