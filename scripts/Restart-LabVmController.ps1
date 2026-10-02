#Requires -Version 7.0
[CmdletBinding()]
param(
    [Parameter(Mandatory)][ValidatePattern('^[a-fA-F0-9]{64}$')][string] $ExpectedControllerSha256,
    [switch] $UserConfirmedSequence
)
# Resume management of the already-created disposable lab. No VM is recreated.
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
if (-not $UserConfirmedSequence) { throw 'The controller restart sequence must be authorized.' }
$principal = [Security.Principal.WindowsPrincipal]::new([Security.Principal.WindowsIdentity]::GetCurrent())
if (-not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) { throw 'Already elevated PowerShell required.' }
$repo = 'C:\Users\vilicvane\Projects\vilicvane\anyremote'
$lab = Join-Path $repo 'artifacts\lab-vm'
$exchange = Join-Path $lab 'exchange'
$stage = 'C:\ProgramData\AnyRemoteLab-7f06483d305746bdba374a209e1148bb'
$vmId = [Guid]'027e6e7d-f556-4fe7-8f75-f117f18c4428'
foreach ($path in @($stage, $lab, $exchange)) {
    $current = $path
    while ($current) {
        if ((Get-Item -LiteralPath $current -Force).Attributes -band [IO.FileAttributes]::ReparsePoint) { throw 'Reparse path rejected.' }
        $current = [IO.Path]::GetDirectoryName($current)
    }
}
$stageAcl = Get-Acl -LiteralPath $stage
if ($stageAcl.GetOwner([Security.Principal.SecurityIdentifier]).Value -notin @('S-1-5-18','S-1-5-32-544')) { throw 'Protected stage owner changed.' }
foreach ($rule in $stageAcl.GetAccessRules($true,$true,[Security.Principal.SecurityIdentifier])) {
    if ($rule.AccessControlType -eq 'Allow' -and ($rule.FileSystemRights -band [Security.AccessControl.FileSystemRights]'Write,Delete,ChangePermissions,TakeOwnership') -ne 0 -and
        $rule.IdentityReference.Value -notin @('S-1-5-18','S-1-5-32-544')) { throw 'Protected stage is writable by an unexpected identity.' }
}
Import-Module Hyper-V
$vm = Get-VM -Id $vmId -ErrorAction Stop
if ($vm.Name -ne 'AnyRemote-Win11Pro-Lab' -or -not $vm.Path.StartsWith($lab + '\',[StringComparison]::OrdinalIgnoreCase)) { throw 'Fixed VM identity changed.' }
$bytes = [IO.File]::ReadAllBytes((Join-Path $repo 'scripts\Invoke-LabVmController.ps1'))
if ([Convert]::ToHexString([Security.Cryptography.SHA256]::HashData($bytes)) -ne $ExpectedControllerSha256) { throw 'Controller source changed.' }
$protected = Join-Path $stage ('Invoke-LabVmController-' + [Guid]::NewGuid().ToString('N') + '.ps1')
$stream = [IO.File]::Open($protected,[IO.FileMode]::CreateNew,[IO.FileAccess]::Write,[IO.FileShare]::None)
try { $stream.Write($bytes,0,$bytes.Length); $stream.Flush($true) } finally { $stream.Dispose() }
$credential = Import-Clixml -LiteralPath (Join-Path $stage 'guest-credential.clixml')
if ($credential.UserName -ne 'AnyRemoteLab') { throw 'Unexpected guest credential.' }
$ready = Get-Content -LiteralPath (Join-Path $exchange 'controller-ready.json') -Raw | ConvertFrom-Json
if ([Guid]$ready.vmId -ne $vmId) { throw 'Old controller belongs to another VM.' }
$ended = Join-Path $exchange ('controller-ended-' + $ready.runId + '.json')
if (-not (Test-Path -LiteralPath $ended)) {
    $previousProcess = Get-Process -Id ([int]$ready.pid) -ErrorAction SilentlyContinue
    if (-not $previousProcess) {
        # A killed controller cannot produce its normal finally marker. Require
        # both an absent PID and an unheld exclusive lock before recovery.
        $recoveryLock = [IO.File]::Open((Join-Path $exchange 'controller.lock'),[IO.FileMode]::Open,[IO.FileAccess]::ReadWrite,[IO.FileShare]::None)
        try {
            if (Get-Process -Id ([int]$ready.pid) -ErrorAction SilentlyContinue) { throw 'Previous PID reappeared; inspect before recovery.' }
            $abandoned = Join-Path $exchange ('controller-abandoned-' + $ready.runId + '.json')
            if (-not (Test-Path -LiteralPath $abandoned)) {
                @{utc=[DateTime]::UtcNow.ToString('o');previous_run_id=$ready.runId;previous_pid=$ready.pid;
                    reason='process_absent_and_exclusive_lock_available';orderly_shutdown=$false} |
                    ConvertTo-Json | Set-Content -LiteralPath $abandoned -Encoding utf8
            }
        } finally { $recoveryLock.Dispose() }
    } else {
        $id = [Guid]::NewGuid().ToString('D')
        $pending = Join-Path $exchange ('inbox\' + $id + '.pending')
        $request = @{id=$id;action='quit';timeoutSeconds=30;args=@{}} | ConvertTo-Json -Compress
        [IO.File]::WriteAllText($pending,$request,[Text.UTF8Encoding]::new($false))
        [IO.File]::Move($pending,(Join-Path $exchange ('inbox\' + $id + '.json')),$false)
        $timer = [Diagnostics.Stopwatch]::StartNew()
        while (-not (Test-Path -LiteralPath $ended) -and $timer.Elapsed.TotalSeconds -lt 40) { Start-Sleep -Milliseconds 200 }
        if (-not (Test-Path -LiteralPath $ended)) { throw 'Old controller did not confirm orderly shutdown.' }
        # Its finally block releases pinned handles immediately after the marker.
        Start-Sleep -Milliseconds 500
    }
}
[ordered]@{utc=[DateTime]::UtcNow.ToString('o');pid=$PID;vm_id=$vmId;previous_run_id=$ready.runId;
    controller_sha256=$ExpectedControllerSha256;protected_script=$protected} |
    ConvertTo-Json | Set-Content -LiteralPath (Join-Path $stage 'controller-restart-status.json') -Encoding utf8
& $protected -VmId $vmId -LabRoot $lab -ExchangeDirectory $exchange -GuestCredential $credential
