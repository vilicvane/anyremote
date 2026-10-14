param(
    [Parameter(Mandatory)][string]$Binary,
    [Parameter(Mandatory)][string]$Identity,
    [string]$Connect = '100.69.55.84:59444',
    [Parameter(Mandatory)][int]$TargetPid,
    [Parameter(Mandatory)][uint64]$WindowId,
    [Parameter(Mandatory)][string]$OutputRoot,
    [ValidateRange(0,3600)][int]$Duration = 0
)
$ErrorActionPreference = 'Stop'
$videoBinary = (Resolve-Path -LiteralPath $Binary).Path
$videoIdentity = (Resolve-Path -LiteralPath $Identity).Path
$videoRun = Join-Path $OutputRoot ('video-' + (Get-Date -Format 'yyyyMMdd-HHmmss-fff'))
New-Item -ItemType Directory -Path $videoRun -ErrorAction Stop | Out-Null
Write-Host 'H.264 performance window: F6 = Claim, F8 = Activate, F7 = Release.'
Write-Host 'F5 reconnects after an error; reconnect does not claim control or activate the Mac app.'
Write-Host 'Focus loss releases control. This window tests raw keyboard/mouse, without native IME.'
Write-Host 'Viewer duration 0 does not override a separate host or native bridge expiry.'
Write-Host "Evidence: $videoRun"
& $videoBinary video --connect $Connect --identity $videoIdentity --pid $TargetPid --window-id $WindowId --output-dir $videoRun --duration $Duration 2>&1 | Tee-Object -FilePath (Join-Path $videoRun 'console.log')
if ($LASTEXITCODE -ne 0) { throw "Video viewer exited with code $LASTEXITCODE; inspect $videoRun" }
