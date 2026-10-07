# One client process. The caller owns session lifetime and restoration.
function Start-LabVisibleClient {
 param([Parameter(Mandatory)]$Run,[Parameter(Mandatory)][string]$Out,
       [switch]$Frameless,[switch]$Exchange,[switch]$NoPasskey,[int]$MaxFps=60)
 $lab=Get-LabConfiguration
 $exe=$Run.client_binary
 if(-not $exe -or (Get-FileHash -LiteralPath $exe).Hash -cne $Run.client_sha256){throw 'Client binary differs from the prepared demo'}
 if($Run.PSObject.Properties.Name -contains 'client_signer_thumbprint'){
  $signature=Get-AuthenticodeSignature -LiteralPath $exe
  if($signature.Status -ne 'Valid' -or $signature.SignerCertificate.Thumbprint -cne $Run.client_signer_thumbprint){throw 'Signed client trust is unavailable in this process. Use Show-LabSignedClient.ps1 from your own PowerShell.'}
 }
 if(Test-Path -LiteralPath $Out){throw 'Client output already exists; prepare a fresh run'}
 $clientArgs=@('--vm',$lab.vm_id,'--service','b8f17f92-eba9-4ed8-871f-93601ed34276','--token-file',$lab.token_file,'--out',$Out,'--window-title',('AnyRemote - '+$Run.title))
 if($Run.network_record){
  $network=Get-Content -LiteralPath $Run.network_record -Raw|ConvertFrom-Json
  $clientArgs=@('--connect',$network.connect,'--server-cert',$network.certificate,'--token-file',$lab.token_file,'--out',$Out,'--window-title',('AnyRemote - '+$Run.title))
  if($network.PSObject.Properties.Name -contains 'congestion'){
   if($network.congestion -notin @('cubic','bbr')){throw 'Invalid QUIC congestion controller'}
   $clientArgs+=@('--quic-congestion',$network.congestion)
  }
 }
 if($Run.content_scale_percent){$clientArgs+=@('--content-scale-percent',[string]$Run.content_scale_percent)}
 if($Frameless){$clientArgs+='--frameless'}
 if($Exchange){$clientArgs+='--exchange'}
 if($NoPasskey){$clientArgs+='--no-passkey'}
 $clientArgs+=@('--max-fps',[string]$MaxFps)
 . "$PSScriptRoot/LabClientLauncher.ps1"
 $process=Get-Process -Id ([LabClientLauncher]::Start($exe,$clientArgs,(Split-Path $PSScriptRoot)))
 @{client_pid=$process.Id;client_start_ticks=$process.StartTime.ToUniversalTime().Ticks;client_binary=$exe;out=$Out;title=$Run.title;max_fps=$MaxFps}
}
