#Requires -Version 7.0
[CmdletBinding()]
param([Parameter(Mandatory)][string]$Record)
$ErrorActionPreference='Stop'
$run=Get-Content -LiteralPath $Record -Raw|ConvertFrom-Json
try {
 $client=Get-Process -Id $run.client_pid -ErrorAction SilentlyContinue
 if($client -and $client.StartTime.ToUniversalTime().Ticks -eq $run.client_start_ticks){$client.WaitForExit()}
}finally{
 try {$null=& "$PSScriptRoot\Restore-LabThirdPartySession.ps1" -Record $Record}
 catch {@{error=$_.Exception.Message;record=$Record}|ConvertTo-Json|Set-Content (Join-Path (Split-Path $Record) 'restoration-error.json')}
}
