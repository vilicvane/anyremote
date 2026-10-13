[CmdletBinding()]
param(
    [string]$SdkRoot = "$env:LOCALAPPDATA/Android/Sdk",
    [string]$JdkRoot = 'C:/Program Files/Android/Android Studio/jbr',
    [string]$OutputDirectory = [IO.Path]::GetFullPath("$PSScriptRoot/../../../artifacts/android-remote-20261013/remote-build")
)

$ErrorActionPreference = 'Stop'
$buildTools = Join-Path $SdkRoot 'build-tools/36.0.0'
$androidJar = Join-Path $SdkRoot 'platforms/android-36/android.jar'
$lambdaStubs = Join-Path $buildTools 'core-lambda-stubs.jar'
$java = Join-Path $JdkRoot 'bin/java.exe'
$javac = Join-Path $JdkRoot 'bin/javac.exe'
$jar = Join-Path $JdkRoot 'bin/jar.exe'
$keytool = Join-Path $JdkRoot 'bin/keytool.exe'
$aapt2 = Join-Path $buildTools 'aapt2.exe'
$signer = Join-Path $buildTools 'lib/apksigner.jar'

function Invoke-Checked([string]$Executable, [string[]]$Arguments) {
    & $Executable @Arguments
    if ($LASTEXITCODE -ne 0) { throw "$Executable exited with code $LASTEXITCODE" }
}

New-Item -ItemType Directory -Path $OutputDirectory -Force | Out-Null
$work = Join-Path $OutputDirectory ('work-' + [Guid]::NewGuid().ToString('N'))
$classes = Join-Path $work 'classes'
$dex = Join-Path $work 'dex'
$generated = Join-Path $work 'generated'
New-Item -ItemType Directory -Path $classes, $dex, $generated -Force | Out-Null
$compiled = Join-Path $work 'resources.zip'
Invoke-Checked $aapt2 @('compile', '--dir', "$PSScriptRoot/res", '-o', $compiled)
$unsigned = Join-Path $work 'unsigned.apk'
Invoke-Checked $aapt2 @('link', '-I', $androidJar, '--manifest', "$PSScriptRoot/AndroidManifest.xml",
    '--java', $generated, '-o', $unsigned, $compiled)
$sources = @(Get-ChildItem -LiteralPath "$PSScriptRoot/src", $generated -Recurse -Filter '*.java' | ForEach-Object FullName)
Invoke-Checked $javac (@('-encoding', 'UTF-8', '-source', '8', '-target', '8', '-bootclasspath', "$androidJar;$lambdaStubs", '-d', $classes) + $sources)
$classesJar = Join-Path $work 'classes.jar'
Invoke-Checked $jar @('--create', '--file', $classesJar, '-C', $classes, '.')
Invoke-Checked $java @('-cp', (Join-Path $buildTools 'lib/d8.jar'), 'com.android.tools.r8.D8', '--lib', $androidJar,
    '--min-api', '33', '--output', $dex, $classesJar)
Invoke-Checked $jar @('--update', '--file', $unsigned, '-C', $dex, 'classes.dex')
$aligned = Join-Path $work 'aligned.apk'
Invoke-Checked (Join-Path $buildTools 'zipalign.exe') @('-f', '-p', '4', $unsigned, $aligned)
$keystore = Join-Path $OutputDirectory 'research-debug.p12'
if (-not (Test-Path -LiteralPath $keystore)) {
    Invoke-Checked $keytool @('-genkeypair', '-keystore', $keystore, '-storetype', 'PKCS12', '-storepass', 'android',
        '-keypass', 'android', '-alias', 'androidresearch', '-keyalg', 'RSA', '-keysize', '2048',
        '-validity', '3650', '-dname', 'CN=AnyRemote Ordinary Research, O=Local Research, C=CN')
}
$apk = Join-Path $OutputDirectory 'anyremote-remote.apk'
Invoke-Checked $java @('-jar', $signer, 'sign', '--ks', $keystore, '--ks-key-alias', 'androidresearch',
    '--ks-pass', 'pass:android', '--key-pass', 'pass:android', '--out', $apk, $aligned)
Invoke-Checked $java @('-jar', $signer, 'verify', '--verbose', $apk)
$result = [pscustomobject]@{ applicationId = 'dev.anyremote.research.remote'; apk = $apk;
    sha256 = (Get-FileHash -LiteralPath $apk -Algorithm SHA256).Hash; minSdk = 33; targetSdk = 36 }
$result | ConvertTo-Json | Set-Content -LiteralPath (Join-Path $OutputDirectory 'build-result.json') -Encoding utf8
$result | Format-List
