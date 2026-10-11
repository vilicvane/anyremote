#Requires -Version 7.0
param(
    [ValidateSet('Tabs','JumpList','Tray','Identity')]
    [string[]]$Feature=@('Tabs','JumpList','Tray')
)
$ErrorActionPreference='Stop'
$root=Split-Path $PSScriptRoot -Parent
$out=Join-Path $root 'artifacts/taskbar-shell-20261011'
New-Item -ItemType Directory -Path $out -Force|Out-Null
$launches=@()
foreach($item in $Feature){
    $script=switch($item){
        Tabs {'taskbar-tabs/Show-Mirror.ps1'}
        JumpList {'jumplist/Show-Mirror.ps1'}
        Tray {'tray/Show-Mirror.ps1'}
        Identity {'shell-identity/Show-Fixture.ps1'}
    }
    $name=$item.ToLowerInvariant()+'-'+[guid]::NewGuid().ToString('N')
    $info=[Diagnostics.ProcessStartInfo]::new((Get-Process -Id $PID).Path)
    $info.UseShellExecute=$false
    $info.CreateNoWindow=$true
    $info.WorkingDirectory=$root
    foreach($argument in @('-NoProfile','-STA','-File',(Join-Path $PSScriptRoot $script))){
        $info.ArgumentList.Add($argument)
    }
    # Redirect to files through a small wrapper so launch failures remain inspectable.
    $wrapper=Join-Path $out ($name+'.ps1')
    $target=(Join-Path $PSScriptRoot $script).Replace("'","''")
    $log=(Join-Path $out ($name+'.log')).Replace("'","''")
    $parameters=switch($item){
        JumpList {" -Record 'artifacts/taskbar-jumplist-20261011/mirror.json'"}
        Tray {" -Record 'artifacts/taskbar-tray-20261011/mirror.json'"}
        default {''}
    }
    [IO.File]::WriteAllText($wrapper,"`$ErrorActionPreference='Stop'`nSet-Location '$($root.Replace("'","''"))'`n& '$target'$parameters *> '$log'`n")
    $info.ArgumentList[$info.ArgumentList.Count-1]=$wrapper
    $process=[Diagnostics.Process]::Start($info)
    $launches+=@{feature=$item;pid=$process.Id;start_ticks=$process.StartTime.ToUniversalTime().Ticks;log=$log}
}
$launches|ConvertTo-Json -Depth 5|Set-Content (Join-Path $out 'launches.json')
$launches|ForEach-Object{[pscustomobject]$_}
