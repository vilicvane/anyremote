#Requires -Version 7.0
param([Parameter(Mandatory)][string]$Root,[int]$Port=8765)
$ErrorActionPreference='Stop'
if($env:COMPUTERNAME-cne'ANYREMOTE-LAB'){throw 'Dedicated VM only'}
$listener=[Net.Sockets.TcpListener]::new([Net.IPAddress]::Loopback,$Port)
$listener.Start()
try{while($true){
 $client=$listener.AcceptTcpClient()
 try{
  $client.ReceiveTimeout=3000;$client.SendTimeout=3000;$stream=$client.GetStream()
  $reader=[IO.StreamReader]::new($stream,[Text.Encoding]::ASCII,$false,1024,$true)
  $line=$reader.ReadLine();$size=$line.Length
  while($header=$reader.ReadLine()){$size+=$header.Length;if($size-gt8192){throw 'Header too large'}}
  if($line-cmatch '^GET /(passkey|microphone|acceptance|audio)(?:\?[^ ]*)? HTTP/1\.[01]$'){
   $body=[IO.File]::ReadAllBytes((Join-Path $Root ($Matches[1]+'-fixture.html')));$code='200 OK';$type='text/html; charset=utf-8'
  }else{$body=[Text.Encoding]::UTF8.GetBytes('Not found');$code='404 Not Found';$type='text/plain'}
  $response=[Text.Encoding]::ASCII.GetBytes("HTTP/1.1 $code`r`nContent-Type: $type`r`nContent-Length: $($body.Length)`r`nCache-Control: no-store`r`nConnection: close`r`n`r`n")
  $stream.Write($response);$stream.Write($body)
 }catch{Write-Warning $_}finally{$client.Dispose()}
}}finally{$listener.Stop()}
