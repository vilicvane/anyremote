#requires -Version 7.0
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$BinaryDirectory,
    [Parameter(Mandatory)][string]$EvidenceDirectory,
    [switch]$ViewerFocus
)

# Reuse the dedicated-VM and owned-process guards, QUIC identity setup, bounded
# event waits and cleanup/evidence handling of the existing remote acceptance.
& (Join-Path $PSScriptRoot 'Test-RemoteDebug.ps1') -BinaryDirectory $BinaryDirectory -EvidenceDirectory $EvidenceDirectory -WindowFamily -ViewerFocus:$ViewerFocus
