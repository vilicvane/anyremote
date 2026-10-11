# Run in an ordinary interactive AnyRemoteLab session; binaries are beside this file.
param([Parameter(Mandatory)][string]$Out)
$ErrorActionPreference='Stop'
if($env:COMPUTERNAME -cne 'ANYREMOTE-LAB'){throw 'Dedicated VM only'}
$null=New-Item -ItemType Directory -Path $Out
$env:ANYREMOTE_THUMBBAR_LOG=$Out
. "$PSScriptRoot/Lab-Fixture.ps1"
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
  $null=Control attach $window
  $null=WaitRecord $path installed $watcher
  if($case.name -like 'early-*'){$null=Control publish $window}
  $null=Control update $window
  if($case.name -eq 'early-list'){$null=Control list $window}
  if($case.name -like 'late-*'){$null=Control replay $window}
  $null=Control click $window 701
  $null=WaitRecord $path click $watcher
  $reports+=@{name=$case.name;pid=$p.Id;hwnd=$window;log=$path}
 } finally {
  if($window -and -not$p.HasExited){$null=Control close $window}
  if($p -and -not$p.WaitForExit(10000)){throw 'Owned fixture did not close'}
  $watcher.Dispose()
 }
}
$reports|ConvertTo-Json|Set-Content (Join-Path $Out 'cases.json')
$reports
