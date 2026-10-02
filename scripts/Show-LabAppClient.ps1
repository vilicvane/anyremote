#Requires -Version 7.0
[CmdletBinding()]
param([string] $ExerciseFile, [ValidateRange(0,2000)][int] $ExercisePauseMs = 0, [switch] $DiagnosticCommit,
    [ValidateRange(50,800)][int] $ContentScalePercent)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$repo = Split-Path $PSScriptRoot -Parent
$exe = Join-Path $repo 'target\iteration8\debug\anyremote-app-client.exe'
$evidence = Join-Path $repo 'artifacts\app-demo-20261001-08'
$token = Join-Path $repo 'artifacts\app-demo-20261001-01\session-token.txt'
foreach ($path in @($exe,$token)) {
    if (-not (Test-Path -LiteralPath $path -PathType Leaf)) { throw "Required demo file is missing: $path" }
}
$id = [DateTime]::UtcNow.ToString('yyyyMMddTHHmmssfffZ') + '-' + [Guid]::NewGuid().ToString('N').Substring(0,8)
$exercise = -not [string]::IsNullOrWhiteSpace($ExerciseFile)
if ($exercise) { $ExerciseFile = (Resolve-Path -LiteralPath $ExerciseFile).Path }
$out = Join-Path $evidence ($(if ($exercise) { 'exercise-' } else { 'viewer-' }) + $id)
$arguments = @('--vm','027e6e7d-f556-4fe7-8f75-f117f18c4428','--service','b8f17f92-eba9-4ed8-871f-93601ed34276',
    '--token-file',('"'+$token+'"'),'--out',('"'+$out+'"'),'--seconds',$(if ($exercise) { '45' } else { '3600' }))
if ($exercise) { $arguments += @('--exercise-file',('"'+$ExerciseFile+'"'),'--exercise-pause-ms',[string]$ExercisePauseMs) }
if ($PSBoundParameters.ContainsKey('ContentScalePercent')) { $arguments += @('--content-scale-percent',[string]$ContentScalePercent) }
if ($DiagnosticCommit) {
    if ($exercise) { throw 'DiagnosticCommit requires the interactive viewer.' }
    $arguments += '--enable-diagnostic-commit'
}
$p = Start-Process -FilePath $exe -WorkingDirectory $repo -ArgumentList $arguments -PassThru -WindowStyle $(if ($exercise) { 'Hidden' } else { 'Normal' })
$record = @{pid=$p.Id;out=$out;exercise_file=$ExerciseFile;started_utc=[DateTime]::UtcNow.ToString('o');executable_sha256=(Get-FileHash $exe).Hash}
$record | ConvertTo-Json | Set-Content -LiteralPath (Join-Path $evidence ('client-launch-' + $id + '.json'))
if ($exercise) {
    if (-not $p.WaitForExit(55000)) { throw "Exercise has not exited; inspect PID $($p.Id) and $out before retrying." }
    $record.exit_code = $p.ExitCode
    if ($p.ExitCode -ne 0) { throw "Exercise failed; inspect $out\exercise.json." }
}
$record | ConvertTo-Json -Compress
