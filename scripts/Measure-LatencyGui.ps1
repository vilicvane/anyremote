[CmdletBinding()]
param(
    [Parameter(Mandatory)][UInt64]$ViewerHwnd,
    [Parameter(Mandatory)][UInt32]$ViewerPid,
    [Parameter(Mandatory)][UInt32]$SourcePid,
    [Parameter(Mandatory)][UInt64]$SourceHwnd,
    [Parameter(Mandatory)][string]$ViewerOutput,
    [Parameter(Mandatory)][string]$TemplatePng,
    [Parameter(Mandatory)][string]$OutputDirectory,
    [ValidateRange(1,100)][int]$Samples = 10,
    [string]$Text = 'Shortcut 中文',
    [string]$ToolsDirectory = (Join-Path $PSScriptRoot '../target/iteration7/debug/examples'),
    [ValidateRange(1,60)][int]$TimeoutSeconds = 10
)

$ErrorActionPreference = 'Stop'
if (Test-Path -LiteralPath $OutputDirectory) { throw 'Choose a new benchmark output directory.' }
$null = New-Item -ItemType Directory -Path $OutputDirectory
$latencyOutput = (Resolve-Path -LiteralPath $OutputDirectory).Path
$latencyViewer = (Resolve-Path -LiteralPath $ViewerOutput).Path
$latencyTemplate = (Resolve-Path -LiteralPath $TemplatePng).Path
$latencyCommitTool = (Resolve-Path -LiteralPath (Join-Path $ToolsDirectory 'latency_gui_commit.exe')).Path
$latencyReportTool = (Resolve-Path -LiteralPath (Join-Path $ToolsDirectory 'latency_gui_report.exe')).Path

# Test orchestration waits for file notifications; it does not poll the desktop
# or add a periodic timer to either product process. Register before input so
# notifications that race with report reads remain signaled.
if (-not ('AnyRemoteLatencyWatch' -as [type])) {
    Add-Type -TypeDefinition @'
using System;
using System.IO;
using System.Threading;
public sealed class AnyRemoteLatencyWatch : IDisposable {
    private readonly AutoResetEvent changed = new AutoResetEvent(false);
    private readonly FileSystemWatcher watcher;
    public AnyRemoteLatencyWatch(string directory) {
        watcher = new FileSystemWatcher(directory);
        watcher.NotifyFilter = NotifyFilters.LastWrite | NotifyFilters.FileName | NotifyFilters.Size;
        watcher.Changed += (s,e) => Signal();
        watcher.Created += (s,e) => Signal();
        watcher.Renamed += (s,e) => Signal();
        watcher.Error += (s,e) => Signal();
        watcher.EnableRaisingEvents = true;
    }
    private void Signal() { try { changed.Set(); } catch (ObjectDisposedException) {} }
    public bool Wait(int timeoutMs) { return changed.WaitOne(timeoutMs); }
    public void Dispose() { watcher.Dispose(); changed.Dispose(); }
}
'@
}

$latencyWatch = [AnyRemoteLatencyWatch]::new($latencyViewer)
$latencyResults = [System.Collections.Generic.List[object]]::new()
$latencyRunId = [Guid]::NewGuid().ToString('N').Substring(0,12)

