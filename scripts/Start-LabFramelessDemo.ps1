#Requires -Version 7.0
[CmdletBinding()]
param(
    [string]$BuildDirectory = (Join-Path (Split-Path $PSScriptRoot -Parent) 'target\checkpoint-v12\debug'),
    [switch]$PrepareOnly
)
Set-StrictMode -Version Latest
$ErrorActionPreference='Stop'
$repo=Split-Path $PSScriptRoot -Parent
$request=Join-Path $PSScriptRoot 'Invoke-LabVmRequest.ps1'
if(Get-Process anyremote-app-client -ErrorAction SilentlyContinue){throw 'Close the existing lab client first'}
$id=[Guid]::NewGuid().ToString('N')
$out=Join-Path $repo "artifacts\frameless-client\$id"
$null=New-Item -ItemType Directory -Path $out
$files=@()
foreach($name in @('anyremote-text-fixture.exe','anyremote-app-host.exe')){
    $source=Join-Path $BuildDirectory $name
    $leaf="$id-$name"
    $hash=(Get-FileHash -LiteralPath $source).Hash
    Copy-Item -LiteralPath $source -Destination (Join-Path $repo "artifacts\lab-vm\exchange\files\$leaf")
    $null=& $request -Action copyToGuest -Arguments @{hostFile=$leaf;guestPath="C:\AnyRemoteLab\scripts\$leaf"}
    $files+=@{name=$name;leaf=$leaf;hash=$hash}
}
$script=@'
$ErrorActionPreference='Stop'
if($env:COMPUTERNAME -cne 'ANYREMOTE-LAB'){throw 'Dedicated VM only'}
$sid='S-1-5-21-2021229005-4121690276-505559181-1000'
$user=Get-LocalUser AnyRemoteLab
if($user.SID.Value -ne $sid){throw 'Unexpected lab identity'}
$files=ConvertFrom-Json '__FILES__'
foreach($file in $files){if((Get-FileHash ('C:\AnyRemoteLab\scripts\'+$file.leaf)).Hash -cne $file.hash){throw 'Binary hash mismatch'}}
$old=@(Get-CimInstance Win32_Process -Filter "Name='anyremote-app-host.exe'")
foreach($p in $old){
    if($p.SessionId -ne 2 -or $p.ExecutablePath -notlike 'C:\AnyRemoteLab\*\anyremote-app-host.exe' -or $p.CommandLine -notmatch 'b8f17f92-eba9-4ed8-871f-93601ed34276'){throw 'Unrecognized APP host'}
}
$deploy='C:\AnyRemoteLab\frameless-__ID__'
$acl=[Security.AccessControl.DirectorySecurity]::new()
$acl.SetOwner([Security.Principal.SecurityIdentifier]::new('S-1-5-32-544'))
$acl.SetAccessRuleProtection($true,$false)
foreach($entry in @(@('S-1-5-18','FullControl'),@('S-1-5-32-544','FullControl'),@($sid,'ReadAndExecute'))){
    $acl.AddAccessRule([Security.AccessControl.FileSystemAccessRule]::new([Security.Principal.SecurityIdentifier]::new($entry[0]),[Security.AccessControl.FileSystemRights]$entry[1],[Security.AccessControl.InheritanceFlags]'ContainerInherit, ObjectInherit',[Security.AccessControl.PropagationFlags]::None,[Security.AccessControl.AccessControlType]::Allow))
}
if(Test-Path -LiteralPath $deploy){throw 'Deployment already exists'}
$null=New-Item -ItemType Directory -Path $deploy
Set-Acl -LiteralPath $deploy -AclObject $acl
foreach($file in $files){Copy-Item ('C:\AnyRemoteLab\scripts\'+$file.leaf) (Join-Path $deploy $file.name)}
$output=Join-Path $env:TEMP 'frameless-__ID__'
$null=New-Item -ItemType Directory -Path $output
$fixtureFile=Join-Path $output 'fixture.json'
$hostOut=Join-Path $output 'host'
$null=New-Item -ItemType Directory -Path $hostOut
$scheduler=New-Object -ComObject Schedule.Service
$scheduler.Connect()
$folder=$scheduler.GetFolder('\AnyRemoteLab')
function Start-DemoTask([string]$name,[string]$exe,[string]$arguments,[string]$readyFile,[string]$eventName){
    $watcher=[IO.FileSystemWatcher]::new((Split-Path $readyFile),(Split-Path $readyFile -Leaf))
    $eventId=$name+'-ready'
    $null=Register-ObjectEvent $watcher -EventName $eventName -SourceIdentifier $eventId
    $watcher.EnableRaisingEvents=$true
    try{
        $d=$scheduler.NewTask(0)
        $d.Principal.UserId=$sid;$d.Principal.LogonType=3;$d.Principal.RunLevel=0
        $d.Settings.ExecutionTimeLimit='PT2H'
        $d.Settings.DisallowStartIfOnBatteries=$false;$d.Settings.StopIfGoingOnBatteries=$false
        $a=$d.Actions.Create(0);$a.Path=$exe;$a.Arguments=$arguments;$a.WorkingDirectory=$deploy
        $task=$folder.RegisterTaskDefinition($name,$d,0x12,$sid,$null,3)
        $null=$task.Run($null)
        if(-not(Test-Path -LiteralPath $readyFile)){$null=Wait-Event -SourceIdentifier $eventId -Timeout 15}
        if(-not(Test-Path -LiteralPath $readyFile)){throw "Task readiness deadline: $name"}
    }finally{
        Unregister-Event -SourceIdentifier $eventId
        Remove-Event -SourceIdentifier $eventId -ErrorAction SilentlyContinue
        $watcher.Dispose()
    }
}
$fixtureTask='FramelessFixture-__ID__'
Start-DemoTask $fixtureTask (Join-Path $deploy 'anyremote-text-fixture.exe') ('--frameless-drag-demo --state-file "'+$fixtureFile+'" --activate') $fixtureFile 'Renamed'
$fixture=Get-Content -LiteralPath $fixtureFile -Raw|ConvertFrom-Json
if(-not $fixture.running -or (Get-Process -Id $fixture.pid).SessionId -ne 2){throw 'Fixture did not start in APP session'}
foreach($p in $old){Stop-Process -Id $p.ProcessId -Force}
$hostTask='FramelessHost-__ID__'
$args='--hwnd '+$fixture.main_hwnd+' --pid '+$fixture.pid+' --service b8f17f92-eba9-4ed8-871f-93601ed34276 --token-file C:\AnyRemoteLab\app-demo-b8f17f92\session-token.txt --out "'+$hostOut+'" --seconds 7200 --sync-remote-display'
Start-DemoTask $hostTask (Join-Path $deploy 'anyremote-app-host.exe') $args (Join-Path $hostOut 'ready.json') 'Created'
@{deployment=$deploy;fixture_file=$fixtureFile;fixture=$fixture;host_out=$hostOut;fixture_task=$fixtureTask;host_task=$hostTask}|ConvertTo-Json -Depth 15 -Compress
'@
$script=$script.Replace('__ID__',$id).Replace('__FILES__',($files|ConvertTo-Json -Compress).Replace("'","''"))
$script="try {`n"+$script+"`n} catch { @{error=`$_.ToString();stack=`$_.ScriptStackTrace}|ConvertTo-Json -Compress }"
$script|Set-Content -LiteralPath (Join-Path $out 'deploy.ps1')
$reply=& $request -Action guestInvoke -Arguments @{script=$script} -TimeoutSeconds 45
$record=@{id=$id;out=$out;files=$files;guest=($reply.output|ConvertFrom-Json)}
$record|ConvertTo-Json -Depth 20|Set-Content -LiteralPath (Join-Path $out 'launch.json')
if($record.guest.PSObject.Properties.Name -contains 'error'){throw ($record.guest|ConvertTo-Json -Compress)}
if(-not $PrepareOnly){
    $session=& "$PSScriptRoot\Start-LabSessionClient.ps1" -ClientPath (Join-Path $BuildDirectory 'anyremote-app-client.exe') -WindowTitle 'AnyRemote - Frameless Drag Examples'
    $session|Set-Content -LiteralPath (Join-Path $out 'session.json')
    $null=& "$PSScriptRoot\Set-LabDemoForeground.ps1" -FixtureRecord (Join-Path $out 'launch.json')
    $record.session_file=Join-Path $out 'session.json'
}
$record|ConvertTo-Json -Depth 20
