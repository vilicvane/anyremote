#Requires -Version 7.0
[CmdletBinding()]
param([Parameter(Mandatory)][string] $OutputDirectory)
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$repo = Split-Path $PSScriptRoot -Parent
$output = [IO.Path]::GetFullPath($OutputDirectory)
if (-not $output.StartsWith((Join-Path $repo 'artifacts\'), [StringComparison]::OrdinalIgnoreCase)) {
    throw 'Payload output must be under project artifacts.'
}
if (Test-Path -LiteralPath $output) { throw 'Use a new payload output directory.' }
$runtimeSource = 'C:\Program Files\PowerShell\7'
$redistSource = 'C:\Program Files (x86)\Microsoft Visual Studio\2022\BuildTools\VC\Redist\MSVC\14.44.35112\vc_redist.x64.exe'
$redistSignature = Get-AuthenticodeSignature -LiteralPath $redistSource
if ($redistSignature.Status -ne 'Valid' -or $redistSignature.SignerCertificate.Subject -notmatch 'O=Microsoft Corporation') {
    throw 'VC runtime installer must have a valid Microsoft signature.'
}
$scripts = @('Invoke-RdsProviderProbe.ps1', 'Initialize-LabGuest.ps1', 'Invoke-LabGuestProbe.ps1')
$binaries = @('anyremote-probe.exe', 'anyremote-fixture.exe', 'anyremote-uac.exe', 'anyremote-uac-target.exe',
    'anyremote-rds-probe.exe', 'anyremote_rds_provider.dll')
foreach ($name in $scripts) { if (-not (Test-Path -LiteralPath (Join-Path $PSScriptRoot $name))) { throw "Missing script: $name" } }
foreach ($name in $binaries) { if (-not (Test-Path -LiteralPath (Join-Path $repo "target\debug\$name"))) { throw "Missing binary: $name" } }

$payload = Join-Path $output 'payload'
foreach ($leaf in @('scripts', 'target\debug', 'redist', 'artifacts')) {
    New-Item -ItemType Directory -Path (Join-Path $payload $leaf) -Force | Out-Null
}
Copy-Item -LiteralPath $runtimeSource -Destination (Join-Path $payload 'pwsh') -Recurse
Copy-Item -LiteralPath $redistSource -Destination (Join-Path $payload 'redist\vc_redist.x64.exe')
foreach ($name in $scripts) { Copy-Item -LiteralPath (Join-Path $PSScriptRoot $name) -Destination (Join-Path $payload "scripts\$name") }
foreach ($name in $binaries) { Copy-Item -LiteralPath (Join-Path $repo "target\debug\$name") -Destination (Join-Path $payload "target\debug\$name") }
$files = @(Get-ChildItem -LiteralPath $payload -Recurse -File | ForEach-Object {
    [ordered]@{ path = [IO.Path]::GetRelativePath($payload, $_.FullName); bytes = $_.Length;
        sha256 = (Get-FileHash -LiteralPath $_.FullName -Algorithm SHA256).Hash.ToLowerInvariant() }
})
[ordered]@{ schema = 1; created_utc = [DateTime]::UtcNow.ToString('o'); files = $files } |
    ConvertTo-Json -Depth 5 | Set-Content -LiteralPath (Join-Path $payload 'bundle-files.json') -Encoding utf8
$archive = Join-Path $output 'payload.zip'
[IO.Compression.ZipFile]::CreateFromDirectory($payload, $archive, [IO.Compression.CompressionLevel]::Optimal, $false)
$archiveStream = [IO.File]::OpenRead($archive)
$buffer = [byte[]]::new(1MB)
$chunks = @()
try {
    $index = 0
    while ($archiveStream.Position -lt $archiveStream.Length) {
        $index++
        $name = 'payload-{0:D3}.bin' -f $index
        $chunkPath = Join-Path $output $name
        $chunk = [IO.File]::Open($chunkPath, [IO.FileMode]::CreateNew, [IO.FileAccess]::Write, [IO.FileShare]::None)
        try {
            $remaining = 60MB
            while ($remaining -gt 0 -and ($count = $archiveStream.Read($buffer, 0, [int][Math]::Min($buffer.Length, $remaining))) -gt 0) {
                $chunk.Write($buffer, 0, $count)
                $remaining -= $count
            }
        } finally { $chunk.Dispose() }
        $chunks += [ordered]@{ name = $name; bytes = (Get-Item -LiteralPath $chunkPath).Length;
            sha256 = (Get-FileHash -LiteralPath $chunkPath -Algorithm SHA256).Hash.ToLowerInvariant() }
    }
} finally { $archiveStream.Dispose() }
$summary = [ordered]@{ schema = 1; created_utc = [DateTime]::UtcNow.ToString('o'); payload_directory = $payload;
    archive = $archive; sha256 = (Get-FileHash -LiteralPath $archive -Algorithm SHA256).Hash.ToLowerInvariant();
    bytes = (Get-Item -LiteralPath $archive).Length; file_count = $files.Count; chunks = $chunks }
$summary | ConvertTo-Json -Depth 5 | Set-Content -LiteralPath (Join-Path $output 'payload-summary.json') -Encoding utf8
$summary | ConvertTo-Json -Depth 5
