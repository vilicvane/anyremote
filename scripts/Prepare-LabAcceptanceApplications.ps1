#Requires -Version 7.0
param([Parameter(Mandatory)][string]$Out)
$ErrorActionPreference='Stop'
. "$PSScriptRoot/LabEnvironment.ps1"
if(Test-Path $Out){throw 'Fresh output required'}
$Out=(New-Item -ItemType Directory $Out).FullName
$repo=Split-Path $PSScriptRoot
$id=[guid]::NewGuid().ToString('N')
$null=& "$PSScriptRoot/Invoke-LabVmRequest.ps1" -Action guestInvoke -Arguments @{script="New-Item -ItemType Directory -Path 'C:\AnyRemoteLab\acceptance-$id'|Out-Null"}
$files=@('acceptance-fixture.html','microphone-fixture.html','passkey-fixture.html','audio-fixture.html')
$uploads=@()
foreach($file in $files){$uploads+=@(@{source=(Join-Path $repo "examples/$file");name=$file})}
$uploads+=@(@{source=(Join-Path $PSScriptRoot 'Serve-LabPasskeyFixture.ps1');name='serve.ps1'})
foreach($file in $uploads){
 $leaf="$id-$($file.name)"
 Copy-Item $file.source (Join-Path $repo "artifacts/lab-vm/exchange/files/$leaf")
 $null=& "$PSScriptRoot/Invoke-LabVmRequest.ps1" -Action copyToGuest -Arguments @{hostFile=$leaf;guestPath="C:\AnyRemoteLab\acceptance-$id\$($file.name)"}
}
$g=@'
$root='C:\AnyRemoteLab\acceptance-__ID__'
if(Get-NetTCPConnection -LocalPort 8765 -State Listen -ErrorAction SilentlyContinue){throw 'Acceptance site port already in use; inspect its recorded owner'}
$exe='C:\AnyRemoteLab\pwsh\pwsh.exe'
$p=Start-Process $exe -ArgumentList @('-NoProfile','-WindowStyle','Hidden','-File',($root+'\serve.ps1'),'-Root',$root) -WindowStyle Hidden -PassThru -RedirectStandardError (Join-Path $env:LOCALAPPDATA 'acceptance-__ID__.stderr.log')
@{pid=$p.Id;exe=$exe;root=$root;port=8765;start_ticks=$p.StartTime.ToUniversalTime().Ticks}
'@
$site=& "$PSScriptRoot/Invoke-LabInteractiveTask.ps1" -Script $g.Replace('__ID__',$id)
$site|ConvertTo-Json|Set-Content "$Out/site.json"
$browser=& "$PSScriptRoot/New-LabBrowserApplication.ps1" -Uri 'http://localhost:8765/acceptance' -TitlePart 'Browser and input'
$browser|ConvertTo-Json -Depth 8|Set-Content "$Out/browser.json"
@{browser=$browser;site=$site;out=$Out}
