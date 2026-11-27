# Exercise two new Explorer windows in the interactive session of a test machine.
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$ExpectedComputer,
    [Parameter(Mandatory)][string]$Fixture,
    [ValidateSet('Copy', 'SourceView', 'DirectCopy', 'DirectLeave', 'MoveWithinWindow', 'EscapeWithinWindow',
        'Escape', 'Refuse', 'CancelRoot', 'CancelControl')]
    [string]$Mode = 'Copy'
)

$ErrorActionPreference = 'Stop'
if ([Environment]::MachineName -ine $ExpectedComputer -or
    [Diagnostics.Process]::GetCurrentProcess().SessionId -eq 0) {
    throw 'Run this test in the named lab computer interactive session.'
}

$binary = (Get-Item -LiteralPath $Fixture).FullName
$trial = Join-Path $env:TEMP ('AnyRemoteExplorerDrag-' + [guid]::NewGuid().ToString('N'))
$source = (New-Item -Type Directory -Path (Join-Path $trial source) -Force).FullName
$target = (New-Item -Type Directory -Path (Join-Path $trial target)).FullName
$destination = $target
$withinView = $Mode -in @('MoveWithinWindow', 'EscapeWithinWindow')
$copying = $Mode -in @('Copy', 'SourceView', 'DirectCopy')
if ($withinView) {
    $destination = (New-Item -Type Directory -Path (Join-Path $source AnyRemoteDropHere)).FullName
}
$leaf = 'AnyRemoteDragItem.txt'
$sample = [guid]::NewGuid().ToByteArray()
[IO.File]::WriteAllBytes((Join-Path $source $leaf), $sample)
$expectedDigest = (Get-FileHash -LiteralPath (Join-Path $source $leaf)).Hash

$shell = New-Object -ComObject Shell.Application
$existing = @($shell.Windows() | ForEach-Object { try { [long]$_.HWND } catch {} })
$created = @{}

function Get-FolderView([string]$Folder) {
    $shell.Windows() | Where-Object {
        try { $_.Document.Folder.Self.Path -ieq $Folder } catch { $false }
    }
}

function Open-TestView([string]$Folder) {
    $shell.Explore($Folder)
    for ($i = 0; $i -lt 100; $i++) {
        $views = @(Get-FolderView $Folder)
        if ($views.Count) { break }
        Start-Sleep -Milliseconds 100
    }
    if ($views.Count -ne 1) { throw 'A fresh Explorer view did not appear.' }
    $handle = [long]$views[0].HWND
    if ($existing -contains $handle -or $created.ContainsValue($handle)) {
        throw 'Explorer reused another test or pre-existing window.'
    }
    $created[$Folder] = $handle
}

function Close-TestView([string]$Folder) {
    $handle = $created[$Folder]
    $views = @($shell.Windows() | Where-Object {
        try { [long]$_.HWND -eq $handle } catch { $false }
    })
    if ($views.Count -eq 0) { return }
    if ($views.Count -ne 1 -or $views[0].Document.Folder.Self.Path -ine $Folder) {
        throw 'The test window was repurposed. Its contents have been preserved.'
    }
    $views[0].Quit()
    for ($i = 0; $i -lt 40; $i++) {
        if (@(Get-FolderView $Folder).Count -eq 0) { return }
        Start-Sleep -Milliseconds 100
    }
    throw 'A test window is still open.'
}

try {
    Open-TestView $target
    Open-TestView $source
    $handles = [string]$created[$source] + ' ' + [string]$created[$target]
    [IO.File]::WriteAllText((Join-Path $trial roots.txt), $handles)

    $trace = Join-Path $trial native.log
    $argsForTest = '"' + $ExpectedComputer + '" "' + $trial + '"'
    if ($Mode -ne 'Copy') { $argsForTest += " $Mode" }
    $process = Start-Process -PassThru -WindowStyle Hidden -FilePath $binary -ArgumentList $argsForTest -RedirectStandardOutput $trace
    try {
        $null = $process.Handle
        if (!$process.WaitForExit(30000)) { throw "The native trial timed out. See $trace" }
        if ($process.ExitCode -ne 0) { throw "Native trial exited with $($process.ExitCode). See $trace" }
    } finally {
        $process.Dispose()
    }

    # Shell transfers can finish after the target returns from Drop.
    $copy = Join-Path $destination $leaf
    $received = $false
    for ($i = 0; $i -lt 50; $i++) {
        if ((Test-Path -LiteralPath $copy) -and (Get-FileHash -LiteralPath $copy).Hash -ceq $expectedDigest -and
                ($Mode -ne 'MoveWithinWindow' -or !(Test-Path -LiteralPath (Join-Path $source $leaf)))) {
            $received = $true
            break
        }
        Start-Sleep -Milliseconds 100
    }
    $sourceRetained = Test-Path -LiteralPath (Join-Path $source $leaf)
    if ($Mode -eq 'MoveWithinWindow') {
        if (!$received -or $sourceRetained -or @(Get-ChildItem -Force -LiteralPath $destination).Count -ne 1 -or
                @(Get-ChildItem -Force -LiteralPath $target).Count -ne 0) {
            throw "Expected a single native move into the original window's folder. See $trace"
        }
    } else {
        if (!$sourceRetained -or (Get-FileHash -LiteralPath (Join-Path $source $leaf)).Hash -cne $expectedDigest) {
            throw "The original file changed during $Mode. See $trace"
        }
        if ($copying -and !$received) { throw "Expected an exact native copy. See $trace" }
        $expectedSourceCount = if ($withinView) { 2 } else { 1 }
        if (!$copying -and (@(Get-ChildItem -Force -LiteralPath $target).Count -ne 0 -or
                @(Get-ChildItem -Force -LiteralPath $destination).Count -ne 0 -or
                @(Get-ChildItem -Force -LiteralPath $source).Count -ne $expectedSourceCount)) {
            throw "Unexpected file after native refusal. See $trace"
        }
    }
} finally {
    $failures = @(
        foreach ($folder in $created.Keys) {
            try { Close-TestView $folder } catch { $_.Exception.Message }
        }
    )
    if ($failures.Count) { throw ($failures -join ' ') }
}

[pscustomobject]@{
    mode = $Mode
    nativeEvents = [IO.File]::ReadAllLines($trace)
    exactCopy = $copying -and $received
    exactMove = $Mode -eq 'MoveWithinWindow' -and $received -and !$sourceRetained
    sourceRetained = $sourceRetained
    trial = $trial
}
