#requires -Version 7.0
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$BinaryDirectory,
    [Parameter(Mandatory)][string]$EvidenceDirectory
)

# Deterministic fault injection only into the verified child of this run's host.
# Reuses VM/session guards, mutual TLS, fixture input/pixel checks, and cleanup.
& (Join-Path $PSScriptRoot 'Test-RemoteDebug.ps1') -BinaryDirectory $BinaryDirectory -EvidenceDirectory $EvidenceDirectory -MediaIsolation
