param([string]$Log)
$ErrorActionPreference='Stop'
$exe=Join-Path $PSScriptRoot 'target/debug/anyremote-shell-identity-probe.exe'
if(-not(Test-Path $exe)){throw 'Build experiments/shell-identity first.'}
if(-not$Log){
 $root=Split-Path (Split-Path $PSScriptRoot -Parent) -Parent
 $out=Join-Path $root 'artifacts/taskbar-identity-20261011'
 New-Item -ItemType Directory -Force $out|Out-Null
 $Log=Join-Path $out ('host-'+[guid]::NewGuid().ToString('N')+'.jsonl')
}
$si=[Diagnostics.ProcessStartInfo]::new($exe)
$si.UseShellExecute=$false
$si.CreateNoWindow=$true
$si.ArgumentList.Add('fixture')
$si.ArgumentList.Add([IO.Path]::GetFullPath($Log))
$p=[Diagnostics.Process]::Start($si)
[pscustomobject]@{pid=$p.Id;start_ticks=$p.StartTime.ToUniversalTime().Ticks;log=$Log}
