#Requires -Version 7.0
[CmdletBinding()]
param([string]$Binary = (Join-Path (Split-Path $PSScriptRoot -Parent) 'target\checkpoint-v12\debug\examples\frameless_drag_probe.exe'))
$ErrorActionPreference = 'Stop'
$repo = Split-Path $PSScriptRoot -Parent
$id = [Guid]::NewGuid().ToString('N')
$leaf = "frameless-$id.exe"
$out = Join-Path $repo "artifacts\frameless-drag\$id"
$null = New-Item -ItemType Directory -Path $out
$hash = (Get-FileHash -LiteralPath $Binary).Hash
Copy-Item -LiteralPath $Binary -Destination (Join-Path $repo "artifacts\lab-vm\exchange\files\$leaf")
$null = & "$PSScriptRoot\Invoke-LabVmRequest.ps1" -Action copyToGuest -Arguments @{hostFile=$leaf;guestPath="C:\AnyRemoteLab\scripts\$leaf"}
$script = @'
$ErrorActionPreference='Stop'
if ($env:COMPUTERNAME -cne 'ANYREMOTE-LAB') { throw 'Dedicated lab VM only' }
$exe='C:\AnyRemoteLab\scripts\__LEAF__'
if ((Get-FileHash -LiteralPath $exe).Hash -cne '__HASH__') { throw 'Binary hash mismatch' }
$user=Get-LocalUser AnyRemoteLab
$report=Join-Path $env:TEMP 'frameless-__ID__.json'
$watcher=[IO.FileSystemWatcher]::new((Split-Path $report), (Split-Path $report -Leaf))
$eventId='frameless-__ID__'
$null=Register-ObjectEvent -InputObject $watcher -EventName Renamed -SourceIdentifier $eventId
$watcher.EnableRaisingEvents=$true
$scheduler=New-Object -ComObject Schedule.Service
$scheduler.Connect()
$folder=$scheduler.GetFolder('\AnyRemoteLab')
$definition=$scheduler.NewTask(0)
$definition.Principal.UserId=$user.SID.Value
$definition.Principal.LogonType=3
$definition.Principal.RunLevel=0
$definition.Settings.ExecutionTimeLimit='PT1M'
$definition.Settings.DisallowStartIfOnBatteries=$false
$definition.Settings.StopIfGoingOnBatteries=$false
$action=$definition.Actions.Create(0)
$action.Path=$exe
$action.Arguments='--out "'+$report+'"'
$taskName='frameless-__ID__'
$task=$folder.RegisterTaskDefinition($taskName,$definition,0x12,$user.SID.Value,$null,3)
try {
    $null=$task.Run($null)
    if (-not (Test-Path -LiteralPath $report)) { $null=Wait-Event -SourceIdentifier $eventId -Timeout 30 }
    if (-not (Test-Path -LiteralPath $report)) { throw 'Probe did not publish a report before the failure deadline' }
    Get-Content -LiteralPath $report -Raw
} finally {
    Unregister-Event -SourceIdentifier $eventId
    Remove-Event -SourceIdentifier $eventId -ErrorAction SilentlyContinue
    $watcher.Dispose()
    $folder.DeleteTask($taskName,0)
}
'@
$script=$script.Replace('__LEAF__',$leaf).Replace('__HASH__',$hash).Replace('__ID__',$id)
$reply = & "$PSScriptRoot\Invoke-LabVmRequest.ps1" -Action guestInvoke -Arguments @{script=$script} -TimeoutSeconds 40
$report = $reply.output | ConvertFrom-Json
$report | ConvertTo-Json -Depth 30 | Set-Content -LiteralPath (Join-Path $out 'report.json')
@{binary_sha256=$hash;guest_executable="C:\AnyRemoteLab\scripts\$leaf";report=(Join-Path $out 'report.json');captured_utc=[DateTime]::UtcNow.ToString('o')} | ConvertTo-Json | Set-Content -LiteralPath (Join-Path $out 'run.json')
Write-Output (Join-Path $out 'report.json')
if ($report.PSObject.Properties.Name -contains 'error') { throw $report.error }
if (-not $report.passed) { throw 'Native drag observations differ from the expected results; inspect the report' }
