#Requires -Version 7.0
# Check a real two-machine trial: the viewer crosses desktop space and releases
# over the other viewer, then clicks its terminal body and types the marker 6.
[CmdletBinding(DefaultParameterSetName='Merge')]
param(
    [Parameter(Mandatory)][string]$Before,
    [Parameter(Mandatory)][string]$ViewerGesture,
    [Parameter(ParameterSetName='Merge',Mandatory)]
    [Parameter(ParameterSetName='Adjacent',Mandatory)][string]$AfterRelease,
    [Parameter(ParameterSetName='Immediate',Mandatory)][switch]$ImmediateInput,
    [Parameter(ParameterSetName='Immediate')][switch]$BeforeClick,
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
if ($ImmediateInput) {
    # The first 6 is typed after physical UP, before the driver clicks the
    # destination body. The second is typed immediately after that click.
    $samples = @(Read-Records $ViewerGesture)
    $expectedSamples = if ($BeforeClick) { 'gap,target,up,key' } else { 'gap,target,up,key,body' }
    $expectedKeys = if ($BeforeClick) { '6' } else { '66' }
    if (($samples.label -join ',') -cne $expectedSamples -or
        !$samples[0].left -or !$samples[0].visible -or
        !$samples[1].left -or !$samples[1].visible -or $samples[1].hit -cne 'AnyRemoteDebugViewer') {
        throw 'Expected a held drag across the gap and onto the other mapped window.'
    }
    for ($i = 2; $i -lt $samples.Count; $i++) {
        if ($samples[$i].left -or $samples[$i].visible -or
            [datetimeoffset]$samples[$i].utc -le [datetimeoffset]$samples[$i-1].utc) {
            throw 'Unexpected capture, overlay or event order after release.'
        }
    }
    $typed = Read-Source $AfterTyping
    $targetTitle = $samples[1].title
    $dest = @($beforeDrag.Windows | Where-Object { $targetTitle -cin $_.tabs.name })
    $src = @($beforeDrag.Windows | Where-Object { $b -cin $_.tabs.name })
    if ($src.Count -ne 1 -or $dest.Count -ne 1 -or $src[0].hwnd -eq $dest[0].hwnd -or
        $dest[0].hwnd -ne $typed.Desktop.foreground -or $typed.Time -le $beforeDrag.Time) {
        throw 'Expected the original receiving window in the foreground after the merge.'
    }
    $expectedRoots = 0
    foreach ($old in $beforeDrag.Windows) {
        $peers = @($old.tabs.name | Where-Object { $_ -cne $b })
        $received = $old.hwnd -eq $dest[0].hwnd
        if (!$peers.Count -and !$received) { continue }
        $expectedRoots++
        $root = @($typed.Windows | Where-Object hwnd -EQ $old.hwnd)
        if ($root.Count -ne 1 -or $root[0].pid -ne $old.pid -or $root[0].birth -cne $old.birth) {
            throw 'An original Terminal root was unexpectedly lost or replaced.'
        }
        $tabs = @($root[0].tabs.name)
        $rest = @($tabs | Where-Object { $_ -cne $b })
        if (($rest -join '|') -cne ($peers -join '|') -or
            @($tabs | Where-Object { $_ -ceq $b }).Count -ne [int]$received) {
            throw 'Unexpected native tab membership or order.'
        }
    }
    if ($typed.Windows.Count -ne $expectedRoots -or
        $typed.Keys.B -cne ($beforeDrag.Keys.B + $expectedKeys)) {
        throw 'Expected the merged tab to receive each physical key exactly once.'
    }
    foreach ($key in $beforeDrag.Keys.PSObject.Properties.Name | Where-Object { $_ -cne 'B' }) {
        if ($typed.Keys.$key -cne $beforeDrag.Keys.$key) { throw "Unexpected input to tab $key." }
    }
    [pscustomobject]@{ OriginalTarget = $dest[0].hwnd; ReceivedBy = $b; ReceivedKeys = $expectedKeys.Length }
    return
}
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
