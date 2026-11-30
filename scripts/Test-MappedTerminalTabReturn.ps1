#Requires -Version 7.0
# Check a real two-machine trial: the viewer crosses desktop space and releases
# over the other viewer, then clicks its terminal body and types the marker 6.
[CmdletBinding(DefaultParameterSetName='Merge')]
param(
    [Parameter(Mandatory)][string]$Before,
    [Parameter(Mandatory)][string]$ViewerGesture,
    [Parameter(Mandatory)][string]$AfterRelease,
    [Parameter(Mandatory)][string]$AfterTyping,
    [Parameter(Mandatory)][string]$TabPrefix,
    [ValidateSet('AB','BA')][string]$ExpectedOrder = 'AB',
    # Optional preceding drop on the same row, to the right of the existing tab.
    [Parameter(ParameterSetName='Adjacent',Mandatory)][string]$AdjacentGesture,
    [Parameter(ParameterSetName='Adjacent',Mandatory)][string]$AfterAdjacentRelease
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

function Read-Records([string]$Path) {
    foreach ($line in [IO.File]::ReadLines((Get-Item -LiteralPath $Path).FullName)) {
        if ($line.Trim()) { ConvertFrom-Json -InputObject $line }
    }
}

function Read-Source([string]$Path) {
    $records = @(Read-Records $Path)
    $read = @($records | Where-Object step -CEQ 'read')
    $windows = @($records | Where-Object step -CEQ 'window' | ForEach-Object state)
    $keys = @($records | Where-Object step -CEQ 'key')
    if ($read.Count -ne 1 -or $keys.Count -ne 1 -or !$windows.Count) {
        throw "Incomplete Terminal snapshot in $Path"
    }
    $desktop = $read[0].state
    $handles = @($desktop.roots | ForEach-Object h)
    if ($handles.Count -ne $windows.Count -or
        @(Compare-Object $handles @($windows | ForEach-Object hwnd)).Count -ne 0) {
        throw "Terminal roots changed during observation in $Path"
    }
    if ($desktop.held -ne $false -or $desktop.capture -ne 0 -or $desktop.sourceCapture -ne 0) {
        throw "Mouse still down or captured in $Path"
    }
    [pscustomobject]@{
        Time = [datetimeoffset]$read[0].utc
        Windows = $windows
        Desktop = $desktop
        Keys = $keys[0].state
    }
}

$beforeDrag = Read-Source $Before
$a = "${TabPrefix}A"
$b = "${TabPrefix}B"
$destination = @($beforeDrag.Windows | Where-Object { $_.tabs.Count -eq 1 -and $_.tabs[0].name -ceq $a })
$source = @($beforeDrag.Windows | Where-Object { $_.tabs.Count -eq 1 -and $_.tabs[0].name -ceq $b })
if ($beforeDrag.Windows.Count -ne 2 -or $destination.Count -ne 1 -or $source.Count -ne 1 -or
    $source[0].pid -ne $destination[0].pid -or $source[0].birth -cne $destination[0].birth -or
    $source[0].hwnd -eq $destination[0].hwnd) {
    throw 'Expected two distinct Terminal roots of the same test process, one per page.'
}
$target = $destination[0]
$expectedTabs = if ($ExpectedOrder -eq 'AB') { @($a,$b) } else { @($b,$a) }

function Read-ViewerRelease([string]$Path) {
    $samples = @(Read-Records $Path)
    $gap = @($samples | Where-Object label -CEQ 'approach')
    $up = @($samples | Where-Object label -CEQ 'after')
    if ($gap.Count -ne 1 -or $up.Count -ne 1 -or
        [datetimeoffset]$gap[0].utc -ge [datetimeoffset]$up[0].utc -or
        !$gap[0].left -or !$gap[0].visible -or $gap[0].hit -cnotin 'Progman','WorkerW' -or
        $up[0].left -or $up[0].visible -or $up[0].hit -cne 'AnyRemoteDebugViewer') {
        throw 'Expected a held drag over the desktop, followed by release with its overlay removed.'
    }
    $up[0]
}

function Assert-Merged($snapshot) {
    if ($snapshot.Windows.Count -ne 1) {
        throw "Tab B failed to join A. Observed $($snapshot.Windows.Count) Terminal roots."
    }
    $window = $snapshot.Windows[0]
    if ($window.hwnd -ne $target.hwnd -or $window.pid -ne $target.pid -or
        $window.birth -cne $target.birth -or $snapshot.Desktop.foreground -ne $target.hwnd) {
        throw 'The surviving foreground window is not the original destination.'
    }
    $tabs = @($window.tabs)
    if ($tabs.Count -ne 2 -or $tabs[0].name -cne $expectedTabs[0] -or $tabs[1].name -cne $expectedTabs[1]) {
        throw "Unexpected insertion order. Expected $ExpectedOrder in the original destination."
    }
}

$mergeUp = Read-ViewerRelease $ViewerGesture
$released = Read-Source $AfterRelease
Assert-Merged $released
if ($PSCmdlet.ParameterSetName -eq 'Adjacent') {
    $outsideUp = Read-ViewerRelease $AdjacentGesture
    $outside = Read-Source $AfterAdjacentRelease
    $original = @($outside.Windows | Where-Object hwnd -EQ $target.hwnd)
    $detached = @($outside.Windows | Where-Object hwnd -NE $target.hwnd)
    if ($beforeDrag.Time -ge $outside.Time -or $outside.Time -ge $released.Time -or
        [datetimeoffset]$outsideUp.utc -ge [datetimeoffset]$mergeUp.utc -or
        $outsideUp.title -cne $a -or $original.Count -ne 1 -or $detached.Count -ne 1 -or
        $original[0].pid -ne $target.pid -or $original[0].birth -cne $target.birth -or
        $original[0].tabs.Count -ne 1 -or $original[0].tabs[0].name -cne $a -or
        $detached[0].pid -ne $target.pid -or $detached[0].birth -cne $target.birth -or
        $detached[0].tabs.Count -ne 1 -or $detached[0].tabs[0].name -cne $b) {
        throw 'Expected A and B to remain separate after release beside the tab.'
    }
    # The two native cursor readings are taken immediately after their releases.
    # Bind the comparison to the same stationary A window and its pre-merge tab.
    $rect = [int[]]($target.tabs[0].rect -split ',')
    $out = $outside.Desktop.cursor
    $in = $released.Desktop.cursor
    $outer = $target.outer
    foreach ($window in @($original[0], $released.Windows[0])) {
        foreach ($side in 'l','t','r','b') {
            if ($window.outer.$side -ne $outer.$side) { throw 'Destination moved between samples.' }
        }
    }
    if ($original[0].tabs[0].rect -cne $target.tabs[0].rect -or $rect.Count -ne 4 -or
        $out.x -lt ($rect[0] + $rect[2]) -or $out.x -ge $outer.r -or
        $in.x -lt $rect[0] -or $in.x -ge ($rect[0] + $rect[2]) -or
        @($out,$in | Where-Object { $_.y -lt $rect[1] -or $_.y -ge ($rect[1] + $rect[3]) }).Count) {
        throw 'Expected a release to the right of the tab followed by one over the tab itself.'
    }
}
$typed = Read-Source $AfterTyping
Assert-Merged $typed
if ($beforeDrag.Time -ge $released.Time -or $released.Time -ge $typed.Time -or
    $released.Keys.A -cne $beforeDrag.Keys.A -or $released.Keys.B -cne $beforeDrag.Keys.B -or
    $typed.Keys.A -cne $released.Keys.A -or $typed.Keys.B -cne ($released.Keys.B + '6')) {
    throw 'Expected the subsequent keystroke to appear exactly once in B.'
}
[pscustomobject]@{ OriginalTarget = $target.hwnd; Tabs = $expectedTabs; ReceivedBy = $b }
