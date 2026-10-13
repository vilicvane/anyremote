param([Parameter(Mandatory)][string]$Label, [switch]$Frames)
$ErrorActionPreference = 'Stop'
if ($Label -notmatch '^[a-z0-9-]+$') { throw 'Use a simple evidence label' }
$repo = Split-Path (Split-Path $PSScriptRoot -Parent) -Parent
$adb = "$env:LOCALAPPDATA/Android/Sdk/platform-tools/adb.exe"
$serial = 'emulator-5580'
$avdName = & $adb -s $serial emu avd name
if ($LASTEXITCODE -ne 0) { throw 'AVD identity query failed' }
if ($avdName[0].Trim() -ne 'AnyRemote_Android16_AOSP') { throw 'Wrong AVD' }
$state = Invoke-RestMethod http://127.0.0.1:28190/command -Method Post -Body '{"op":"status"}'
$destination = Join-Path $state.output $Label
if (Test-Path -LiteralPath $destination) { throw 'Evidence label already exists; use a new label' }
New-Item -ItemType Directory -Path $destination | Out-Null
$state | ConvertTo-Json -Depth 10 | Set-Content "$destination/streams.json"
foreach ($service in @('display', 'activity', 'window', 'input', 'power')) {
    & $adb -s $serial shell dumpsys $service 2>&1 | Set-Content "$destination/$service.txt"
    if ($LASTEXITCODE -ne 0) { throw "dumpsys failed: $service" }
}
foreach ($app in @('alpha', 'beta')) {
    & $adb -s $serial shell run-as "dev.anyremote.research.$app" cat files/events.jsonl 2>&1 | Set-Content "$destination/$app-events.jsonl"
    if ($LASTEXITCODE -ne 0) { throw "Fixture log read failed: $app" }
}
if ($Frames) {
    # Reset only each encoder, not its display or Activity. The new video session
    # gives a small independently decodable capture of the current scene.
    $before = $state
    foreach ($stream in $before.streams | Where-Object { -not $_.closed }) {
        Invoke-RestMethod http://127.0.0.1:28190/command -Method Post -Body (@{op='reset';name=$stream.name}|ConvertTo-Json -Compress) | Out-Null
    }
    $deadline = [DateTime]::UtcNow.AddSeconds(15)
    do {
        Start-Sleep -Milliseconds 100
        $state = Invoke-RestMethod http://127.0.0.1:28190/command -Method Post -Body '{"op":"status"}'
        $ready = $true
        foreach ($stream in $state.streams | Where-Object { -not $_.closed }) {
            $previous = $before.streams | Where-Object name -EQ $stream.name
            $session = $stream.sessions[-1]
            if ($stream.sessions.Count -le $previous.sessions.Count -or -not $session.configWritten -or -not $session.keyframeWritten) { $ready = $false }
        }
    } until ($ready -or [DateTime]::UtcNow -gt $deadline)
    if (-not $ready) { throw 'Video snapshot deadline exceeded' }
    $state | ConvertTo-Json -Depth 10 | Set-Content "$destination/streams.json"
    foreach ($stream in $state.streams | Where-Object { -not $_.closed }) {
        $capture = $stream.sessions[-1].file
        $raw = Join-Path $destination "$($stream.name).h264"
        Copy-Item (Join-Path $state.output $capture) $raw
        $linuxRaw = '/mnt/' + $raw.Substring(0, 1).ToLower() + $raw.Substring(2).Replace('\', '/')
        & wsl.exe -d Ubuntu -- ffmpeg -hide_banner -loglevel error -y -i $linuxRaw '-frames:v' 1 -update 1 "$linuxRaw.png"
        if ($LASTEXITCODE -ne 0) { throw "Decode failed: $capture" }
    }
}
Write-Output $destination
