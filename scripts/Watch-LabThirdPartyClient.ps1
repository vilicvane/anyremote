#Requires -Version 7.0
[CmdletBinding()]
param([Parameter(Mandatory)][string]$Record)
$ErrorActionPreference='Stop'
$run=Get-Content -LiteralPath $Record -Raw|ConvertFrom-Json
try {
 $clients=if($run.PSObject.Properties.Name -contains 'clients'){@($run.clients)}else{@($run)}
 # Kernel process waits, not polling. A closed member never restores a session
 # still used by another member. Start times protect against PID reuse.
 foreach($entry in $clients){
  $client=Get-Process -Id $entry.client_pid -ErrorAction SilentlyContinue
  if($client -and $client.StartTime.ToUniversalTime().Ticks -eq $entry.client_start_ticks){$client.WaitForExit()}
 }
}finally{
 try {$null=& "$PSScriptRoot\Restore-LabThirdPartySession.ps1" -Record $Record}
 catch {@{error=$_.Exception.Message;record=$Record}|ConvertTo-Json|Set-Content (Join-Path (Split-Path $Record) 'restoration-error.json')}
}
