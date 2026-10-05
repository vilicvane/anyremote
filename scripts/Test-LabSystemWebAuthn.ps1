#Requires -Version 7.0
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$ProviderPath,
    [Parameter(Mandatory)][string]$ProbePath,
    [Parameter(Mandatory)][string]$Out
)
# Observe Windows' own WebAuthn redirection entry without a browser, credential
# operation, or manual WTS channel open. A callback is evidence of dispatch, not
# evidence that authentication has been forwarded successfully.
$ErrorActionPreference='Stop'
Set-StrictMode -Version Latest
. "$PSScriptRoot/LabEnvironment.ps1"
$null=Get-LabConfiguration
$repo=Split-Path $PSScriptRoot -Parent
$ProviderPath=(Resolve-Path -LiteralPath $ProviderPath).Path
$ProbePath=(Resolve-Path -LiteralPath $ProbePath).Path
if(Test-Path -LiteralPath $Out){throw 'Use a fresh evidence directory'}
$Out=(New-Item -ItemType Directory -Path $Out).FullName
$id=[Guid]::NewGuid().ToString('N')
$leaf="system-webauthn-$id.exe"
$guestExe="C:\AnyRemoteLab\$leaf"
Copy-Item -LiteralPath $ProbePath -Destination (Join-Path $repo "artifacts/lab-vm/exchange/files/$leaf")
$null=& "$PSScriptRoot/Invoke-LabVmRequest.ps1" -Action copyToGuest -Arguments @{hostFile=$leaf;guestPath=$guestExe}
function Invoke-NativeGuestProbe([string]$Label) {
    # The lab root is administrator-owned; the ordinary APP writes evidence to
    # its own temporary directory and returns only capability metadata.
    $probeScript=@'
$path=Join-Path $env:TEMP '__LEAF__'
& '__EXE__' --out $path
if($LASTEXITCODE -ne 0){throw "Native capability probe exited with $LASTEXITCODE"}
'@
    $probeScript=$probeScript.Replace('__LEAF__',"system-webauthn-$id-$Label.json").Replace('__EXE__',$guestExe)
    $probeOutput=& "$PSScriptRoot/Invoke-LabInteractiveTask.ps1" -Script $probeScript
    if(-not $probeOutput){throw "Empty native probe output: $Label"}
    $probeValue=$probeOutput|ConvertFrom-Json
    if($null -ne $probeValue.manual_channel_probe -or $probeValue.authentication_requested){throw 'Unexpected probe mode'}
    $probeValue|ConvertTo-Json -Depth 8|Set-Content -LiteralPath (Join-Path $Out "$Label.json")
    return $probeValue
}
function Read-ProviderCallbacks {
    $script=@'
$clsid='Registry::HKEY_LOCAL_MACHINE\SOFTWARE\Classes\CLSID\{81ff33ae-3817-461e-a535-2925bf119456}\InprocServer32'
$dll=(Get-Item -LiteralPath $clsid).GetValue('')
$stage=Split-Path $dll
if($stage -notmatch '^C:\\ProgramData\\AnyRemoteRdsProviderProbe-[0-9a-f]{32}$'){throw 'Unexpected provider stage'}
$events=@(Get-ChildItem -LiteralPath (Join-Path $stage logs) -Filter 'provider-events-*.jsonl' | ForEach-Object {
    Get-Content -LiteralPath $_.FullName|ForEach-Object {$_|ConvertFrom-Json}|Where-Object {$_.callback -eq 'Connection.CreateVirtualChannel.WebAuthN_Channel'}
})
@{stage=$stage;events=$events}|ConvertTo-Json -Depth 6 -Compress
'@
    $response=& "$PSScriptRoot/Invoke-LabVmRequest.ps1" -Action guestInvoke -Arguments @{script=$script}
    return ($response.output|ConvertFrom-Json)
}
& $ProbePath --out (Join-Path $Out 'host.json') | Out-Null
if($LASTEXITCODE -ne 0){throw 'Host native capability probe failed'}
$console=Invoke-NativeGuestProbe 'console-before'
$session=$null
try {
    $session=& "$PSScriptRoot/Start-LabSessionClient.ps1" -SessionOnly -ProviderPath $ProviderPath|ConvertFrom-Json
    $session|ConvertTo-Json -Depth 8|Set-Content -LiteralPath (Join-Path $Out 'session.json')
    $before=Read-ProviderCallbacks
    $remote=Invoke-NativeGuestProbe 'remote-native'
    $after=Read-ProviderCallbacks
    if($before.stage -ne $after.stage){throw 'Provider changed during observation'}
    $new=@($after.events|Select-Object -Skip @($before.events).Count)
    ConvertTo-Json -InputObject $new -Depth 6|Set-Content -LiteralPath (Join-Path $Out 'native-channel-callbacks.json')
    if($new.Count -eq 0){throw 'Native API did not reach the provider WebAuthn channel'}
    if($remote.session_id -ne $console.session_id -or $remote.console_session_id -eq $remote.session_id){throw 'Unexpected session handoff'}
    $result=@{
        native_api_dispatch_verified=$true
        browser_extension_used=$false
        manual_channel_open_used=$false
        authentication_requested=$false
        forwarding_complete=$false
        callback_count=$new.Count
        session_id=$remote.session_id
        provider_sha256=$session.provider_sha256
    }
} finally {
    if($session){
        $restore=& "$PSScriptRoot/Stop-LabSessionClient.ps1" -RunName $session.run|ConvertFrom-Json
        $restore|ConvertTo-Json -Depth 12|Set-Content -LiteralPath (Join-Path $Out 'restoration.json')
        if(-not $restore.success -or -not $restore.dll_restored -or @($restore.cleanup_errors).Count){throw 'Session restoration needs review'}
    }
}
$afterConsole=Invoke-NativeGuestProbe 'console-after'
if($afterConsole.console_session_id -ne $console.session_id){throw 'Original console session was not restored'}
$result.restoration_verified=$true
$result|ConvertTo-Json -Depth 8|Set-Content -LiteralPath (Join-Path $Out 'result.json')
$result|ConvertTo-Json -Depth 8
