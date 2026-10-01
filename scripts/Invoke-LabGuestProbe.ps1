#Requires -Version 7.0
[CmdletBinding()]
param(
    [ValidatePattern('^C:\\AnyRemoteLab(?:-[A-Za-z0-9_-]{1,32})?$')]
    [string] $LabRoot = 'C:\AnyRemoteLab',
    [Parameter(Mandatory)]
    [ValidateSet('Doctor', 'RdsProbe', 'Fixture')]
    [string] $Mode,
    [switch] $UserConfirmedSequence,
    [switch] $AllowTermServiceRestart
)

# Fixed guest task entry point. The host controller must start RdsProbe only
# within the user-confirmed VM test sequence. No task starts automatically.
if ($Mode -eq 'RdsProbe' -and (-not $UserConfirmedSequence -or -not $AllowTermServiceRestart)) {
    throw 'RdsProbe requires the confirmed VM sequence and both explicit service-restart guards.'
}
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

function Assert-NoReparse([string] $Path) {
    $item = [IO.FileInfo]::new($Path)
    if (-not $item.Exists) { $item = [IO.DirectoryInfo]::new($Path) }
    while ($null -ne $item) {
        if ($item.Exists -and ($item.Attributes -band [IO.FileAttributes]::ReparsePoint)) { throw "Reparse point is not allowed: $($item.FullName)" }
        if ($item -is [IO.FileInfo]) { $item = $item.Directory } else { $item = $item.Parent }
    }
}

function Assert-ProtectedCode([string] $Path) {
    Assert-NoReparse $Path
    $acl = Get-Acl -LiteralPath $Path
    $trusted = @('S-1-5-18', 'S-1-5-32-544')
    if ($acl.GetOwner([Security.Principal.SecurityIdentifier]).Value -notin $trusted) { throw "Code/manifest has an untrusted owner: $Path" }
    $descriptor = [Security.AccessControl.RawSecurityDescriptor]::new($acl.GetSecurityDescriptorBinaryForm(), 0)
    if ($null -eq $descriptor.DiscretionaryAcl) { throw "Code/manifest has a null DACL: $Path" }
    foreach ($rule in $acl.GetAccessRules($true, $true, [Security.Principal.SecurityIdentifier])) {
        if ($rule.AccessControlType -eq [Security.AccessControl.AccessControlType]::Allow -and
            $rule.IdentityReference.Value -notin $trusted -and (([int64]$rule.FileSystemRights -band [int64]0x500D0156) -ne 0)) {
            throw "Code/manifest permits untrusted writes: $Path"
        }
    }
}

function Write-ResultJson([string] $Path, $Value) {
    Assert-NoReparse $Path
    $temporary = Join-Path (Split-Path -Parent $Path) ('.result-' + [Guid]::NewGuid().ToString('N') + '.tmp')
    $stream = $null
    $created = $false
    try {
        $bytes = [Text.UTF8Encoding]::new($false).GetBytes(($Value | ConvertTo-Json -Depth 32))
        $stream = [IO.FileStream]::new($temporary, [IO.FileMode]::CreateNew, [IO.FileAccess]::Write, [IO.FileShare]::None)
        $created = $true
        $stream.Write($bytes, 0, $bytes.Length)
        $stream.Flush($true)
        $stream.Dispose()
        $stream = $null
        # Pass a real null backup name; PowerShell converts ordinary $null to an empty string.
        if ([IO.File]::Exists($Path)) { [IO.File]::Replace($temporary, $Path, [System.Management.Automation.Language.NullString]::Value) } else { [IO.File]::Move($temporary, $Path) }
        $created = $false
    } finally {
        if ($null -ne $stream) { $stream.Dispose() }
        if ($created -and [IO.File]::Exists($temporary)) { [IO.File]::Delete($temporary) }
    }
}

function New-LabProcess([string] $Executable, [string[]] $ArgumentList, [switch] $RedirectOutput) {
    $start = [Diagnostics.ProcessStartInfo]::new()
    $start.FileName = $Executable
    $start.WorkingDirectory = $LabRoot
    $start.UseShellExecute = $false
    $start.CreateNoWindow = $true
    $start.RedirectStandardOutput = $RedirectOutput
    $start.RedirectStandardError = $RedirectOutput
    foreach ($argument in $ArgumentList) { $start.ArgumentList.Add($argument) }
    $process = [Diagnostics.Process]::new()
    $process.StartInfo = $start
    if (-not $process.Start()) { throw "Cannot start fixed lab executable: $Executable" }
    return $process
}

