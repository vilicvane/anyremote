#Requires -Version 7.0
[CmdletBinding()]
param([Parameter(Mandatory)][string]$NetworkRecord)
# Stop the associated demo first. Remove only this record's VM firewall rule
# and private identity; keep public certificates and test evidence on the host.
$ErrorActionPreference='Stop'
. "$PSScriptRoot/LabEnvironment.ps1"
$network=Get-Content -LiteralPath $NetworkRecord -Raw|ConvertFrom-Json
Use-LabRecord $network
if((Get-LabConfiguration).backend -ne 'appsandbox'){throw 'Dedicated App Sandbox VM required'}
if($network.firewall_rule -cnotmatch '^AnyRemote-QUIC-Lab-([0-9a-f]{32})$'){throw 'Invalid QUIC lab rule'}
$id=$Matches[1]
$expected="C:\ProgramData\AnyRemoteLabQuic\$id"
if($network.guest_key -cne "$expected\private-key.der" -or $network.guest_certificate -cne "$expected\certificate.der"){throw 'Private identity path differs from this record'}
$script=@'
$ErrorActionPreference='Stop'
if($env:COMPUTERNAME -cne 'ANYREMOTE-LAB'){throw 'Dedicated VM only'}
$dir='C:\ProgramData\AnyRemoteLabQuic\__ID__'
$root=Get-Item -LiteralPath (Split-Path $dir)
if($root.Attributes -band [IO.FileAttributes]::ReparsePoint){throw 'Identity root is a reparse point'}
if(Test-Path -LiteralPath $dir){
 $item=Get-Item -LiteralPath $dir
 if($item.Attributes -band [IO.FileAttributes]::ReparsePoint){throw 'Identity is a reparse point'}
 foreach($file in @('private-key.der','certificate.der')){Remove-Item -LiteralPath (Join-Path $dir $file) -ErrorAction SilentlyContinue}
 # Non-recursive: an unexpected file must stop cleanup.
 [IO.Directory]::Delete($dir,$false)
}
Get-NetFirewallRule -Name 'AnyRemote-QUIC-Lab-__ID__' -ErrorAction SilentlyContinue | Remove-NetFirewallRule
foreach($leaf in @('quic-certificate-__ID__.der','quic-identity-__ID__.exe')){
 Remove-Item -LiteralPath (Join-Path 'C:\AnyRemoteLab\scripts' $leaf) -ErrorAction SilentlyContinue
}
@{removed=$true}|ConvertTo-Json -Compress
'@
$reply=& "$PSScriptRoot/Invoke-LabVmRequest.ps1" -Action guestInvoke -Arguments @{script=$script.Replace('__ID__',$id)}
$reply.output|ConvertFrom-Json
