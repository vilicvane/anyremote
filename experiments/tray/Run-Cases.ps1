param([Parameter(Mandatory)][string]$Out,[switch]$KeepDemo)
$ErrorActionPreference='Stop'
if($env:COMPUTERNAME-cne'ANYREMOTE-LAB'){throw 'Dedicated VM only'}
$null=New-Item -ItemType Directory -Path $Out
$env:ANYREMOTE_TRAY_LOG=$Out
. "$PSScriptRoot/Lab-Fixture.ps1"
function Native([string]$Name,[string[]]$Arguments) {
 $si=[Diagnostics.ProcessStartInfo]::new("$PSScriptRoot/$Name")
 $si.UseShellExecute=$false;$si.CreateNoWindow=$true;$si.RedirectStandardOutput=$true;$si.RedirectStandardError=$true
 foreach($a in $Arguments){$si.ArgumentList.Add($a)}
 $p=[Diagnostics.Process]::Start($si);$o=$p.StandardOutput.ReadToEndAsync();$e=$p.StandardError.ReadToEndAsync()
 if(-not$p.WaitForExit(10000)){throw 'Native deadline'}
 if($p.ExitCode-ne0){throw $e.Result};$o.Result.Trim()
}
$results=@()
foreach($kind in @('early-id','early-guid','late-id')) {
 $watcher=[TrayLogSignal]::new($Out);$p=$null;$window=0;$keep=$false
 try {
  $argument=if($kind-eq'early-guid'){'guid'}else{'id'}
  $p=Start-Process "$PSScriptRoot/tray-fixture.exe" -ArgumentList $argument -PassThru -WindowStyle Normal -RedirectStandardError "$Out/$kind.err"
  $log=Join-Path $Out "$($p.Id).jsonl";$window=(WaitRecord $log window $watcher).hwnd
  if($kind-eq'late-id'){$null=Control action $window 0;$null=Control action $window 1}
  $null=Control attach $window
  if(-not(WaitRecord $log installed $watcher).ok){throw 'IAT hook installation failed'}
  $steps=@()
  function Checkpoint([string]$Name) {
   $file=Join-Path $Out "$kind-$Name.json"
   $null=Native 'tray-export.exe' @($log,$file)
   $script:checkpoint=@{name=$Name;snapshot=(Get-Content $file -Raw|ConvertFrom-Json)}
  }
  Checkpoint attached;$steps+=$script:checkpoint
  if($kind-ne'late-id'){
   $null=Control action $window 0;Checkpoint add;$steps+=$script:checkpoint
   $null=Control action $window 1;Checkpoint version4;$steps+=$script:checkpoint
  }
  foreach($step in @(@(2,'tip'),@(3,'image'),@(4,'hidden'),@(5,'shown'))) {
   $null=Control action $window ([string]$step[0]);Checkpoint $step[1];$steps+=$script:checkpoint
  }
  $rect=Native 'tray-control.exe' @('rect',[string]$window,$argument)|ConvertFrom-Json
  $null=Control action $window 7
  $null=Native 'tray-control.exe' @('callback',[string]$window,'4','1024','-40','-80')
  $reopened=WaitRecord $log reopened $watcher
  $null=Control action $window 8
  $null=Native 'tray-control.exe' @('callback',[string]$window,'0','514','0','0')
  $null=Control action $window 6;Checkpoint deleted;$steps+=$script:checkpoint
  $results+=@{case=$kind;pid=$p.Id;hwnd=$window;log=$log;steps=$steps;rect=$rect;reopened=$reopened}
  if($KeepDemo-and$kind-eq'early-guid'){
   $null=Control action $window 0;$null=Control action $window 1
   @{pid=$p.Id;hwnd=$window;start_ticks=$p.StartTime.ToUniversalTime().Ticks;guest_directory=$PSScriptRoot;log=$log;guid=$true}|ConvertTo-Json|Set-Content "$Out/demo.json"
   $keep=$true
  }
 }finally {
  if(-not$keep-and$window-and-not$p.HasExited){$null=Control close $window}
  if(-not$keep-and$p-and-not$p.WaitForExit(10000)){throw 'Owned fixture did not exit'}
  $watcher.Dispose()
 }
}
$results|ConvertTo-Json -Depth 20|Set-Content "$Out/cases.json"
$results|ForEach-Object{[pscustomobject]@{case=$_.case;pid=$_.pid;hwnd=$_.hwnd;steps=$_.steps.Count}}
