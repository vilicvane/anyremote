# In-process owner for the test-only UDP proxy. It never changes firewall rules
# or host interfaces; stopping it closes only its own loopback/network sockets.
function Start-LabNetworkImpairment {
 param([Parameter(Mandatory)][string]$NetworkRecord,[Parameter(Mandatory)][string]$Out,
 [int]$DelayMs=0,[int]$JitterMs=0,[int]$LossPermyriad=0,[int]$BandwidthKbps=0,
 [switch]$Reorder,
 [string]$Binary=(Join-Path (Split-Path $PSScriptRoot) 'target/quic-demo/release/examples/quic_network_proxy.exe'))
 $ErrorActionPreference='Stop'
 $network=Get-Content -LiteralPath $NetworkRecord -Raw|ConvertFrom-Json
 $Out=[IO.Path]::GetFullPath($Out)
 if(Test-Path $Out){throw 'Fresh proxy output directory required'}
 $parent=Split-Path $Out
 $null=New-Item -ItemType Directory -Path $parent -Force
 $watch=[IO.FileSystemWatcher]::new($parent);$watch.IncludeSubdirectories=$true;$watch.EnableRaisingEvents=$true
 $p=[Diagnostics.Process]::new();$p.StartInfo.FileName=(Resolve-Path $Binary).Path
 $p.StartInfo.UseShellExecute=$false;$p.StartInfo.CreateNoWindow=$true;$p.StartInfo.RedirectStandardInput=$true
 $p.StartInfo.RedirectStandardError=$true
 $started=$false
 foreach($a in @('--target',$network.connect,'--out',$Out,'--delay-ms',$DelayMs,'--jitter-ms',$JitterMs,'--loss-permyriad',$LossPermyriad,'--bandwidth-kbps',$BandwidthKbps,'--seconds',900,'--stop-on-stdin')){$p.StartInfo.ArgumentList.Add([string]$a)}
 if($Reorder){$p.StartInfo.ArgumentList.Add('--reorder')}
 try {
  $started=$p.Start();$deadline=[DateTime]::UtcNow.AddSeconds(10)
  while(-not(Test-Path "$Out/ready.json")){
   if($p.HasExited){throw ('Network proxy exited: '+$p.StandardError.ReadToEnd())}
   $left=[int]($deadline-[DateTime]::UtcNow).TotalMilliseconds
   if($left-le0){throw 'Network proxy readiness deadline'}
   $null=$watch.WaitForChanged([IO.WatcherChangeTypes]::All,$left)
  }
  $ready=Get-Content "$Out/ready.json" -Raw|ConvertFrom-Json
  if($ready.pid -ne $p.Id){throw 'Proxy process identity mismatch'}
  $record=Join-Path $Out 'client-network.json'
  $clientRecord=@{connect=$ready.connect;certificate=$network.certificate;test_proxy=$true}
  if($network.PSObject.Properties.Name -contains 'congestion'){$clientRecord.congestion=$network.congestion}
  $clientRecord|ConvertTo-Json|Set-Content $record
  [pscustomobject]@{process=$p;record=$record;out=$Out;settings=$ready.settings}
 }catch{
  if($started){
   $p.StandardInput.Close()
   if(-not $p.WaitForExit(10000)){throw 'Proxy startup failed and process did not stop'}
  }
  $p.Dispose();throw
 }finally{$watch.Dispose()}
}
function Stop-LabNetworkImpairment($Proxy) {
 $Proxy.process.StandardInput.Close()
 if(-not $Proxy.process.WaitForExit(10000)){throw 'Network proxy did not stop'}
 try {
  if($Proxy.process.ExitCode -ne 0){throw ('Network proxy failed: '+$Proxy.process.StandardError.ReadToEnd())}
  Get-Content (Join-Path $Proxy.out 'result.json') -Raw|ConvertFrom-Json
 }finally{$Proxy.process.Dispose()}
}
