#Requires -Version 7.0
[CmdletBinding()]
param(
    [ValidateSet('Prepare','Start')][string] $Mode,
    [ValidatePattern('^[a-fA-F0-9]{64}$')][string] $ExpectedExecutableSha256
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$lab = 'C:\AnyRemoteLab'
$deploy = 'C:\AnyRemoteLab\app-demo-b8f17f92'
$exe = Join-Path $deploy 'anyremote-app-host.exe'
$token = Join-Path $deploy 'session-token.txt'
$service = 'b8f17f92-eba9-4ed8-871f-93601ed34276'
$fixtureState = 'C:\AnyRemoteLab\artifacts\fixture\demo-be48dac36e1d48f2b1e0a508f6d59ccb\state.json'
$fixtureExe = 'C:\AnyRemoteLab\target\debug\anyremote-fixture.exe'
$identity = [Security.Principal.WindowsIdentity]::GetCurrent()
if (-not [Security.Principal.WindowsPrincipal]::new($identity).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) { throw 'Use the elevated guest management channel.' }
$computer = Get-CimInstance Win32_ComputerSystem
if ($env:COMPUTERNAME -ne 'ANYREMOTE-LAB' -or $computer.Model -ne 'Virtual Machine' -or $computer.Manufacturer -ne 'Microsoft Corporation') { throw 'Dedicated lab guest required.' }
$user = Get-LocalUser -Name 'AnyRemoteLab'
if ($user.SID.Value -ne 'S-1-5-21-2021229005-4121690276-505559181-1000' -or $identity.User.Value -ne $user.SID.Value) { throw 'Lab account identity changed.' }

function Assert-Protected([string] $Path) {
    $item = Get-Item -LiteralPath $Path -Force
    $walk = $item
    while ($null -ne $walk) {
        if ($walk.Attributes -band [IO.FileAttributes]::ReparsePoint) { throw 'Reparse path refused.' }
        $walk = if ($walk -is [IO.FileInfo]) { $walk.Directory } else { $walk.Parent }
    }
    $acl = Get-Acl -LiteralPath $Path
    $trusted = @('S-1-5-18','S-1-5-32-544')
    if ($acl.GetOwner([Security.Principal.SecurityIdentifier]).Value -notin $trusted) { throw "Untrusted owner: $Path" }
    foreach ($rule in $acl.GetAccessRules($true,$true,[Security.Principal.SecurityIdentifier])) {
        if ($rule.AccessControlType -eq 'Allow' -and $rule.IdentityReference.Value -notin $trusted -and
            (([int64]$rule.FileSystemRights -band [int64]0x500D0156) -ne 0)) { throw "Untrusted write access: $Path" }
    }
}
function New-Directory([string] $Path, [Security.AccessControl.FileSystemRights] $UserRights) {
    if (Test-Path -LiteralPath $Path) { throw "Refuse existing directory: $Path" }
    $acl = [Security.AccessControl.DirectorySecurity]::new()
    $acl.SetOwner([Security.Principal.SecurityIdentifier]::new('S-1-5-32-544'))
    $acl.SetAccessRuleProtection($true,$false)
    foreach ($entry in @(@('S-1-5-18',[Security.AccessControl.FileSystemRights]::FullControl),@('S-1-5-32-544',[Security.AccessControl.FileSystemRights]::FullControl),@($user.SID.Value,$UserRights))) {
        $acl.AddAccessRule([Security.AccessControl.FileSystemAccessRule]::new([Security.Principal.SecurityIdentifier]::new($entry[0]),$entry[1],
            [Security.AccessControl.InheritanceFlags]'ContainerInherit, ObjectInherit',[Security.AccessControl.PropagationFlags]::None,[Security.AccessControl.AccessControlType]::Allow))
    }
    $null = [IO.FileSystemAclExtensions]::Create([IO.DirectoryInfo]::new($Path),$acl)
}
Assert-Protected $lab
if ($Mode -eq 'Prepare') {
    New-Directory $deploy ([Security.AccessControl.FileSystemRights]::ReadAndExecute)
    Assert-Protected $deploy
    @{deployment=$deploy;executable=$exe;token_file=$token;service_id=$service} | ConvertTo-Json -Compress
    return
}
if (-not $ExpectedExecutableSha256) { throw 'Expected executable hash required.' }
foreach ($path in @($deploy,$exe,$token,$fixtureExe)) { Assert-Protected $path }
if ((Get-FileHash $exe).Hash -ne $ExpectedExecutableSha256) { throw 'App host hash mismatch.' }
if ((Get-FileHash $fixtureExe).Hash -ne '492FDB09065657813F8C1F133BAC5D44B6A332076FACEA46CEE5C956B2FE0939') { throw 'Fixture hash mismatch.' }
if ([IO.File]::ReadAllText($token).Trim() -notmatch '^[a-fA-F0-9]{64}$') { throw 'Invalid session token file.' }
$fixture = Get-Content -LiteralPath $fixtureState -Raw | ConvertFrom-Json
if ($fixture.pid -ne 10000 -or $fixture.main_hwnd -ne 590564 -or -not $fixture.running) { throw 'Original fixture identity changed; review before launching.' }
$process = Get-CimInstance Win32_Process -Filter 'ProcessId=10000'
if ($process.ExecutablePath -ne $fixtureExe -or $process.SessionId -ne 2) { throw 'Original fixture process is no longer present.' }

$id = [Guid]::NewGuid().ToString('N')
$out = Join-Path $deploy ('run-' + $id)
New-Directory $out ([Security.AccessControl.FileSystemRights]::Modify)
$name = 'AppHost-' + $id
$arguments = '--hwnd 590564 --pid 10000 --service ' + $service + ' --token-file "' + $token + '" --out "' + $out + '" --seconds 3600 --fps 15'
$scheduler = New-Object -ComObject Schedule.Service
$scheduler.Connect()
$folder = $scheduler.GetFolder('\AnyRemoteLab')
$d = $scheduler.NewTask(0)
$d.RegistrationInfo.Description = 'AnyRemote fixed APP capture/input demo, limited token, one hour maximum.'
$d.Principal.UserId = $user.SID.Value
$d.Principal.LogonType = 3
$d.Principal.RunLevel = 0
$d.Settings.Enabled = $true
$d.Settings.AllowDemandStart = $true
$d.Settings.ExecutionTimeLimit = 'PT1H'
$d.Settings.MultipleInstances = 2
$d.Settings.RestartCount = 0
$d.Settings.DisallowStartIfOnBatteries = $false
$d.Settings.StopIfGoingOnBatteries = $false
$action = $d.Actions.Create(0)
$action.Path = $exe
$action.Arguments = $arguments
$action.WorkingDirectory = $deploy
$sddl = "O:BAG:BAD:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;GRGX;;;$($user.SID.Value))"
$task = $folder.RegisterTaskDefinition($name,$d,0x12,$user.SID.Value,$null,3,$sddl)
$actual = $task.Definition
if ($actual.Actions.Count -ne 1 -or $actual.Actions.Item(1).Path -ne $exe -or $actual.Actions.Item(1).Arguments -cne $arguments -or
    $actual.Principal.RunLevel -ne 0 -or $actual.Principal.LogonType -ne 3 -or $actual.Triggers.Count -ne 0 -or $actual.Settings.ExecutionTimeLimit -ne 'PT1H') { throw 'Task readback mismatch.' }
$record = @{task_path='\AnyRemoteLab\';task_name=$name;out=$out;executable=$exe;executable_sha256=$ExpectedExecutableSha256;arguments=$arguments;started_utc=[DateTime]::UtcNow.ToString('o')}
$record | ConvertTo-Json | Set-Content -LiteralPath (Join-Path $deploy ('launch-' + $id + '.json'))
$running = $task.Run($null)
$record.instance_guid = $running.InstanceGuid
$record | ConvertTo-Json -Compress
