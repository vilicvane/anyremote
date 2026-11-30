#Requires -Version 7.0
# Validate UI2 samples taken while the same press crosses a target twice.
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$ViewerGesture,
    [Parameter(Mandatory)][string]$TargetTitle
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
$samples = @(Get-Content -LiteralPath $ViewerGesture | Where-Object { $_.Trim() } | ConvertFrom-Json)
$labels = 'approach','tabfirst','leave','tabagain','after'
if ($samples.Count -ne $labels.Count) { throw 'Incomplete hover trial.' }
for ($i = 0; $i -lt $samples.Count; $i++) {
    $s = $samples[$i]
    if ($s.label -cne $labels[$i] -or ($i -and [datetimeoffset]$s.utc -le [datetimeoffset]$samples[$i-1].utc)) {
        throw "Unexpected sample order at $($labels[$i])."
    }
    if ($s.label -eq 'after') {
        if ($s.left -or $s.visible -or $s.hit -cne 'AnyRemoteDebugViewer') {
            throw 'Expected a released button and a hidden overlay over the mapped window.'
        }
        continue
    }
    if (!$s.left -or !$s.visible -or $s.rect.r -le $s.rect.l -or $s.rect.b -le $s.rect.t) {
        throw "Missing held drag feedback at $($s.label)."
    }
    if ($s.label -in 'tabfirst','tabagain') {
        if ($s.hit -cne 'AnyRemoteDebugViewer' -or $s.title -cne $TargetTitle) {
            throw "Wrong mapped target at $($s.label)."
        }
    } elseif ($s.hit -cnotin 'Progman','WorkerW') {
        throw "Expected a desktop gap at $($s.label)."
    }
}
'Feedback remained visible on both target visits and disappeared on release.'
