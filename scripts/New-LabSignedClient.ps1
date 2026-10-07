#Requires -Version 7.0
[CmdletBinding()]
param([Parameter(Mandatory)][string]$Record,[Parameter(Mandatory)][string]$Out)
$ErrorActionPreference='Stop'
. "$PSScriptRoot/LabEnvironment.ps1"
$run=Get-Content -LiteralPath $Record -Raw|ConvertFrom-Json
if((Get-FileHash -LiteralPath $run.client_binary).Hash -cne $run.client_sha256){throw 'Prepared client binary changed'}
if(Test-Path -LiteralPath $Out){throw 'A fresh signing output directory is required'}
Assert-LabNoReparse $Out
$Out=(New-Item -ItemType Directory -Path $Out).FullName
$id=[Guid]::NewGuid().ToString('N')
$directory=Join-Path ([Environment]::GetFolderPath('CommonDocuments')) ('AnyRemote-SignedClient-'+$id)
Assert-LabNoReparse $directory
$null=New-Item -ItemType Directory -Path $directory
# The authentication service must be able to read the executable. Only its
# owner, administrators, and SYSTEM can replace the staged build.
$acl=[Security.AccessControl.DirectorySecurity]::new()
$acl.SetAccessRuleProtection($true,$false)
foreach($sid in @([Security.Principal.WindowsIdentity]::GetCurrent().User.Value,'S-1-5-18','S-1-5-32-544')){
 $acl.AddAccessRule([Security.AccessControl.FileSystemAccessRule]::new([Security.Principal.SecurityIdentifier]::new($sid),'FullControl','ContainerInherit,ObjectInherit','None','Allow'))
}
$acl.AddAccessRule([Security.AccessControl.FileSystemAccessRule]::new([Security.Principal.SecurityIdentifier]::new('S-1-5-11'),'ReadAndExecute','ContainerInherit,ObjectInherit','None','Allow'))
Set-Acl -LiteralPath $directory -AclObject $acl
$executable=Join-Path $directory 'anyremote-app-client.exe'
Copy-Item -LiteralPath $run.client_binary -Destination $executable
$certificate=$null
try {
 $certificate=New-SelfSignedCertificate -Type CodeSigningCert -Subject ('CN=AnyRemote Lab Client '+$id) -CertStoreLocation Cert:\CurrentUser\My -KeyAlgorithm RSA -KeyLength 3072 -HashAlgorithm SHA256 -KeyExportPolicy NonExportable -NotBefore (Get-Date).AddMinutes(-5) -NotAfter (Get-Date).AddDays(1)
 $signature=Set-AuthenticodeSignature -LiteralPath $executable -Certificate $certificate -HashAlgorithm SHA256
 if($signature.SignerCertificate.Thumbprint -ne $certificate.Thumbprint){throw 'The client was not signed with the diagnostic certificate'}
 $certificatePath=Join-Path $Out 'client-signing.cer'
 $null=Export-Certificate -Cert $certificate -FilePath $certificatePath
 $run.client_binary=$executable
 $run.client_sha256=(Get-FileHash -LiteralPath $executable).Hash
 $run|Add-Member -Force client_signer_thumbprint $certificate.Thumbprint
 $run|Add-Member -Force signing_certificate @{
  path=$certificatePath;sha256=(Get-FileHash -LiteralPath $certificatePath).Hash
  thumbprint=$certificate.Thumbprint;subject=$certificate.Subject
  expires=$certificate.NotAfter.ToUniversalTime().ToString('o')
 }
 $run.record=Join-Path $Out 'run.json'
}finally{
 if($certificate){
  $certificatePathInStore='Cert:\CurrentUser\My\'+$certificate.Thumbprint
  Remove-Item -LiteralPath $certificatePathInStore -DeleteKey
  if(Test-Path -LiteralPath $certificatePathInStore){throw 'Temporary signing key cleanup was not confirmed'}
  $certificate.Dispose()
 }
}
$run.signing_certificate.private_key_removed=$true
$run|ConvertTo-Json -Depth 30|Set-Content -LiteralPath $run.record
@{record=$run.record;binary=$executable;sha256=$run.client_sha256;signer=$run.client_signer_thumbprint;private_key_removed=$true;trust_installed=$false}
