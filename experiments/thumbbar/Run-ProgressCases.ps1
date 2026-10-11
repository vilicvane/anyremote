# Run in the VM interactive session, with the binaries and Lab-Fixture.ps1 beside this file.
param([Parameter(Mandatory)][string]$Out,[switch]$KeepDemo)
$ErrorActionPreference='Stop'
if($env:COMPUTERNAME -cne 'ANYREMOTE-LAB'){throw 'Dedicated VM only'}
$null=New-Item -ItemType Directory -Path $Out
$env:ANYREMOTE_THUMBBAR_LOG=$Out
. "$PSScriptRoot/Lab-Fixture.ps1"
$results=@()
foreach($kind in @('early','late')) {
 $watcher=[ThumbbarLogSignal]::new($Out);$p=$null;$window=$null;$keep=$false
 try {
  $p=Start-Process "$PSScriptRoot/thumbbar-fixture.exe" -ArgumentList 'icons' -PassThru -WindowStyle Normal -RedirectStandardError "$Out/$kind.err"
  $log=Join-Path $Out "$($p.Id).jsonl"
  $window=(WaitRecord $log window $watcher).hwnd
  $null=WaitRecord $log taskbar_created $watcher
  if($kind-eq'late') {
   $null=Control state $window 8
   $null=Control value $window 37 100
  }
  $null=Control attach $window
  $installed=WaitRecord $log installed $watcher
  if(-not$installed.ok){throw 'Hook installation failed'}
  $steps=@()
  function Checkpoint([string]$Name) {
   $file=Join-Path $Out "$kind-$Name.json"
   $snapshot=ExportProgress $log $file -FromStart:($kind-eq'early')
   $script:checkpoint=[pscustomobject]@{name=$Name;snapshot=$snapshot}
  }
  Checkpoint attached;$steps+=$script:checkpoint
  if($kind-eq'early') {
   foreach($operation in @(
    @('state','0','','none'),@('value','37','100','value-only'),
    @('state','1','','indeterminate'),@('state','4','','error-without-number'),
    @('value','55','100','error-value'),@('state','8','','paused'),
    @('value','60','100','paused-value'),@('state','2','','resumed'),
    @('state','0','','cleared'),@('value','100','100','complete-not-cleared'),
    @('value','18446744073709551614','18446744073709551615','u64'),
    @('state','1','','indeterminate-again'),@('value','1','3','value-clears-indeterminate'),
    @('value','101','100','over-total'),@('value','0','0','zero-total'),
    @('state','0','','cleanup')
   )) {
    $null=Control $operation[0] $window $operation[1] $operation[2]
    Checkpoint $operation[3];$steps+=$script:checkpoint
   }
   $other=[long](Control extra $window)
   $null=Control state $other 4
   $null=Control value $other 12 100
   $null=Control value $window 75 100
   Checkpoint two-windows;$steps+=$script:checkpoint
  } else {
   $null=Control value $window 45 100
   Checkpoint value-only;$steps+=$script:checkpoint
   $null=Control state $window 8
   Checkpoint explicit-state;$steps+=$script:checkpoint
   $null=Control state $window 0
   Checkpoint cleared;$steps+=$script:checkpoint
  }
  $results+=@{case=$kind;pid=$p.Id;hwnd=$window;log=$log;steps=$steps}
  if($KeepDemo -and $kind-eq'late') {
   $null=Control state $window 2
   $null=Control value $window 37 100
   @{pid=$p.Id;hwnd=$window;start_ticks=$p.StartTime.ToUniversalTime().Ticks;
     guest_directory=$PSScriptRoot;log=$log;observed_from_first_publication=$false}|ConvertTo-Json|Set-Content "$Out/demo.json"
   $keep=$true
  }
 } finally {
  if(-not$keep -and $window -and -not$p.HasExited){$null=Control close $window}
  if(-not$keep -and $p -and -not$p.WaitForExit(10000)){throw 'Owned fixture did not exit'}
  $watcher.Dispose()
 }
}
$results|ConvertTo-Json -Depth 15|Set-Content "$Out/progress-cases.json"
$results|ForEach-Object { [pscustomobject]@{case=$_.case;pid=$_.pid;hwnd=$_.hwnd;steps=$_.steps.Count} }
