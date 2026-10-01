#Requires -Version 5.1
[CmdletBinding()]
param(
    [Parameter(Mandatory)][ValidatePattern('^[a-fA-F0-9]{64}$')][string] $ExpectedArchiveSha256,
    [Parameter(Mandatory)][ValidatePattern('^[a-fA-F0-9]{64}$')][string] $ExpectedProviderSha256,
    [Parameter(Mandatory)][ValidateRange(1,10)][int] $ChunkCount,
    [switch] $UserConfirmedLabSetup
)
# Run inside the new guest via PowerShell Direct. This never runs a probe task.
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
if (-not $UserConfirmedLabSetup) { throw 'The guest initialization sequence must be confirmed.' }
$computer = Get-CimInstance Win32_ComputerSystem
$operatingSystem = Get-CimInstance Win32_OperatingSystem
if ($env:COMPUTERNAME -ne 'ANYREMOTE-LAB' -or $computer.Model -ne 'Virtual Machine' -or
    $computer.Manufacturer -ne 'Microsoft Corporation' -or $operatingSystem.OperatingSystemSKU -ne 48) {
    throw 'This script only accepts the dedicated Windows Pro Hyper-V guest.'
}
$principal = [Security.Principal.WindowsPrincipal]::new([Security.Principal.WindowsIdentity]::GetCurrent())
if (-not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) { throw 'Guest administrator context required.' }
$root = 'C:\AnyRemoteLab'
if (-not (Test-Path -LiteralPath (Join-Path $root 'first-logon-ready.json'))) { throw 'Wait for first-logon cleanup before deploying.' }
if (Test-Path -LiteralPath (Join-Path $root 'payload-manifest.json')) { throw 'Guest payload is already initialized; do not overwrite it.' }
$archive = 'C:\Windows\Temp\AnyRemoteLab-payload.zip'
$destination = [IO.File]::Open($archive, [IO.FileMode]::CreateNew, [IO.FileAccess]::Write, [IO.FileShare]::None)
try {
    for ($i=1; $i -le $ChunkCount; $i++) {
        $partPath = 'C:\Windows\Temp\payload-{0:D3}.bin' -f $i
        $part = [IO.File]::OpenRead($partPath)
        try { if ($part.Length -gt 60MB) { throw 'Payload chunk exceeds its expected size bound.' }; $part.CopyTo($destination) }
        finally { $part.Dispose() }
    }
    $destination.Flush($true)
} finally { $destination.Dispose() }
if ((Get-FileHash -LiteralPath $archive -Algorithm SHA256).Hash -ne $ExpectedArchiveSha256) { throw 'Guest payload archive SHA-256 mismatch.' }
Add-Type -AssemblyName System.IO.Compression.FileSystem
$zip = [IO.Compression.ZipFile]::OpenRead($archive)
try {
    foreach ($entry in $zip.Entries) {
        if ([IO.Path]::IsPathRooted($entry.FullName) -or $entry.FullName.Contains(':')) { throw 'Invalid archive path.' }
        $target = [IO.Path]::GetFullPath((Join-Path $root $entry.FullName))
        if (-not $target.StartsWith($root + '\', [StringComparison]::OrdinalIgnoreCase)) { throw 'Archive entry escapes the guest lab.' }
        if (-not $entry.FullName.EndsWith('/') -and -not $entry.FullName.EndsWith('\') -and (Test-Path -LiteralPath $target)) {
            throw 'Payload extraction would overwrite an existing guest file.'
        }
    }
} finally { $zip.Dispose() }
[IO.Compression.ZipFile]::ExtractToDirectory($archive, $root)
$bundle = Get-Content -LiteralPath (Join-Path $root 'bundle-files.json') -Raw | ConvertFrom-Json
foreach ($file in $bundle.files) {
    $target = [IO.Path]::GetFullPath((Join-Path $root $file.path))
    if (-not $target.StartsWith($root + '\', [StringComparison]::OrdinalIgnoreCase)) { throw 'Bundle manifest path escapes the guest lab.' }
    if ((Get-FileHash -LiteralPath $target -Algorithm SHA256).Hash -ne $file.sha256) { throw "Guest payload file mismatch: $($file.path)" }
}
$redist = Join-Path $root 'redist\vc_redist.x64.exe'
$signature = Get-AuthenticodeSignature -LiteralPath $redist
if ($signature.Status -ne 'Valid' -or $signature.SignerCertificate.Subject -notmatch 'O=Microsoft Corporation') {
    throw 'Guest VC runtime installer signature is not valid Microsoft code.'
}
$process = Start-Process -FilePath $redist -ArgumentList @('/install','/quiet','/norestart') -WindowStyle Hidden -PassThru
try {
    if (-not $process.WaitForExit(300000)) { throw 'Guest VC runtime installation did not finish within five minutes.' }
    if ($process.ExitCode -notin @(0,1638,3010)) { throw "Guest VC runtime installation failed: $($process.ExitCode)" }
    $redistExitCode = $process.ExitCode
} finally { $process.Dispose() }
& (Join-Path $root 'pwsh\pwsh.exe') -NoLogo -NoProfile -NonInteractive -ExecutionPolicy Bypass -File (Join-Path $root 'scripts\Initialize-LabGuest.ps1') `
    -ExpectedProviderSha256 $ExpectedProviderSha256 -UserConfirmedLabSetup
if ($LASTEXITCODE -ne 0) { throw "Guest initializer failed with exit code $LASTEXITCODE" }
$serviceBefore = (Get-Service TermService).Status.ToString()
if ($serviceBefore -eq 'Stopped') { Start-Service TermService }
if ((Get-Service TermService).Status -ne 'Running') { throw 'Guest TermService is not running; Doctor prerequisite failed.' }
[ordered]@{ schema=1; completed_utc=[DateTime]::UtcNow.ToString('o'); archive_sha256=$ExpectedArchiveSha256;
    vc_runtime_exit_code=$redistExitCode; termservice_before=$serviceBefore; termservice_after='Running';
    tasks_started=@(); next_step='Start the Doctor task and verify its console evidence before creating a baseline checkpoint.' } |
    ConvertTo-Json | Set-Content -LiteralPath (Join-Path $root 'deployment-result.json') -Encoding utf8
Get-Content -LiteralPath (Join-Path $root 'deployment-result.json') -Raw
