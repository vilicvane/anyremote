# Shared only by the lab launchers. Production transport configuration is separate.
function Get-LabClientTransportArguments([string]$NetworkRecord) {
 $lab=Get-LabConfiguration
 if($NetworkRecord){
  $network=Get-Content -LiteralPath $NetworkRecord -Raw|ConvertFrom-Json
  $endpoint=[Net.IPEndPoint]::Parse($network.connect)
  $certificate=(Resolve-Path -LiteralPath $network.certificate).Path
  if($certificate.Contains('"')){throw 'Invalid certificate path'}
  $extra=''
  if($network.PSObject.Properties.Name -contains 'congestion'){
   if($network.congestion -notin @('cubic','bbr')){throw 'Invalid QUIC congestion controller'}
   $extra=' --quic-congestion '+$network.congestion
  }
  '--connect '+$endpoint.ToString()+' --server-cert "'+$certificate+'" --token-file "'+$lab.token_file+'"'+$extra
 }else{
  '--vm '+$lab.vm_id+' --service b8f17f92-eba9-4ed8-871f-93601ed34276 --token-file "'+$lab.token_file+'"'
 }
}
