#requires -Version 7.0
param([switch]$ChildThreadSource)
$ErrorActionPreference = 'Stop'
if ($env:COMPUTERNAME -cne 'ANYREMOTE-LAB') { throw 'Dedicated ANYREMOTE-LAB only.' }
if ([Diagnostics.Process]::GetCurrentProcess().SessionId -eq 0) { throw 'Interactive session required.' }
Add-Type -LiteralPath (Join-Path $PSScriptRoot 'OleFixture.cs')
[OleFixture]::Run([bool]$ChildThreadSource)
