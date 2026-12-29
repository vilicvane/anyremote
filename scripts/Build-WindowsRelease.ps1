<#
.SYNOPSIS
Builds a self-contained Windows release of AnyRemote Desktop bundled with all
required Windows Host binaries (service, input broker, and TSF text service).

.PARAMETER Arch
Target Windows architecture: 'x64' (default) or 'arm64'.

.PARAMETER SkipInstaller
Skip NSIS installer packaging and only produce `anyremote-desktop.exe` plus
staged host binaries in `apps/desktop/src-tauri/host-bundle/`.

.PARAMETER SkipFrontend
Reuse an already-built `apps/desktop/dist/` frontend bundle.
#>
[CmdletBinding()]
param(
    [ValidateSet('x64', 'arm64')]
    [string]$Arch = 'x64',
    [switch]$SkipInstaller,
    [switch]$SkipFrontend
)

$ErrorActionPreference = 'Stop'

$repoRoot = (Resolve-Path (Join-Path $PSScriptRoot '..')).Path
$desktopDir = Join-Path $repoRoot 'apps\desktop'
$tauriDir = Join-Path $desktopDir 'src-tauri'
$bundleStageDir = Join-Path $tauriDir 'host-bundle'

$rustTarget = if ($Arch -eq 'arm64') { 'aarch64-pc-windows-msvc' } else { 'x86_64-pc-windows-msvc' }
$workspaceTargetDir = if ($Arch -eq 'arm64') {
    Join-Path $repoRoot "target\$rustTarget\release"
} else {
    Join-Path $repoRoot 'target\release'
}

$vsCmakeBin = 'C:\Program Files (x86)\Microsoft Visual Studio\2022\BuildTools\Common7\IDE\CommonExtensions\Microsoft\CMake\CMake\bin'
if (-not (Get-Command cmake -ErrorAction SilentlyContinue) -and (Test-Path $vsCmakeBin)) {
    $env:PATH = "$vsCmakeBin;$env:PATH"
}

Write-Host "==> Building Windows Host binaries ($Arch / $rustTarget)..." -ForegroundColor Cyan
$hostBuildArgs = @(
    'build', '--release', '--locked',
    '-p', 'anyremote-windows-host',
    '-p', 'anyremote-windows-input-broker',
    '-p', 'anyremote-windows-text-service'
)
if ($Arch -eq 'arm64') {
    $hostBuildArgs += @('--target', $rustTarget)
}
Push-Location $repoRoot
try {
    & cargo @hostBuildArgs
    if ($LASTEXITCODE -ne 0) {
        throw "Failed to build Windows Host binaries (exit $LASTEXITCODE)."
    }
} finally {
    Pop-Location
}

$requiredHostFiles = @(
    'anyremote-windows-host.exe',
    'anyremote-windows-input-broker.exe',
    'anyremote-windows-text-service.exe',
    'anyremote_windows_text_tip.dll'
)

New-Item -ItemType Directory -Force -Path $bundleStageDir | Out-Null
Get-ChildItem -Path $bundleStageDir -Force -ErrorAction SilentlyContinue | Remove-Item -Force -Recurse
foreach ($file in $requiredHostFiles) {
    $src = Join-Path $workspaceTargetDir $file
    if (-not (Test-Path $src -PathType Leaf)) {
        throw "Expected host artifact missing: $src"
    }
    Copy-Item -Path $src -Destination (Join-Path $bundleStageDir $file) -Force
}
Write-Host "==> Staged 4 host binaries into $bundleStageDir" -ForegroundColor Green

if (-not $SkipFrontend) {
    Write-Host "==> Building Desktop frontend..." -ForegroundColor Cyan
    & pnpm --dir $desktopDir run build
    if ($LASTEXITCODE -ne 0) {
        throw "Frontend build failed (exit $LASTEXITCODE)."
    }
}

Write-Host "==> Building AnyRemote Desktop ($Arch)..." -ForegroundColor Cyan
Push-Location $desktopDir
try {
    if ($SkipInstaller) {
        $tauriArgs = @('exec', 'tauri', 'build', '--no-bundle')
        if ($Arch -eq 'arm64') {
            $tauriArgs += @('--target', $rustTarget)
        }
        $tauriArgs += @('--', '--locked')
        & pnpm @tauriArgs
    } else {
        $tauriArgs = @('exec', 'tauri', 'build', '--config', 'src-tauri/tauri.bundle.conf.json')
        if ($Arch -eq 'arm64') {
            $tauriArgs += @('--target', $rustTarget)
        }
        $tauriArgs += @('--', '--locked')
        & pnpm @tauriArgs
    }
    if ($LASTEXITCODE -ne 0) {
        throw "Desktop build failed (exit $LASTEXITCODE)."
    }
} finally {
    Pop-Location
}

$desktopReleaseDir = if ($Arch -eq 'arm64') {
    Join-Path $tauriDir "target\$rustTarget\release"
} else {
    Join-Path $tauriDir 'target\release'
}

$desktopExe = Join-Path $desktopReleaseDir 'anyremote-desktop.exe'
if (-not (Test-Path $desktopExe -PathType Leaf)) {
    throw "Expected desktop binary missing: $desktopExe"
}

Write-Host ""
Write-Host "Build complete ($Arch):" -ForegroundColor Green
Write-Host "  Desktop EXE : $desktopExe"
if (-not $SkipInstaller) {
    $nsisDir = Join-Path $desktopReleaseDir 'bundle\nsis'
    $installers = Get-ChildItem -Path $nsisDir -Filter '*.exe' -ErrorAction SilentlyContinue
    $sha256 = [System.Security.Cryptography.SHA256]::Create()
    try {
        foreach ($inst in $installers) {
            $stream = [System.IO.File]::OpenRead($inst.FullName)
            try {
                $hashBytes = $sha256.ComputeHash($stream)
            } finally {
                $stream.Dispose()
            }
            $hash = ([System.BitConverter]::ToString($hashBytes)).Replace('-', '')
            Write-Host "  Installer   : $($inst.FullName)"
            Write-Host "  SHA-256     : $hash"
        }
    } finally {
        $sha256.Dispose()
    }
}
