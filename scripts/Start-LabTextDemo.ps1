#Requires -Version 7.0
[CmdletBinding()]
param(
    [Parameter(Mandatory)][ValidateSet('Prepare','Fixture','Host','KeyProbe')][string] $Mode,
    [ValidateSet(2,3,4,5,6,7,8)][int] $Revision = 8,
    [ValidateSet(0,2,3,4,5,6,7,8)][int] $FixtureRevision = 0,
    [ValidatePattern('^(?:[a-z][a-z0-9-]{0,24})?$')][string] $Variant = '',
    [ValidateSet('anyremote-app-host.exe','anyremote-app-host-final.exe')][string] $HostExecutableName = 'anyremote-app-host.exe',
    [ValidatePattern('^[a-fA-F0-9]{64}$')][string] $ExpectedExecutableSha256
)
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$lab = 'C:\AnyRemoteLab'
$suffix = $(if ($Variant) { '-' + $Variant } else { '' }) + '-b8f17f92'
$deploy = 'C:\AnyRemoteLab\app-demo-v' + $Revision + $suffix
$fixtureDeploy = 'C:\AnyRemoteLab\app-demo-v' + $(if ($FixtureRevision -eq 0) { $Revision } else { $FixtureRevision }) + $suffix
$token = 'C:\AnyRemoteLab\app-demo-b8f17f92\session-token.txt'
$service = 'b8f17f92-eba9-4ed8-871f-93601ed34276'
$identity = [Security.Principal.WindowsIdentity]::GetCurrent()
if (-not [Security.Principal.WindowsPrincipal]::new($identity).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) { throw 'Use elevated guest management.' }
$computer = Get-CimInstance Win32_ComputerSystem
if ($env:COMPUTERNAME -ne 'ANYREMOTE-LAB' -or $computer.Model -ne 'Virtual Machine' -or $computer.Manufacturer -ne 'Microsoft Corporation') { throw 'Dedicated lab VM required.' }
$user = Get-LocalUser -Name 'AnyRemoteLab'
if ($user.SID.Value -ne 'S-1-5-21-2021229005-4121690276-505559181-1000' -or $identity.User.Value -ne $user.SID.Value) { throw 'Unexpected lab identity.' }
function Assert-Protected([string] $Path) {
    $item = Get-Item -LiteralPath $Path -Force
    $walk = $item
    while ($null -ne $walk) {
        if ($walk.Attributes -band [IO.FileAttributes]::ReparsePoint) { throw 'Reparse path refused.' }
        $walk = if ($walk -is [IO.FileInfo]) { $walk.Directory } else { $walk.Parent }
    }
    $acl = Get-Acl -LiteralPath $Path
    if ($acl.GetOwner([Security.Principal.SecurityIdentifier]).Value -notin @('S-1-5-18','S-1-5-32-544')) { throw "Untrusted owner: $Path" }
    foreach ($rule in $acl.GetAccessRules($true,$true,[Security.Principal.SecurityIdentifier])) {
        if ($rule.AccessControlType -eq 'Allow' -and $rule.IdentityReference.Value -notin @('S-1-5-18','S-1-5-32-544') -and
            (([int64]$rule.FileSystemRights -band [int64]0x500D0156) -ne 0)) { throw "Untrusted writer: $Path" }
    }
}
function New-DemoDirectory([string] $Path, [Security.AccessControl.FileSystemRights] $UserRights) {
    if (Test-Path -LiteralPath $Path) { throw "Directory already exists: $Path" }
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
    New-DemoDirectory $deploy ([Security.AccessControl.FileSystemRights]::ReadAndExecute)
    New-DemoDirectory (Join-Path $deploy 'fixture') ([Security.AccessControl.FileSystemRights]::Modify)
    @{deployment=$deploy;fixture_state=(Join-Path $deploy 'fixture\state.json')} | ConvertTo-Json -Compress
    return
}
Assert-Protected $deploy
if (-not $ExpectedExecutableSha256) { throw 'Expected executable hash required.' }
$exe = Join-Path $deploy $(if ($Mode -eq 'Fixture') { 'anyremote-text-fixture.exe' } elseif ($Mode -eq 'KeyProbe') { 'keyboard_state_probe.exe' } else { $HostExecutableName })
Assert-Protected $exe
if ((Get-FileHash $exe).Hash -ne $ExpectedExecutableSha256) { throw 'Executable hash mismatch.' }
$id = [Guid]::NewGuid().ToString('N')
if ($Mode -eq 'Fixture') {
    $out = Join-Path $deploy 'fixture'
    if (Test-Path (Join-Path $out 'state.json')) { throw 'Fixture was already started; inspect its state before retrying.' }
    $arguments = '--state-file "' + (Join-Path $out 'state.json') + '" --activate'
    $taskName = 'TextFixture-' + $id
} elseif ($Mode -eq 'KeyProbe') {
    $out = Join-Path $deploy ('key-probe-' + $id)
    New-DemoDirectory $out ([Security.AccessControl.FileSystemRights]::Modify)
    $arguments = '--out "' + $out + '" --seconds 300'
    $taskName = 'KeyboardProbe-' + $id
} else {
    Assert-Protected $token
    Assert-Protected $fixtureDeploy
    $fixtureRecord = Get-Content (Join-Path $fixtureDeploy 'fixture-launch.json') -Raw | ConvertFrom-Json
    $fixture = Get-Content (Join-Path $fixtureDeploy 'fixture\state.json') -Raw | ConvertFrom-Json
    $process = Get-CimInstance Win32_Process -Filter ("ProcessId=" + [uint32]$fixture.pid)
    if ($process.ExecutablePath -ne (Join-Path $fixtureDeploy 'anyremote-text-fixture.exe') -or $process.SessionId -ne 2 -or
        (Get-FileHash $process.ExecutablePath).Hash -ne $fixtureRecord.executable_sha256 -or -not $fixture.running) { throw 'Text fixture process identity changed.' }
    $out = Join-Path $deploy ('host-' + $id)
    New-DemoDirectory $out ([Security.AccessControl.FileSystemRights]::Modify)
    $arguments = '--hwnd ' + [uint64]$fixture.main_hwnd + ' --pid ' + [uint32]$fixture.pid + ' --service ' + $service +
        ' --token-file "' + $token + '" --out "' + $out + '" --seconds 7200'
    $taskName = 'AppHostV' + $Revision + '-' + $id
}
$scheduler = New-Object -ComObject Schedule.Service
$scheduler.Connect()
$folder = $scheduler.GetFolder('\AnyRemoteLab')
$d = $scheduler.NewTask(0)
$d.RegistrationInfo.Description = 'AnyRemote native text/IME lab demo, limited user, two-hour maximum.'
$d.Principal.UserId = $user.SID.Value
$d.Principal.LogonType = 3
$d.Principal.RunLevel = 0
$d.Settings.Enabled = $true
$d.Settings.AllowDemandStart = $true
$d.Settings.ExecutionTimeLimit = 'PT2H'
$d.Settings.MultipleInstances = 2
$d.Settings.RestartCount = 0
$d.Settings.DisallowStartIfOnBatteries = $false
$d.Settings.StopIfGoingOnBatteries = $false
$action = $d.Actions.Create(0)
$action.Path = $exe
$action.Arguments = $arguments
$action.WorkingDirectory = $deploy
$task = $folder.RegisterTaskDefinition($taskName,$d,0x12,$user.SID.Value,$null,3,"O:BAG:BAD:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;GRGX;;;$($user.SID.Value))")
$actual = $task.Definition
if ($actual.Actions.Count -ne 1 -or $actual.Actions.Item(1).Path -ne $exe -or $actual.Actions.Item(1).Arguments -cne $arguments -or
    $actual.Principal.RunLevel -ne 0 -or $actual.Principal.LogonType -ne 3 -or $actual.Triggers.Count -ne 0 -or $actual.Settings.ExecutionTimeLimit -ne 'PT2H') { throw 'Task readback mismatch.' }
$record = @{mode=$Mode;task_path='\AnyRemoteLab\';task_name=$taskName;out=$out;executable=$exe;executable_sha256=$ExpectedExecutableSha256;arguments=$arguments;started_utc=[DateTime]::UtcNow.ToString('o')}
$recordPath = Join-Path $deploy $(if ($Mode -eq 'Fixture') { 'fixture-launch.json' } elseif ($Mode -eq 'KeyProbe') { 'key-probe-launch-' + $id + '.json' } else { 'host-launch-' + $id + '.json' })
if (Test-Path $recordPath) { throw 'Launch record exists.' }
$record | ConvertTo-Json | Set-Content -LiteralPath $recordPath
$running = $task.Run($null)
$record.instance_guid = $running.InstanceGuid
$record | ConvertTo-Json -Compress
