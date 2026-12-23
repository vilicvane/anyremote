[CmdletBinding()]
param(
    [string]$OutDirectory = 'target/windows-console-display',
    [string]$WdkRoot,
    [string]$SdkRoot = 'C:\Program Files (x86)\Windows Kits\10',
    [string]$SdkVersion = '10.0.26100.0',
    [string]$VcRoot,
    [ValidatePattern('^[a-fA-F0-9]{40}$')][string]$SignThumbprint
)
$ErrorActionPreference = 'Stop'
$repo = Split-Path $PSScriptRoot -Parent
if (!$WdkRoot) { $WdkRoot = Join-Path $repo 'artifacts\toolchains\wdk-26100.6584\package\c' }
if (!$VcRoot) {
    $VcRoot = (Get-ChildItem 'C:\Program Files (x86)\Microsoft Visual Studio\2022\BuildTools\VC\Tools\MSVC' -Directory |
        Sort-Object Name -Descending | Select-Object -First 1).FullName
}
$out = if ([IO.Path]::IsPathRooted($OutDirectory)) { $OutDirectory } else { Join-Path $repo $OutDirectory }
$out = [IO.Path]::GetFullPath($out)
$source = Join-Path $repo 'drivers\windows-console-display'
$includes = @(
    "$VcRoot\include",
    "$SdkRoot\Include\$SdkVersion\um",
    "$SdkRoot\Include\$SdkVersion\shared",
    "$SdkRoot\Include\$SdkVersion\ucrt",
    "$SdkRoot\Include\$SdkVersion\winrt",
    "$WdkRoot\Include\wdf\umdf\2.25",
    "$WdkRoot\Include\$SdkVersion\um\iddcx\1.4"
)
$libraries = @(
    "$VcRoot\lib\x64",
    "$SdkRoot\Lib\$SdkVersion\um\x64",
    "$SdkRoot\Lib\$SdkVersion\ucrt\x64",
    "$WdkRoot\Lib\wdf\umdf\x64\2.25",
    "$WdkRoot\Lib\$SdkVersion\um\x64\iddcx\1.4"
)
foreach ($path in $includes + $libraries) {
    if (!(Test-Path -LiteralPath $path -PathType Container)) { throw "Missing build dependency: $path" }
}
New-Item -ItemType Directory -Path $out -Force | Out-Null

$compile = @(
    '/nologo', '/c', '/std:c++17', '/W4', '/WX', '/EHsc', '/MT', '/O2', '/Zi',
    '/DUNICODE', '/D_UNICODE', '/DUMDF_DRIVER', '/DUMDF_USING_NTSTATUS',
    '/DUMDF_VERSION_MAJOR=2', '/DUMDF_VERSION_MINOR=25',
    '/DIDDCX_VERSION_MAJOR=1', '/DIDDCX_VERSION_MINOR=4', '/D_WIN32_WINNT=0x0A00'
)
$compile += @($includes | ForEach-Object { '/I' + $_ })
& "$VcRoot\bin\Hostx64\x64\cl.exe" @compile "$source\Driver.cpp" "/Fo$out\Driver.obj" "/Fd$out\compile.pdb"
if ($LASTEXITCODE -ne 0) { throw 'Console display compilation failed' }

$link = @(
    '/nologo', '/DLL', '/MACHINE:X64', '/SUBSYSTEM:WINDOWS', '/DYNAMICBASE', '/NXCOMPAT', '/DEBUG',
    "/PDB:$out\AnyRemoteConsoleDisplay.pdb", "/OUT:$out\AnyRemoteConsoleDisplay.dll", "$out\Driver.obj"
)
$link += @($libraries | ForEach-Object { '/LIBPATH:' + $_ })
$link += @(
    'WdfDriverStubUm.lib', 'IddCxStub.lib', 'ntdll.lib', 'kernel32.lib',
    'user32.lib', 'advapi32.lib', 'ole32.lib', 'dxgi.lib', 'd3d11.lib'
)
& "$VcRoot\bin\Hostx64\x64\link.exe" @link
if ($LASTEXITCODE -ne 0) { throw 'Console display linking failed' }

Copy-Item -LiteralPath "$source\AnyRemoteConsoleDisplay.inf" -Destination $out -Force
Copy-Item -LiteralPath "$source\THIRD-PARTY.txt" -Destination $out -Force

if ($SignThumbprint) {
    & "$SdkRoot\bin\$SdkVersion\x64\signtool.exe" sign /s My /sha1 $SignThumbprint /fd SHA256 "$out\AnyRemoteConsoleDisplay.dll"
    if ($LASTEXITCODE -ne 0) { throw 'Console display DLL signing failed' }
}

& "$WdkRoot\bin\$SdkVersion\x86\Inf2Cat.exe" "/driver:$out" '/os:10_GE_X64' /uselocaltime
if ($LASTEXITCODE -ne 0) { throw 'Console display catalog validation failed' }

if ($SignThumbprint) {
    & "$SdkRoot\bin\$SdkVersion\x64\signtool.exe" sign /s My /sha1 $SignThumbprint /fd SHA256 "$out\AnyRemoteConsoleDisplay.cat"
    if ($LASTEXITCODE -ne 0) { throw 'Console display catalog signing failed' }
}

$files = @('AnyRemoteConsoleDisplay.dll', 'AnyRemoteConsoleDisplay.inf', 'AnyRemoteConsoleDisplay.cat', 'THIRD-PARTY.txt')
$manifest = [ordered]@{ hardware_id = 'AnyRemote_ConsoleDisplay'; files = @{} }
foreach ($file in $files) {
    $manifest.files[$file] = (Get-FileHash -LiteralPath (Join-Path $out $file) -Algorithm SHA256).Hash
}
$json = $manifest | ConvertTo-Json -Depth 4
[IO.File]::WriteAllText((Join-Path $out 'package.json'), $json, [Text.UTF8Encoding]::new($false))
$json
