[CmdletBinding()]
param(
    [string]$SdkRoot = "$env:LOCALAPPDATA/Android/Sdk",
    [string]$JdkRoot = 'C:/Program Files/Android/Android Studio/jbr',
    [string]$OutputDirectory = [IO.Path]::GetFullPath("$PSScriptRoot/../../../artifacts/android-remote-20261013/fixture-build")
)

$ErrorActionPreference = 'Stop'
$buildTools = Join-Path $SdkRoot 'build-tools/36.0.0'
$androidJar = Join-Path $SdkRoot 'platforms/android-36/android.jar'
$lambdaStubs = Join-Path $buildTools 'core-lambda-stubs.jar'
$java = Join-Path $JdkRoot 'bin/java.exe'
$javac = Join-Path $JdkRoot 'bin/javac.exe'
$jar = Join-Path $JdkRoot 'bin/jar.exe'
$keytool = Join-Path $JdkRoot 'bin/keytool.exe'
$d8 = Join-Path $buildTools 'lib/d8.jar'
$signer = Join-Path $buildTools 'lib/apksigner.jar'

function Invoke-Checked([string]$Executable, [string[]]$Arguments) {
    & $Executable @Arguments
    if ($LASTEXITCODE -ne 0) { throw "$Executable exited with code $LASTEXITCODE" }
}

New-Item -ItemType Directory -Path $OutputDirectory -Force | Out-Null
$work = Join-Path $OutputDirectory ('work-' + [Guid]::NewGuid().ToString('N'))
$classes = Join-Path $work 'classes'
$dex = Join-Path $work 'dex'
New-Item -ItemType Directory -Path $classes, $dex -Force | Out-Null
$sourceFiles = @(Get-ChildItem -LiteralPath "$PSScriptRoot/src" -Recurse -Filter '*.java' | ForEach-Object FullName)
Invoke-Checked $javac (@('-encoding', 'UTF-8', '-source', '8', '-target', '8', '-bootclasspath', "$androidJar;$lambdaStubs", '-d', $classes) + $sourceFiles)
$classesJar = Join-Path $work 'classes.jar'
Invoke-Checked $jar @('--create', '--file', $classesJar, '-C', $classes, '.')
Invoke-Checked $java @('-cp', $d8, 'com.android.tools.r8.D8', '--lib', $androidJar, '--min-api', '29', '--output', $dex, $classesJar)

$keystore = Join-Path $OutputDirectory 'research-debug.p12'
if (-not (Test-Path -LiteralPath $keystore)) {
    Invoke-Checked $keytool @('-genkeypair', '-keystore', $keystore, '-storetype', 'PKCS12', '-storepass', 'android',
        '-keypass', 'android', '-alias', 'androidresearch', '-keyalg', 'RSA', '-keysize', '2048',
        '-validity', '3650', '-dname', 'CN=AnyRemote Research, O=Local Research, C=CN')
}

$manifestTemplate = Get-Content -LiteralPath "$PSScriptRoot/AndroidManifest.xml.in" -Raw
$results = @()
foreach ($variant in @('alpha', 'beta')) {
    $variantWork = Join-Path $work $variant
    New-Item -ItemType Directory -Path $variantWork -Force | Out-Null
    $manifest = Join-Path $variantWork 'AndroidManifest.xml'
    $manifestTemplate.Replace('@APPLICATION_ID@', "dev.anyremote.research.$variant").Replace('@VARIANT@', $variant) |
        Set-Content -LiteralPath $manifest -Encoding utf8
    $unsigned = Join-Path $variantWork 'unsigned.apk'
    $aligned = Join-Path $variantWork 'aligned.apk'
    $apk = Join-Path $OutputDirectory "anyremote-$variant.apk"
    Invoke-Checked (Join-Path $buildTools 'aapt2.exe') @('link', '-I', $androidJar, '--manifest', $manifest, '-o', $unsigned)
    Invoke-Checked $jar @('--update', '--file', $unsigned, '-C', $dex, 'classes.dex')
    Invoke-Checked (Join-Path $buildTools 'zipalign.exe') @('-f', '-p', '4', $unsigned, $aligned)
    Invoke-Checked $java @('-jar', $signer, 'sign', '--ks', $keystore, '--ks-key-alias', 'androidresearch',
        '--ks-pass', 'pass:android', '--key-pass', 'pass:android', '--out', $apk, $aligned)
    Invoke-Checked $java @('-jar', $signer, 'verify', '--verbose', $apk)
    $results += [pscustomobject]@{ applicationId = "dev.anyremote.research.$variant"; apk = $apk; sha256 = (Get-FileHash -LiteralPath $apk -Algorithm SHA256).Hash }
}

$results | ConvertTo-Json | Set-Content -LiteralPath (Join-Path $OutputDirectory 'build-result.json') -Encoding utf8
$results | Format-Table -AutoSize
