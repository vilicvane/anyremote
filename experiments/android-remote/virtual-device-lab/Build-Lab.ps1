[CmdletBinding()]
param(
    [string]$SdkRoot = "$env:LOCALAPPDATA/Android/Sdk",
    [string]$JdkRoot = 'C:/Program Files/Android/Android Studio/jbr',
    [string]$OutputDirectory = [IO.Path]::GetFullPath("$PSScriptRoot/../../../artifacts/android-remote-20261013/virtual-device-build")
)
$ErrorActionPreference = 'Stop'
$buildTools = Join-Path $SdkRoot 'build-tools/36.0.0'
$androidJar = Join-Path $SdkRoot 'platforms/android-36/android.jar'
$java = Join-Path $JdkRoot 'bin/java.exe'
function Invoke-Checked([string]$Executable, [string[]]$Arguments) {
    & $Executable @Arguments
    if ($LASTEXITCODE -ne 0) { throw "$Executable exited with code $LASTEXITCODE" }
}
New-Item -ItemType Directory -Path $OutputDirectory -Force | Out-Null
$work = Join-Path $OutputDirectory ('work-' + [Guid]::NewGuid().ToString('N'))
$classes = Join-Path $work 'classes'
$dex = Join-Path $work 'dex'
New-Item -ItemType Directory -Path $classes, $dex -Force | Out-Null
$sources = @(Get-ChildItem -LiteralPath "$PSScriptRoot/src" -Recurse -Filter '*.java' | ForEach-Object FullName)
Invoke-Checked (Join-Path $JdkRoot 'bin/javac.exe') (@('-encoding', 'UTF-8', '-source', '8', '-target', '8',
    '-bootclasspath', "$androidJar;$buildTools/core-lambda-stubs.jar", '-d', $classes) + $sources)
$classesJar = Join-Path $work 'classes.jar'
Invoke-Checked (Join-Path $JdkRoot 'bin/jar.exe') @('--create', '--file', $classesJar, '-C', $classes, '.')
Invoke-Checked $java @('-cp', "$buildTools/lib/d8.jar", 'com.android.tools.r8.D8', '--lib', $androidJar,
    '--min-api', '36', '--output', $dex, $classesJar)
$key = Join-Path $OutputDirectory 'research-debug.p12'
if (-not (Test-Path -LiteralPath $key)) {
    Invoke-Checked (Join-Path $JdkRoot 'bin/keytool.exe') @('-genkeypair', '-keystore', $key, '-storetype', 'PKCS12',
        '-storepass', 'android', '-keypass', 'android', '-alias', 'androidresearch', '-keyalg', 'RSA',
        '-keysize', '2048', '-validity', '3650', '-dname', 'CN=AnyRemote VirtualDevice Research, O=Local Research, C=CN')
}
$unsigned = Join-Path $work 'unsigned.apk'
$aligned = Join-Path $work 'aligned.apk'
$apk = Join-Path $OutputDirectory 'anyremote-virtualdevice.apk'
Invoke-Checked "$buildTools/aapt2.exe" @('link', '-I', $androidJar, '--manifest', "$PSScriptRoot/AndroidManifest.xml", '-o', $unsigned)
Invoke-Checked (Join-Path $JdkRoot 'bin/jar.exe') @('--update', '--file', $unsigned, '-C', $dex, 'classes.dex')
Invoke-Checked "$buildTools/zipalign.exe" @('-f', '-p', '4', $unsigned, $aligned)
Invoke-Checked $java @('-jar', "$buildTools/lib/apksigner.jar", 'sign', '--ks', $key, '--ks-key-alias', 'androidresearch',
    '--ks-pass', 'pass:android', '--key-pass', 'pass:android', '--out', $apk, $aligned)
Invoke-Checked $java @('-jar', "$buildTools/lib/apksigner.jar", 'verify', '--verbose', $apk)
$result = [pscustomobject]@{ applicationId='dev.anyremote.research.virtualdevice'; apk=$apk; sha256=(Get-FileHash $apk).Hash }
$result | ConvertTo-Json | Set-Content (Join-Path $OutputDirectory 'build-result.json') -Encoding utf8
$result | Format-List
