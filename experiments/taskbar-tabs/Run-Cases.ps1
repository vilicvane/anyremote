param([Parameter(Mandatory)][string]$Out,[switch]$KeepDemo)
$ErrorActionPreference='Stop'
if($env:COMPUTERNAME -cne 'ANYREMOTE-LAB'){throw 'Dedicated VM only'}
$null=New-Item -ItemType Directory -Path $Out
$env:ANYREMOTE_TABS_LOG=$Out
. "$PSScriptRoot/Lab-Fixture.ps1"
$results=@()
foreach($kind in @('early','late')) {
 $watcher=[TabsLogSignal]::new($Out);$p=$null;$window=$null;$keep=$false
 try {
  $p=Start-Process "$PSScriptRoot/tabs-fixture.exe" -PassThru -WindowStyle Normal -RedirectStandardError "$Out/$kind.err"
  $log=Join-Path $Out "$($p.Id).jsonl"
  $window=(WaitRecord $log window $watcher).hwnd
  $null=WaitRecord $log taskbar_created $watcher
  if($kind-eq'late'){$null=Control publish $window}
  $null=Control attach $window
  $installed=WaitRecord $log installed $watcher
  if(-not$installed.ok){throw ('Hook installation failed: '+$installed.error)}
  if($kind-eq'early'){$null=Control publish $window}
  $tabs=@((WaitRecord $log published $watcher).tabs)
  function Snap([string]$Name) {
   $s=ExportSnapshot $log "$Out/$kind-$Name.json" -FromStart:($kind-eq'early')
   [pscustomobject]@{name=$Name;complete=$s.complete;tabs=@($s.tabs|ForEach-Object{[pscustomobject]@{source=$_.source;parent=$_.parent;title=$_.title;thumbnail=($_.thumbnail -ne $null);peek=($_.peek-ne$null);peek_offset=$_.peek_offset}});active=$s.active}
  }
  $steps=@(Snap initial)
  foreach($tab in $tabs){$null=Control thumbnail $tab;$null=Control peek $tab}
  $steps+=Snap images
  $null=Control reorder $window
  $steps+=Snap reorder
  $null=Control change $window
  foreach($tab in $tabs){$null=Control thumbnail $tab;$null=Control peek $tab}
  $steps+=Snap changed
  $null=Control minimize $window
  foreach($tab in $tabs){$null=Control thumbnail $tab;$null=Control peek $tab}
  $steps+=Snap minimized
  $null=Control activate $tabs[1]
  $null=WaitRecord $log source_activate $watcher
  $steps+=Snap activated
  if($kind-eq'late'){
   $null=Control close $tabs[1];$null=WaitRecord $log source_close $watcher
   $steps+=Snap closed
  }
  $results+=@{case=$kind;pid=$p.Id;hwnd=$window;log=$log;source_tabs=$tabs;steps=$steps}
  if($KeepDemo-and$kind-eq'early'){
   $null=Control restore $window
   @{pid=$p.Id;hwnd=$window;start_ticks=$p.StartTime.ToUniversalTime().Ticks;guest_directory=$PSScriptRoot;log=$log;observed_from_first_publication=$true}|ConvertTo-Json|Set-Content "$Out/demo.json"
   $null=ExportSnapshot $log "$Out/demo-snapshot.json" -FromStart
   $keep=$true
  }
 }finally{
  if(-not$keep-and$window-and-not$p.HasExited){$null=Control close $window}
  if(-not$keep-and$p-and-not$p.WaitForExit(10000)){throw 'Owned fixture did not exit'}
  $watcher.Dispose()
 }
}
$results|ConvertTo-Json -Depth 20|Set-Content "$Out/cases.json"
$results|ForEach-Object{[pscustomobject]@{case=$_.case;pid=$_.pid;hwnd=$_.hwnd;steps=$_.steps.Count}}
