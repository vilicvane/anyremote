#Requires -Version 7.0
[CmdletBinding()]
param(
 [Parameter(Mandatory)][string]$OutDirectory,
 [string]$FirstState='C:\AnyRemoteLab\session-demo-v11\fixture.json',
 [string]$SecondState='C:\AnyRemoteLab\artifacts\multi-dpi-second.json'
)
# Run inside the dedicated VM's interactive remote session. APPs must already
# exist. This probe owns the display topology for its duration; no client host
# may concurrently negotiate display scale. Restore single-display DPI in finally.
$ErrorActionPreference='Stop'
if($env:COMPUTERNAME -cne 'ANYREMOTE-LAB'){throw 'Dedicated VM only'}
if(Test-Path $OutDirectory){throw 'Choose a fresh output directory'}
$null=New-Item -ItemType Directory $OutDirectory
$paths=@($FirstState,$SecondState)
$initial=@($paths|ForEach-Object {Get-Content -LiteralPath $_ -Raw|ConvertFrom-Json})
foreach($app in $initial){
 if((Get-Process -Id $app.pid).ProcessName -ne 'anyremote-text-fixture'){throw 'Expected dedicated native fixture'}
}
$cases=@(
 @{name='100-150';dpis=@(96,144);order=@(0,1)},
 @{name='150-200';dpis=@(144,192);order=@(0,1);independent=$true},
 @{name='200-100';dpis=@(192,96);order=@(0,1)},
 @{name='cross-monitors';dpis=@(192,96);order=@(1,0)},
 @{name='four-displays';dpis=@(96,120,144,192);order=@()},
 @{name='remove-extra-displays';dpis=@(96,144);order=@(0,1)}
)
$reports=@();$failure=$null;$cleanup=$null
try {
 foreach($case in $cases){
  $out=Join-Path $OutDirectory ($case.name+'.json')
  $args=@('--dpis',($case.dpis -join ','),'--out',$out,'--verify-legacy-rejection')
  if($case.independent){$args+='--update-existing'}
  if($case.order.Count){
   $apps=@($case.order|ForEach-Object {$initial[$_]})
   $args+=@('--hwnds',(($apps|ForEach-Object main_hwnd)-join ','),'--pids',(($apps|ForEach-Object pid)-join ','))
  }
  $p=Start-Process C:\AnyRemoteLab\scripts\remote_display_topology.exe -ArgumentList $args -WindowStyle Hidden -PassThru
  if(-not$p.WaitForExit(20000)){throw 'Topology probe exceeded deadline'}
  $result=Get-Content $out -Raw|ConvertFrom-Json
  if(-not$result.ok){throw $result.error}
  $states=@()
  foreach($slot in 0..($case.order.Count-1)){
   if(-not$case.order.Count){break}
   $index=$case.order[$slot];$path=$paths[$index];$dpi=$case.dpis[$slot]
   $watch=[IO.FileSystemWatcher]::new((Split-Path $path),(Split-Path $path -Leaf));$watch.EnableRaisingEvents=$true
   $deadline=[DateTime]::UtcNow.AddSeconds(5)
   try {
    while($true){
     $state=Get-Content -LiteralPath $path -Raw|ConvertFrom-Json
     if($state.dpi -eq $dpi -and $state.layout_dpi -eq $dpi){break}
     $left=[int]($deadline-[DateTime]::UtcNow).TotalMilliseconds
     if($left -le 0){throw 'APP did not publish native DPI change'}
     $null=$watch.WaitForChanged([IO.WatcherChangeTypes]::All,$left)
    }
   }finally{$watch.Dispose()}
   $expectedFont=-[int][Math]::Floor((19*$dpi+48)/96)
   if($state.font.logical.height -ne $expectedFont -or $state.dpi_error){throw 'APP font was not rebuilt for its native DPI'}
   if($state.pid -ne $initial[$index].pid -or $state.main_hwnd -ne $initial[$index].main_hwnd -or $state.text -cne $initial[$index].text){throw 'APP identity or text changed'}
   $states+=@($state)
  }
  $reports+=@(@{name=$case.name;topology=$result.result;apps=$states;passed=$true})
 }
}catch{$failure=$_.ToString()}finally{
 $out=Join-Path $OutDirectory 'restore.json'
 $p=Start-Process C:\AnyRemoteLab\scripts\remote_display_topology.exe -ArgumentList "--dpis 96 --out $out" -WindowStyle Hidden -PassThru
 if($p.WaitForExit(20000)-and(Test-Path $out)){$cleanup=Get-Content $out -Raw|ConvertFrom-Json}
}
$report=@{cases=$reports;failure=$failure;topology_restored=$cleanup.ok;cleanup=$cleanup;passed=($null-eq$failure-and$cleanup.ok)}
$report|ConvertTo-Json -Depth 25|Set-Content (Join-Path $OutDirectory 'results.json')
$report
