#Requires -Version 7.0
[CmdletBinding()]
param()
$ErrorActionPreference = 'Stop'
$repo = Split-Path $PSScriptRoot -Parent
$request = & (Join-Path $PSScriptRoot 'Submit-LabVmRequest.ps1') -Action thumbnailInfo -ArgumentsJson '{"width":1024,"height":768}' -TimeoutSeconds 30 | ConvertFrom-Json
$timer = [Diagnostics.Stopwatch]::StartNew()
while (-not (Test-Path -LiteralPath $request.response_path) -and $timer.Elapsed.TotalSeconds -lt 25) { Start-Sleep -Milliseconds 100 }
$response = Get-Content -LiteralPath $request.response_path -Raw | ConvertFrom-Json
if (-not $response.ok) { $response | ConvertTo-Json -Depth 10; throw 'Thumbnail request failed.' }
$offset = switch ($response.result.byteLength) { 1572864 {0} 1572868 {4} default {throw 'Unknown image layout; inspect raw metadata.'} }
# This host returns an extra four bytes. Preserve the original and record the
# explicit view offset; this derived image is a UI diagnostic, not probe evidence.
$raw = Join-Path $repo ('artifacts\lab-vm\exchange\files\' + $response.result.rawFile)
$png = Join-Path $repo ('artifacts\lab-screen-' + $request.id + '.png')
& python (Join-Path $PSScriptRoot 'Convert-LabThumbnail.py') $raw $png --offset $offset
if ($LASTEXITCODE -ne 0) { throw 'Thumbnail conversion failed.' }
@{request_id=$request.id;raw=$raw;png=$png;view_offset=$offset} | ConvertTo-Json -Compress
