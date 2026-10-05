#Requires -Version 7.0
[CmdletBinding()]
param([string]$OutDirectory='target/remote-idd-v11', [ValidatePattern('^[a-fA-F0-9]{40}$')][string]$SignThumbprint,
 [ValidateRange(30,240)][int]$RefreshRate=120,
 [switch]$PhaseProbe,
 [Parameter(Mandatory)][ValidatePattern('^S-1-5-21-\d+-\d+-\d+-\d+$')][string]$LabUserSid)
$ErrorActionPreference='Stop'
$repo=Split-Path $PSScriptRoot -Parent
$wdk=Join-Path $repo 'artifacts/toolchains/wdk-26100.6584/package/c'
$sdk='C:\Program Files (x86)\Windows Kits\10'
$vc=(Get-ChildItem 'C:\Program Files (x86)\Microsoft Visual Studio\2022\BuildTools\VC\Tools\MSVC' -Directory|Sort-Object Name -Descending|Select-Object -First 1).FullName
$out=[IO.Path]::GetFullPath((Join-Path $repo $OutDirectory))
New-Item -ItemType Directory -Path $out -Force|Out-Null
$includes=@("$vc/include","$sdk/Include/10.0.26100.0/um","$sdk/Include/10.0.26100.0/shared","$sdk/Include/10.0.26100.0/ucrt","$sdk/Include/10.0.26100.0/winrt","$wdk/Include/wdf/umdf/2.25","$wdk/Include/10.0.26100.0/um/iddcx/1.4")
$libraries=@("$vc/lib/x64","$sdk/Lib/10.0.26100.0/um/x64","$sdk/Lib/10.0.26100.0/ucrt/x64","$wdk/Lib/wdf/umdf/x64/2.25","$wdk/Lib/10.0.26100.0/um/x64/iddcx/1.4")
$compile=@('/nologo','/c','/std:c++17','/W4','/WX','/EHsc','/MT','/O2','/DUNICODE','/D_UNICODE','/DUMDF_DRIVER','/DUMDF_USING_NTSTATUS','/DUMDF_VERSION_MAJOR=2','/DUMDF_VERSION_MINOR=25','/DIDDCX_VERSION_MAJOR=1','/DIDDCX_VERSION_MINOR=4','/D_WIN32_WINNT=0x0A00')
$compile+=@($includes|ForEach-Object {'/I'+$_})
$compile+=('/DANYREMOTE_REFRESH_RATE='+$RefreshRate)
if($PhaseProbe){$compile+='/DANYREMOTE_PHASE_PROBE'}
& "$vc/bin/Hostx64/x64/cl.exe" @compile (Join-Path $repo 'drivers/remote-idd/Driver.cpp') "/Fo$out/Driver.obj"
if($LASTEXITCODE -ne 0){throw 'Remote IDD compilation failed'}
$link=@('/nologo','/DLL','/MACHINE:X64','/SUBSYSTEM:WINDOWS','/DYNAMICBASE','/NXCOMPAT',"/OUT:$out/AnyRemoteLabIdd.dll","$out/Driver.obj")
$link+=@($libraries|ForEach-Object {'/LIBPATH:'+$_})
$link+=@('WdfDriverStubUm.lib','IddCxStub.lib','ntdll.lib','kernel32.lib','user32.lib','advapi32.lib','ole32.lib','dxgi.lib','d3d11.lib')
& "$vc/bin/Hostx64/x64/link.exe" @link
if($LASTEXITCODE -ne 0){throw 'Remote IDD linking failed'}
if($SignThumbprint) {
    & "$sdk/bin/10.0.26100.0/x64/signtool.exe" sign /s My /sha1 $SignThumbprint /fd SHA256 "$out/AnyRemoteLabIdd.dll"
    if($LASTEXITCODE -ne 0){throw 'Remote IDD signing failed'}
}
$inf=Get-Content (Join-Path $repo 'drivers/remote-idd/AnyRemoteLabIdd.inf') -Raw
if($PhaseProbe){$inf=$inf.Replace('0.13.0.0','0.14.0.0')}
[IO.File]::WriteAllText((Join-Path $out 'AnyRemoteLabIdd.inf'),$inf.Replace('__LAB_USER_SID__',$LabUserSid))
& "$wdk/bin/10.0.26100.0/x86/Inf2Cat.exe" "/driver:$out" '/os:10_GE_X64' /uselocaltime
if($LASTEXITCODE -ne 0){throw 'Remote IDD catalog validation failed'}
if($SignThumbprint) {
    & "$sdk/bin/10.0.26100.0/x64/signtool.exe" sign /s My /sha1 $SignThumbprint /fd SHA256 "$out/AnyRemoteLabIdd.cat"
    if($LASTEXITCODE -ne 0){throw 'Remote IDD catalog signing failed'}
}
Get-FileHash "$out/AnyRemoteLabIdd.dll"
