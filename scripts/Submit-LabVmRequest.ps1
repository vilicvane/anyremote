#Requires -Version 7.0
[CmdletBinding()]
param(
    [Parameter(Mandatory)]
    [ValidateSet('status','start','stop','save','checkpoint','restore','guestInvoke','copyToGuest','copyFromGuest','keyboard','signInGuest','thumbnail','thumbnailInfo','quit')]
    [string] $Action,
    [string] $ArgumentsJson = '{}',
    [ValidateRange(1,600)][int] $TimeoutSeconds = 60,
    [string] $ExchangeDirectory = (Join-Path (Split-Path $PSScriptRoot -Parent) 'artifacts\lab-vm\exchange')
)
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$exchange = [IO.Path]::GetFullPath($ExchangeDirectory)
$readyPath = Join-Path $exchange 'controller-ready.json'
if (-not (Test-Path -LiteralPath $readyPath -PathType Leaf)) { throw 'The VM controller has not published its ready marker.' }
$arguments = $ArgumentsJson | ConvertFrom-Json -AsHashtable
if ($arguments -isnot [System.Collections.IDictionary]) { throw 'ArgumentsJson must be a JSON object.' }
$id = [Guid]::NewGuid().ToString('D')
$request = [ordered]@{ id = $id; action = $Action; timeoutSeconds = $TimeoutSeconds; args = $arguments }
$json = $request | ConvertTo-Json -Depth 20 -Compress
if ([Text.Encoding]::UTF8.GetByteCount($json) -gt 128KB) { throw 'Request exceeds 128 KiB.' }
$pending = Join-Path $exchange "inbox\$id.pending"
$requestPath = Join-Path $exchange "inbox\$id.json"
$stream = [IO.File]::Open($pending, [IO.FileMode]::CreateNew, [IO.FileAccess]::Write, [IO.FileShare]::None)
try {
    $bytes = [Text.Encoding]::UTF8.GetBytes($json)
    $stream.Write($bytes, 0, $bytes.Length)
    $stream.Flush($true)
} finally { $stream.Dispose() }
[IO.File]::Move($pending, $requestPath, $false)
# Never print the guest script, typed text, or request arguments.
[ordered]@{ id = $id; action = $Action; response_path = (Join-Path $exchange "outbox\$id.json") } | ConvertTo-Json
