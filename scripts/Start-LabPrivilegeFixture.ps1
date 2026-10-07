#Requires -Version 7.0
param([string]$Binary=(Join-Path (Split-Path $PSScriptRoot -Parent) 'target/quic-demo/release/anyremote-privilege-fixture.exe'),[switch]$MediumChild)
$ErrorActionPreference='Stop'
$repo=Split-Path $PSScriptRoot -Parent
$id=[Guid]::NewGuid().ToString('N');$leaf="privilege-fixture-$id.exe"
$hash=(Get-FileHash $Binary).Hash
Copy-Item $Binary (Join-Path $repo "artifacts/lab-vm/exchange/files/$leaf")
$null=& "$PSScriptRoot/Invoke-LabVmRequest.ps1" -Action copyToGuest -Arguments @{hostFile=$leaf;guestPath="C:\AnyRemoteLab\scripts\$leaf"}
$script=@'
$exe='C:\AnyRemoteLab\scripts\__LEAF__'
if((Get-FileHash $exe).Hash -cne '__HASH__'){throw 'Fixture hash mismatch'}
$dir=Join-Path $env:LOCALAPPDATA 'AnyRemotePrivilege-__ID__';$null=New-Item -ItemType Directory $dir -Force
$state=Join-Path $dir '__ROLE__.json'
$watch=[IO.FileSystemWatcher]::new($dir);$watch.EnableRaisingEvents=$true
try{
 $p=Start-Process $exe -ArgumentList ('--event Local\AnyRemote.Privilege.__ID__ --state-file "'+$state+'" __ROOT__') -WindowStyle Hidden -PassThru
 $deadline=[DateTime]::UtcNow.AddSeconds(15)
 while(-not(Test-Path $state)){
  $left=[int]($deadline-[DateTime]::UtcNow).TotalMilliseconds;if($left-le0){throw 'Fixture startup deadline'}
  $null=$watch.WaitForChanged([IO.WatcherChangeTypes]::All,$left)
 }
 @{pid=$p.Id;exe=$exe;state_file=$state;state=(Get-Content $state -Raw|ConvertFrom-Json)}
}finally{$watch.Dispose()}
'@
$script=$script.Replace('__LEAF__',$leaf).Replace('__HASH__',$hash).Replace('__ID__',$id)
$root=& "$PSScriptRoot/Invoke-LabInteractiveTask.ps1" -Script $script.Replace('__ROLE__','parent').Replace('__ROOT__','')
$childArgs='--root '+$root.state.hwnd
if($MediumChild){$childArgs+=' --medium-child'}
$child=& "$PSScriptRoot/Invoke-LabInteractiveTask.ps1" -Elevated:(-not $MediumChild) -Script $script.Replace('__ROLE__','administrator').Replace('__ROOT__',$childArgs)
$window=& "$PSScriptRoot/Invoke-LabInteractiveTask.ps1" -Script ('. C:\AnyRemoteLab\scripts\thirdparty-window-diagnostics-v2.ps1;[LabWindows]::Read('+ $root.state.hwnd +')')
$out=Join-Path $repo "artifacts/privilege-fixture-$id.json"
$record=@{pid=$root.pid;exe=$root.exe;window=$window;root=$root;child=$child;lab_config=$env:ANYREMOTE_LAB_CONFIG;record=$out}
$record|ConvertTo-Json -Depth 12|Set-Content $out
$record
