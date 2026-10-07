#Requires -Version 7.0
[CmdletBinding()]
param(
 [Parameter(Mandatory)][string]$Record,
 [ValidateRange(1,20)][int]$Minutes=10,
 [switch]$Frameless,[switch]$Exchange,[switch]$CleanupOnly
)
# Run from the user's own terminal: tool-launched processes may see a different
# CurrentUser Root store. The same process must verify installation and cleanup.
$ErrorActionPreference='Stop'
$PSNativeCommandUseErrorActionPreference=$false
. "$PSScriptRoot/LabEnvironment.ps1"
. "$PSScriptRoot/LabVisibleClient.ps1"
$Record=(Resolve-Path -LiteralPath $Record).Path
$run=Get-Content -LiteralPath $Record -Raw|ConvertFrom-Json
Use-LabRecord $run
$out=Split-Path $Record
$metadata=$run.signing_certificate
if(-not $metadata -or $metadata.thumbprint -cne $run.client_signer_thumbprint -or -not $metadata.private_key_removed){throw 'Missing signing metadata or signing key cleanup confirmation'}
if((Get-FileHash -LiteralPath $metadata.path).Hash -cne $metadata.sha256){throw 'Signing certificate file changed'}
$certificate=[Security.Cryptography.X509Certificates.X509Certificate2]::new($metadata.path)
if($certificate.Thumbprint -cne $metadata.thumbprint -or $certificate.Subject -cne $metadata.subject -or $certificate.Subject -notmatch '^CN=AnyRemote Lab Client [a-f0-9]{32}$'){throw 'Unexpected test certificate'}
$state=@{started=[DateTimeOffset]::Now.ToString('o');sid=[Security.Principal.WindowsIdentity]::GetCurrent().User.Value;minutes=$Minutes;thumbprint=$certificate.Thumbprint;cleanup_only=[bool]$CleanupOnly}
$lifecycle=Join-Path $out ('trust-lifecycle-'+[Guid]::NewGuid().ToString('N')+'.json')
$store=[Security.Cryptography.X509Certificates.X509Store]::new('Root',[Security.Cryptography.X509Certificates.StoreLocation]::CurrentUser)
$ownsTrust=$false
$clientProcess=$null
$clientStarted=$false
try {
 $store.Open([Security.Cryptography.X509Certificates.OpenFlags]::ReadWrite)
 $matches=$store.Certificates.Find('FindByThumbprint',$certificate.Thumbprint,$false)
 foreach($entry in $matches){
  if([Convert]::ToBase64String($entry.RawData) -cne [Convert]::ToBase64String($certificate.RawData)){throw 'Existing certificate differs; leaving it untouched'}
 }
 $ownsTrust=$true
 if(-not $CleanupOnly){
  if((Get-FileHash -LiteralPath $run.client_binary).Hash -cne $run.client_sha256){throw 'Signed client binary changed'}
  if($certificate.NotAfter -le (Get-Date).AddMinutes($Minutes)){throw 'Certificate expires before this test completes; prepare a fresh signed build'}
  if($matches.Count -eq 0){
   Write-Host ('Windows will ask to trust '+$certificate.Subject+'. This is temporary and will be removed when the client closes or the test deadline expires.')
   $store.Add($certificate)
  }
  $store.Close()
  $store.Open([Security.Cryptography.X509Certificates.OpenFlags]::ReadOnly)
  if($store.Certificates.Find('FindByThumbprint',$certificate.Thumbprint,$false).Count -ne 1){throw 'Trust is not visible after reopening the store. Run from a PowerShell opened through the Start menu.'}
  $store.Close()
  $signature=Get-AuthenticodeSignature -LiteralPath $run.client_binary
  $state.signature=$signature.Status.ToString()
  if($signature.Status -ne 'Valid' -or $signature.SignerCertificate.Thumbprint -cne $certificate.Thumbprint){throw ('Client signature is not trusted: '+$signature.StatusMessage)}
  $clientOut=Join-Path $out ('client-'+[Guid]::NewGuid().ToString('N'))
  $client=Start-LabVisibleClient -Run $run -Out $clientOut -Frameless:$Frameless -Exchange:$Exchange
  $clientProcess=Get-Process -Id $client.client_pid
  if($clientProcess.StartTime.ToUniversalTime().Ticks -ne $client.client_start_ticks){throw 'Client process identity changed'}
  $clientStarted=$true
  $state.client=$client
  $state.stage='user acceptance'
  $state|ConvertTo-Json -Depth 6|Set-Content -LiteralPath $lifecycle
  Write-Host ('Signed client opened for up to '+$Minutes+' minutes. Keep this terminal open. Close the client when finished; certificate trust and the VM session will be restored.')
  $state.deadline_expired=-not $clientProcess.WaitForExit($Minutes*60000)
 }
}catch{
 $state.error=$_.Exception.ToString()
 Write-Warning $state.error
}finally{
 $store.Close()
 try {
  if($clientProcess -and -not $clientProcess.HasExited){
   $null=$clientProcess.CloseMainWindow()
   if(-not $clientProcess.WaitForExit(15000)){$clientProcess.Kill();$clientProcess.WaitForExit()}
  }
 }catch{$state.client_cleanup_error=$_.Exception.ToString()}
 if($ownsTrust){
  try {
   & certutil.exe -user -delstore Root $certificate.Thumbprint *> ($lifecycle+'.remove.log')
   $state.cleanup_exit=$LASTEXITCODE
   & certutil.exe -user -store Root $certificate.Thumbprint *> ($lifecycle+'.check.log')
   $state.postcheck_exit=$LASTEXITCODE
   $store.Open([Security.Cryptography.X509Certificates.OpenFlags]::ReadOnly)
   $state.postcheck_count=$store.Certificates.Find('FindByThumbprint',$certificate.Thumbprint,$false).Count
   $store.Close()
   $state.cleanup_confirmed=$state.postcheck_exit -eq -2146893807 -and $state.postcheck_count -eq 0
  }catch{$state.cleanup_error=$_.Exception.ToString();$state.cleanup_confirmed=$false}
 }
 $store.Dispose();$certificate.Dispose()
 # Certificate cleanup does not depend on VM management being available.
 if($clientStarted){
  try {$null=& "$PSScriptRoot/Restore-LabThirdPartySession.ps1" -Record $Record;$state.session_restored=$true}
  catch{$state.session_restored=$false;$state.restoration_error=$_.Exception.ToString()}
 }
 $state.finished=[DateTimeOffset]::Now.ToString('o')
 $state|ConvertTo-Json -Depth 6|Set-Content -LiteralPath $lifecycle
}
Write-Host ('Cleanup confirmed: '+$state.cleanup_confirmed)
Write-Host ('Report: '+$lifecycle)
if(-not $state.cleanup_confirmed){throw 'Certificate removal was not confirmed. Keep this terminal open and run this command again with -CleanupOnly.'}
if($state.error){throw $state.error}
if($state.restoration_error){throw ('Certificate trust was removed, but VM restoration failed: '+$state.restoration_error)}
