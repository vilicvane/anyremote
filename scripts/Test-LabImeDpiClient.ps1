#Requires -Version 7.0
[CmdletBinding()]
param([string]$NetworkRecord,
    [Parameter(Mandatory)][string]$ApplicationRecord,
    [Parameter(Mandatory)][string]$Out,
    [string]$Binary=(Join-Path (Split-Path $PSScriptRoot) 'target/release/anyremote-app-client.exe')
)
# Requires scripts/ime/dpi-fixture.html in the selected APP. Runs on a hidden
# host desktop, through the real client transaction and guest TSF paths.
$ErrorActionPreference='Stop'
. "$PSScriptRoot/LabEnvironment.ps1"
. "$PSScriptRoot/LabNetworkArguments.ps1"
. "$PSScriptRoot/LabIsolatedClient.ps1"
$app=Get-Content -LiteralPath $ApplicationRecord -Raw|ConvertFrom-Json
if($app.PSObject.Properties.Name -contains 'lab_config'){Use-LabRecord $app}
$lab=Get-LabConfiguration
$repo=Split-Path $PSScriptRoot
if(Test-Path -LiteralPath $Out){throw 'Fresh evidence directory required'}
$Out=(New-Item -ItemType Directory $Out).FullName
$args=(Get-LabClientTransportArguments $NetworkRecord)+' --out "'+$Out+'" --enable-diagnostic-commit'
$viewer=[IsolatedViewer]::new((Resolve-Path $Binary),$args,$repo)
$h=0
function State {
    $f=[IO.File]::Open("$Out/client-status.json",'Open','Read',([IO.FileShare]::ReadWrite -bor [IO.FileShare]::Delete))
    $r=[IO.StreamReader]::new($f)
    try{$r.ReadToEnd()|ConvertFrom-Json}finally{$r.Dispose()}
}
try {
    $watch=[IO.FileSystemWatcher]::new($Out);$watch.EnableRaisingEvents=$true
    $deadline=[DateTime]::UtcNow.AddSeconds(30)
    try {
        while($true){
            if(Test-Path "$Out/client-status.json"){
                $s=State
                if(-not $s.running){throw "Client stopped: $($s.message)"}
                if($s.connected -and $s.viewport_ready -and $s.video.frame.codec -eq 'h264'){break}
            }
            $left=[int]($deadline-[DateTime]::UtcNow).TotalMilliseconds
            if($left -le 0){throw 'IME client readiness deadline'}
            $null=$watch.WaitForChanged([IO.WatcherChangeTypes]::All,$left)
        }
    }finally{$watch.Dispose()}
    $h=[IsolatedViewer]::Find($viewer.Name,$viewer.Pid)
    if(-not $h){throw 'Hidden client window missing'}
    $null=[IsolatedViewer]::ClickOn($viewer.Name,$h,300,[int](200*$s.geometry.actual_dpi/96))
    @{desktop=$viewer.Name;pid=$viewer.Pid;hwnd=$h;out=$Out}|ConvertTo-Json|Set-Content "$Out/launch.json"
    & "$PSScriptRoot/ime/Test-CombinedDpi.ps1" -ClientLaunch "$Out/launch.json" -ApplicationRecord $ApplicationRecord -Out "$Out/results.json"
    $s=State
    if($s.video.frame.codec -ne 'h264' -or $s.video.fallback){throw 'IME test lost H.264'}
    $s.video|ConvertTo-Json -Depth 5|Set-Content "$Out/video-result.json"
}finally{
    if(-not $h){$h=[IsolatedViewer]::Find($viewer.Name,$viewer.Pid)}
    if($h){$null=[IsolatedViewer]::SendOn($viewer.Name,$h,0x10,0,0)}
    $p=Get-Process -Id $viewer.Pid -ErrorAction SilentlyContinue
    if($p -and -not $p.WaitForExit(10000)){throw 'IME client did not stop'}
    $viewer.Dispose()
}
