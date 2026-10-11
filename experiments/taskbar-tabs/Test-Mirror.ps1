#Requires -Version 7.0
param([string]$Record='artifacts/taskbar-tabs-20261011/demo.json')
$ErrorActionPreference='Stop'
$root=Split-Path (Split-Path $PSScriptRoot -Parent) -Parent
Set-Location $root
$recordPath=(Resolve-Path $Record).Path
$run=Get-Content $recordPath -Raw|ConvertFrom-Json
$env:ANYREMOTE_LAB_CONFIG=(Resolve-Path artifacts/appsandbox-migration/lab-config.json).Path
$directory=Split-Path $recordPath
$evidence=Join-Path $directory ('mirror-test-'+[guid]::NewGuid().ToString('N')+'.jsonl')
. "$PSScriptRoot/Lab-Fixture.ps1"
$watcher=[TabsLogSignal]::new($directory)
$control=Join-Path $PSScriptRoot 'target/release/tabs-control.exe'
$bridge=$null
$phaseStart=0
function ReadEvents {
    if(-not(Test-Path $evidence)){return @()}
    $stream=[IO.File]::Open($evidence,[IO.FileMode]::Open,[IO.FileAccess]::Read,[IO.FileShare]::ReadWrite)
    try {
        $reader=[IO.StreamReader]::new($stream)
        @($reader.ReadToEnd().Split("`n")|ForEach-Object{try{$_|ConvertFrom-Json -ErrorAction Stop}catch{}})
    } finally {$stream.Dispose()}
}
function WaitState([scriptblock]$Predicate) {
    $clock=[Diagnostics.Stopwatch]::StartNew()
    while($true){
        $events=@(ReadEvents)
        for($index=$script:phaseStart;$index-lt$events.Count;$index++){
            $event=$events[$index]
            if(& $Predicate $event){$script:phaseStart=$index+1;return $event}
        }
        if($script:bridge.HasExited){throw 'Mirror bridge exited before expected state'}
        $remaining=30000-[int]$clock.ElapsedMilliseconds
        if($remaining-le0){throw 'Mirror did not reach expected state within diagnostic deadline'}
        $null=$watcher.Changed.WaitOne($remaining)
    }
}
function Launch {
    $si=[Diagnostics.ProcessStartInfo]::new((Get-Process -Id $PID).Path)
    $si.UseShellExecute=$false;$si.CreateNoWindow=$true
    foreach($argument in @('-NoProfile','-File',"$PSScriptRoot/Show-Mirror.ps1",'-Record',$recordPath,'-Evidence',$evidence)){$si.ArgumentList.Add($argument)}
    $script:bridge=[Diagnostics.Process]::Start($si)
    WaitState {param($event)$event.kind-eq'ready'}
}
function SourceIsMinimized {
    $script=@'
Add-Type -TypeDefinition 'using System;using System.Runtime.InteropServices;public static class TabsState { [DllImport("user32.dll")] public static extern bool IsIconic(IntPtr hwnd); }'
[TabsState]::IsIconic([IntPtr]__HWND__)
'@
    $script=$script.Replace('__HWND__',[string]$run.hwnd)
    & "$root/research/scripts/Invoke-LabInteractiveTask.ps1" -SessionId 1 -Script $script -TimeoutSeconds 20
}
try {
    $ready=Launch
    $initial=WaitState {param($event)$event.kind-eq'presented'}
    if($initial.tabs.Count-ne3){throw 'This destructive fixture test requires three initial tabs'}
    $null=& $control minimize $ready.hwnd
    $null=WaitState {param($event)$event.kind-eq'presented'}
    if(-not(SourceIsMinimized)){throw 'Source was not minimized'}
    $selected=$initial.tabs[1]
    $null=& $control activate $selected.local
    $active=WaitState {param($event)$event.kind-eq'presented'-and$event.active-eq$selected.source}
    if(SourceIsMinimized){throw 'Activating the source tab did not restore its parent'}
    $removed=$initial.tabs[0]
    $null=& $control close $removed.local
    $closed=WaitState {param($event)$event.kind-eq'presented'-and$event.tabs.Count-eq2}
    if($removed.source-in@($closed.tabs.source)){throw 'Source tab still present after close'}
    $null=& $control close $ready.hwnd
    if(-not$bridge.WaitForExit(10000)){throw 'First mirror bridge did not exit'}
    $ready=Launch
    $reopened=WaitState {param($event)$event.kind-eq'presented'-and$event.tabs.Count-eq2}
    if([string]::Join(',',@($closed.tabs.source))-ne[string]::Join(',',@($reopened.tabs.source))){throw 'Reopened membership differs'}
    @{passed=$true;minimize_restore=$true;initial=$initial;activated=$active;closed=$closed;reopened=$reopened;events=$evidence}|ConvertTo-Json -Depth 12|Set-Content (Join-Path $directory 'mirror-test-result.json')
    'Mirror minimize/restore, activation, source close, and independent Host reopen passed.'
} finally {
    if($ready){$null=& $control close $ready.hwnd}
    if($bridge-and-not$bridge.HasExited){$null=$bridge.WaitForExit(10000)}
    $watcher.Dispose()
}