function Send-LatencyAction([string]$CommitId, [string]$Action) {
    $latencyReceipt = & $latencyCommitTool --viewer-hwnd $ViewerHwnd --viewer-pid $ViewerPid --source-pid $SourcePid --source-hwnd $SourceHwnd --commit-id $CommitId --action $Action --text $Text
    if ($LASTEXITCODE -ne 0) { throw "Viewer rejected $Action ($CommitId)." }
    return $latencyReceipt | ConvertFrom-Json
}
function Wait-LatencyPixels([string]$CommitId, [bool]$Blank) {
    $latencyDeadline = [System.Diagnostics.Stopwatch]::StartNew()
    while ($true) {
        $latencyArguments = @('--trace', (Join-Path $latencyViewer 'client-trace.jsonl'), '--template-png', $latencyTemplate, '--commit-id', $CommitId)
        if ($Blank) { $latencyArguments += '--expect-blank' }
        $latencyJson = & $latencyReportTool @latencyArguments
        if ($LASTEXITCODE -ne 0) { throw "Cannot verify diagnostic evidence for $CommitId." }
        $latencyReport = $latencyJson | ConvertFrom-Json
        if ($latencyReport.success) { return $latencyReport }
        if ($latencyReport.diagnostic_records_dropped -gt 0) { throw 'Diagnostic frames or traces were dropped; first-frame latency cannot be verified.' }
        $latencyRemaining = [int][Math]::Ceiling($TimeoutSeconds * 1000 - $latencyDeadline.Elapsed.TotalMilliseconds)
        if ($latencyRemaining -le 0) { throw "Timed out verifying $CommitId : $($latencyReport.pending_reason)" }
        $null = $latencyWatch.Wait($latencyRemaining)
    }
}
function Measure-LatencyAction([string]$CommitId, [string]$Action, [bool]$Blank) {
    $null = Send-LatencyAction $CommitId $Action
    try {
        return Wait-LatencyPixels $CommitId $Blank
    } finally {
        # End this explicit observation segment even when verification fails.
        # This endpoint only stops local diagnostic recording; it sends no input.
        $null = Send-LatencyAction $CommitId 'finish'
    }
}

$latencyFailure = $null
try {
    # The controller must independently save original text/selection and verify
    # the EDIT is initially empty. This script never opens another APP channel.
    for ($latencyIndex = 0; $latencyIndex -lt $Samples; $latencyIndex++) {
        $latencyCommitId = "gui-$latencyRunId-$latencyIndex"
        $latencySample = Measure-LatencyAction $latencyCommitId 'commit' $false
        $latencyResults.Add($latencySample)
        $latencySample | ConvertTo-Json -Depth 20 | Set-Content -LiteralPath (Join-Path $latencyOutput "sample-$latencyIndex.json") -Encoding utf8
        $latencyClearId = "clear-$latencyRunId-$latencyIndex"
        $latencyClear = Measure-LatencyAction $latencyClearId 'clear' $true
        $latencyClear | ConvertTo-Json -Depth 20 | Set-Content -LiteralPath (Join-Path $latencyOutput "clear-$latencyIndex.json") -Encoding utf8
    }
} catch {
    $latencyFailure = $_.Exception.Message
} finally {
    $latencyWatch.Dispose()
    $latencyTimes = @($latencyResults | ForEach-Object { $_.commit_to_verified_paint_ms } | Sort-Object)
    $latencySummary = if ($latencyTimes.Count -gt 0) {
        [ordered]@{
            count = $latencyTimes.Count
            min_ms = $latencyTimes[0]
            median_ms = $latencyTimes[[Math]::Max(0,[Math]::Ceiling($latencyTimes.Count * 0.5)-1)]
            p95_ms = $latencyTimes[[Math]::Max(0,[Math]::Ceiling($latencyTimes.Count * 0.95)-1)]
            max_ms = $latencyTimes[-1]
        }
    } else { $null }
    [ordered]@{
        schema_version = 1
        kind = 'gui_queue_to_verified_glyph_paint'
        success = ($null -eq $latencyFailure)
        local_ime_exercised = $false
        monitor_scanout_measured = $false
        text = $Text
        source_pid = $SourcePid
        source_hwnd = $SourceHwnd
        viewer_output = $latencyViewer
        template_png = $latencyTemplate
        restoration = 'Lab controller must restore saved user text and selection; successful run leaves EDIT empty.'
        summary = $latencySummary
        error = $latencyFailure
        samples = $latencyResults.ToArray()
    } | ConvertTo-Json -Depth 30 | Set-Content -LiteralPath (Join-Path $latencyOutput 'latency.json') -Encoding utf8
}
if ($latencyFailure) { throw $latencyFailure }
$latencySummary | ConvertTo-Json
