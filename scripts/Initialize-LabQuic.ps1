#Requires -Version 7.0
[CmdletBinding()]
param(
 [Parameter(Mandatory)][string]$Out,
 [string]$BinaryDirectory=(Join-Path (Split-Path $PSScriptRoot) 'target/quic-demo/release'),
 [ValidateRange(1024,65535)][int]$Port=47990
)
# Generate the server key inside the VM. Only its public certificate is copied.
$ErrorActionPreference='Stop'
. "$PSScriptRoot/LabEnvironment.ps1"
$lab=Get-LabConfiguration
if($lab.backend -ne 'appsandbox'){throw 'Select the dedicated App Sandbox VM'}
if(Test-Path -LiteralPath $Out){throw 'Fresh network record directory required'}
$Out=(New-Item -ItemType Directory -Path $Out).FullName
$id=[Guid]::NewGuid().ToString('N')
$leaf="quic-identity-$id.exe"
$source=Join-Path $BinaryDirectory 'examples/quic_identity.exe'
$hash=(Get-FileHash -LiteralPath $source).Hash
$repo=Split-Path $PSScriptRoot
Copy-Item -LiteralPath $source -Destination (Join-Path $repo "artifacts/lab-vm/exchange/files/$leaf")
$null=& "$PSScriptRoot/Invoke-LabVmRequest.ps1" -Action copyToGuest -Arguments @{hostFile=$leaf;guestPath="C:\AnyRemoteLab\scripts\$leaf"}
$script=@'
$ErrorActionPreference='Stop'
if($env:COMPUTERNAME -cne 'ANYREMOTE-LAB'){throw 'Dedicated VM only'}
$exe='C:\AnyRemoteLab\scripts\__LEAF__'
if((Get-FileHash $exe).Hash -cne '__HASH__'){throw 'Identity generator hash differs'}
$root='C:\ProgramData\AnyRemoteLabQuic'
if(-not(Test-Path $root)){$null=New-Item -ItemType Directory $root}
if((Get-Item $root).Attributes -band [IO.FileAttributes]::ReparsePoint){throw 'Identity root cannot be a reparse point'}
$acl=[Security.AccessControl.DirectorySecurity]::new();$acl.SetAccessRuleProtection($true,$false)
$user=(Get-LocalUser AnyRemoteLab).SID.Value
foreach($sid in @('S-1-5-18','S-1-5-32-544',$user)){
 $rights=if($sid -eq $user){'ReadAndExecute'}else{'FullControl'}
 $acl.AddAccessRule([Security.AccessControl.FileSystemAccessRule]::new([Security.Principal.SecurityIdentifier]::new($sid),$rights,'ContainerInherit,ObjectInherit','None','Allow'))
}
Set-Acl -LiteralPath $root -AclObject $acl
$dir=Join-Path $root '__ID__'
$null=& $exe $dir
if($LASTEXITCODE){throw 'Identity generation failed'}
$publicCopy='C:\AnyRemoteLab\scripts\quic-certificate-__ID__.der'
Copy-Item -LiteralPath (Join-Path $dir 'certificate.der') -Destination $publicCopy
$address=Get-NetIPAddress -AddressFamily IPv4 | Where-Object {$_.IPAddress -notlike '127.*' -and $_.IPAddress -notlike '169.254.*'} | Select-Object -First 1
@{address=$address.IPAddress;certificate=(Join-Path $dir 'certificate.der');key=(Join-Path $dir 'private-key.der');public_copy=$publicCopy}|ConvertTo-Json -Compress
'@
$reply=& "$PSScriptRoot/Invoke-LabVmRequest.ps1" -Action guestInvoke -Arguments @{script=$script.Replace('__LEAF__',$leaf).Replace('__HASH__',$hash).Replace('__ID__',$id)}
$identity=$reply.output|ConvertFrom-Json
$certLeaf="quic-certificate-$id.der"
$null=& "$PSScriptRoot/Invoke-LabVmRequest.ps1" -Action copyFromGuest -Arguments @{guestPath=$identity.public_copy;hostFile=$certLeaf}
$certificate=Join-Path $Out 'certificate.der'
Copy-Item -LiteralPath (Join-Path $repo "artifacts/lab-vm/exchange/files/$certLeaf") -Destination $certificate
$hostAddress=Find-NetRoute -RemoteIPAddress $identity.address | Where-Object IPAddress | Select-Object -First 1 -ExpandProperty IPAddress
$null=[Net.IPAddress]::Parse($identity.address)
$null=[Net.IPAddress]::Parse($hostAddress)
$rule="AnyRemote-QUIC-Lab-$id"
$script="New-NetFirewallRule -Name '$rule' -DisplayName '$rule' -Direction Inbound -Action Allow -Protocol UDP -LocalPort $Port -RemoteAddress '$hostAddress' -Profile Any | Out-Null"
$null=& "$PSScriptRoot/Invoke-LabVmRequest.ps1" -Action guestInvoke -Arguments @{script=$script}
$record=Join-Path $Out 'network.json'
$network=@{kind='quic';connect=($identity.address+':'+$Port);listen=('0.0.0.0:'+$Port);certificate=$certificate;guest_certificate=$identity.certificate;guest_key=$identity.key;firewall_rule=$rule;allowed_client=$hostAddress;lab_config=$env:ANYREMOTE_LAB_CONFIG}
$network|ConvertTo-Json|Set-Content -LiteralPath $record
@{record=$record;connect=$network.connect;certificate=$certificate;allowed_client=$hostAddress}