function Get-DoctorSnapshot([string] $OutputDirectory) {
    $process = New-LabProcess (Join-Path $LabRoot 'target\debug\anyremote-probe.exe') @('doctor') -RedirectOutput
    try {
        $stdoutTask = $process.StandardOutput.ReadToEndAsync()
        $stderrTask = $process.StandardError.ReadToEndAsync()
        if (-not $process.WaitForExit(30000)) { $process.Kill($true); $process.WaitForExit(); throw 'Read-only doctor timed out after 30 seconds.' }
        $stdout = $stdoutTask.GetAwaiter().GetResult()
        $stderr = $stderrTask.GetAwaiter().GetResult()
        [IO.File]::WriteAllText((Join-Path $OutputDirectory 'doctor.stdout.json'), $stdout, [Text.UTF8Encoding]::new($false))
        [IO.File]::WriteAllText((Join-Path $OutputDirectory 'doctor.stderr.txt'), $stderr, [Text.UTF8Encoding]::new($false))
        if ($process.ExitCode -ne 0) { throw "Read-only doctor exited with code $($process.ExitCode)." }
        return ($stdout | ConvertFrom-Json)
    } finally { $process.Dispose() }
}

$computer = Get-CimInstance -ClassName Win32_ComputerSystem
$os = Get-CimInstance -ClassName Win32_OperatingSystem
if ($env:COMPUTERNAME -ne 'ANYREMOTE-LAB' -or $computer.Manufacturer -ne 'Microsoft Corporation' -or
    $computer.Model -ne 'Virtual Machine' -or $os.OperatingSystemSKU -ne 48 -or $os.ProductType -ne 1 -or
    [int]$os.BuildNumber -lt 22000 -or -not [Environment]::Is64BitProcess) {
    throw 'This runner is restricted to the ANYREMOTE-LAB Windows 11 Pro Hyper-V guest.'
}
$LabRoot = [IO.Path]::GetFullPath($LabRoot).TrimEnd('\')
if ([IO.Path]::GetFullPath((Join-Path $PSScriptRoot '..')).TrimEnd('\') -ne $LabRoot) { throw 'Run the protected runner from the configured guest lab root.' }
$manifestPath = Join-Path $LabRoot 'payload-manifest.json'
Assert-ProtectedCode $LabRoot
Assert-ProtectedCode $PSCommandPath
Assert-ProtectedCode $manifestPath
$manifest = Get-Content -LiteralPath $manifestPath -Raw | ConvertFrom-Json
$identity = [Security.Principal.WindowsIdentity]::GetCurrent()
$principal = [Security.Principal.WindowsPrincipal]::new($identity)
$elevated = $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
if ($manifest.lab_root -ne $LabRoot -or $manifest.computer_name -ne 'ANYREMOTE-LAB' -or
    $manifest.user -ne 'AnyRemoteLab' -or $identity.User.Value -ne $manifest.user_sid) { throw 'Task identity does not match the initialized lab.' }
foreach ($file in $manifest.files) {
    if ([IO.Path]::IsPathRooted($file.path) -or $file.path -match '(^|[\\/])\.\.([\\/]|$)') { throw 'Invalid relative payload path.' }
    $path = [IO.Path]::GetFullPath((Join-Path $LabRoot $file.path))
    if (-not $path.StartsWith($LabRoot + '\', [StringComparison]::OrdinalIgnoreCase)) { throw 'Payload path escaped the lab root.' }
    Assert-ProtectedCode $path
    if ((Get-FileHash -LiteralPath $path -Algorithm SHA256).Hash -ne $file.sha256) { throw "Payload hash mismatch: $($file.path)" }
}
$modeDirectory = Join-Path (Join-Path $LabRoot 'artifacts') $Mode.ToLowerInvariant()
Assert-NoReparse $modeDirectory
if ($Mode -ne 'Fixture') { Assert-ProtectedCode $modeDirectory }
$runId = [DateTimeOffset]::UtcNow.ToString('yyyyMMddTHHmmssfffZ') + '-' + [Guid]::NewGuid().ToString('N')
$runDirectory = Join-Path $modeDirectory $runId
if (Test-Path -LiteralPath $runDirectory) { throw 'Unique run output already exists.' }
$null = [IO.Directory]::CreateDirectory($runDirectory)
$result = [ordered]@{
    schema_version = 1; mode = $Mode; run_id = $runId; run_directory = $runDirectory; started_utc = [DateTimeOffset]::UtcNow.ToString('o')
    os = @{ caption = $os.Caption; build = $os.BuildNumber; sku = $os.OperatingSystemSKU; product_type = $os.ProductType; process_64bit = [Environment]::Is64BitProcess }
    runner_pid = $PID; runner_session_id = [Diagnostics.Process]::GetCurrentProcess().SessionId; runner_elevated = $elevated
    completed = $false; success = $false; error = $null; doctor = $null; fixture = $null; rds_output = $null
    success_scope = 'Task preconditions and action completion. RDS provider callbacks require separate evidence assessment.'
}
$fixture = $null
try {
    if (($Mode -eq 'Fixture' -and $elevated) -or ($Mode -ne 'Fixture' -and -not $elevated)) { throw 'Task privilege level differs from its fixed purpose.' }
    $termservice = Get-Service -Name 'TermService'
    $result.termservice = @{ status = [string]$termservice.Status; start_type = [string]$termservice.StartType }
    $policy = Get-ItemProperty -LiteralPath 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\System'
    $result.uac = @{ enable_lua = $policy.EnableLUA; prompt_on_secure_desktop = $policy.PromptOnSecureDesktop; consent_prompt_behavior_admin = $policy.ConsentPromptBehaviorAdmin }
    if ($policy.EnableLUA -ne 1 -or $policy.PromptOnSecureDesktop -ne 1 -or $policy.ConsentPromptBehaviorAdmin -ne 5) { throw 'Guest UAC baseline changed; no test was started.' }
    $doctor = Get-DoctorSnapshot $runDirectory
    $result.doctor = $doctor
    $consoleVerified = $doctor.process_session.id -eq $result.runner_session_id -and
        $doctor.active_console_session_id -eq $result.runner_session_id -and
        $doctor.process_session.connection.protocol.value -eq 0 -and $doctor.process_session.connection.state.value -eq 0
    $result.console_verified = $consoleVerified
    if (-not $consoleVerified) { throw 'The task is not in the active Basic/console session. A PowerShell Direct worker is not a substitute.' }
    if ($doctor.process_token.elevated -ne $elevated) { throw 'Native doctor token evidence disagrees with the runner token.' }
    if ($Mode -eq 'Fixture' -and $doctor.process_token.elevation_type.value -ne 3) { throw 'Fixture must run with the dedicated administrator user''s filtered token.' }
    switch ($Mode) {
        'Doctor' { $result.success = $true }
        'RdsProbe' {
            $probeOut = Join-Path $runDirectory 'probe'
            $result.rds_output = $probeOut
            & (Join-Path $LabRoot 'scripts\Invoke-RdsProviderProbe.ps1') -OutDirectory $probeOut `
                -ExpectedDllSha256 $manifest.expected_provider_sha256 -UserConfirmedSequence:$UserConfirmedSequence `
                -AllowTermServiceRestart:$AllowTermServiceRestart -LabSuppressUmRdpServiceRestart *> (Join-Path $runDirectory 'rds-runner.log')
            $result.success = $true
        }
        'Fixture' {
            $stateFile = Join-Path $runDirectory 'state.json'
            $fixture = New-LabProcess (Join-Path $LabRoot 'target\debug\anyremote-fixture.exe') @('--state-file', $stateFile)
            $result.fixture = [ordered]@{ pid = $fixture.Id; state_file = $stateFile; duration_seconds = 60; exited_early = $false; cleanup = $null }
            Write-ResultJson (Join-Path $runDirectory 'result.json') $result
            Write-ResultJson (Join-Path $modeDirectory 'last-result.json') $result
            $result.fixture.exited_early = $fixture.WaitForExit(60000)
            $result.success = -not $result.fixture.exited_early -and [IO.File]::Exists($stateFile)
        }
    }
} catch { $result.error = $_.Exception.ToString() } finally {
    if ($null -ne $fixture) {
        try {
            if (-not $fixture.HasExited) {
                $null = $fixture.CloseMainWindow()
                if (-not $fixture.WaitForExit(5000)) { $fixture.Kill($true); $fixture.WaitForExit(5000) | Out-Null; $result.fixture.cleanup = 'terminated_owned_process' }
                else { $result.fixture.cleanup = 'closed_owned_window' }
            } else { $result.fixture.cleanup = 'already_exited' }
        } catch { $result.success = $false; $result.fixture.cleanup = $_.Exception.Message } finally { $fixture.Dispose() }
    }
    $result.completed = $true
    $result.completed_utc = [DateTimeOffset]::UtcNow.ToString('o')
    Write-ResultJson (Join-Path $runDirectory 'result.json') $result
    Write-ResultJson (Join-Path $modeDirectory 'last-result.json') $result
    $result | ConvertTo-Json -Depth 32
}
if (-not $result.success) { throw "Guest $Mode task did not pass. Read $runDirectory\result.json." }
