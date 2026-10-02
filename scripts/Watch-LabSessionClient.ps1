#Requires -Version 7.0
[CmdletBinding()]
param([Parameter(Mandatory)][string]$LaunchFile)
$ErrorActionPreference='Stop'
$record=Get-Content -LiteralPath $LaunchFile -Raw | ConvertFrom-Json
try {
    $client=Get-Process -Id $record.client_pid -ErrorAction SilentlyContinue
    if($client -and $client.StartTime.ToUniversalTime().Ticks -eq $record.client_start_ticks){
        # Process exit is the normal disconnect event; no polling loop.
        $client.WaitForExit()
    }
} finally {
    try {
        $restore=& "$PSScriptRoot\Stop-LabSessionClient.ps1" -RunName $record.run
        $restore | Set-Content -LiteralPath (Join-Path (Split-Path $LaunchFile) 'restoration.json')
    } catch {
        @{error=$_.Exception.Message;run=$record.run} | ConvertTo-Json | Set-Content -LiteralPath (Join-Path (Split-Path $LaunchFile) 'restoration-error.json')
    }
}
