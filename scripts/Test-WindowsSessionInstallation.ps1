#requires -Version 7.0
# Deterministic ACL regression checks. Native security descriptors are parsed,
# but no file/registry ACL, task, process or VM is created or modified.
[CmdletBinding()]
param()
$ErrorActionPreference = 'Stop'
. (Join-Path $PSScriptRoot 'WindowsSessionInstallation.ps1')

$root = [IO.Path]::GetPathRoot($PSScriptRoot)
$ancestor = Join-Path $root 'AnyRemoteAclProbe'
$parent = Join-Path $ancestor 'protected'
$inputPath = Join-Path $parent 'host.exe'
$trustedInstaller = ([Security.Principal.NTAccount]::new('NT SERVICE\TrustedInstaller')).Translate([Security.Principal.SecurityIdentifier]).Value
$private = 'O:SYG:SYD:P(A;;FA;;;SY)(A;;FA;;;BA)'
$script:descriptors = @{}
$script:visited = [Collections.Generic.List[string]]::new()

# Only these read operations are substituted. Production validation still
# parses each real binary descriptor, all ACEs and the complete ancestor chain.
function Get-SessionInstallerPath([string]$Path) { return [IO.Path]::GetFullPath($Path) }
function Get-Acl {
    [CmdletBinding()]
    param([string]$LiteralPath)
    if (!$script:descriptors.ContainsKey($LiteralPath)) { throw "Unexpected ACL path: $LiteralPath" }
    $script:visited.Add($LiteralPath)
    return $script:descriptors[$LiteralPath]
}
function Set-TestDescriptor([string]$Path, [string]$Sddl) {
    $acl = [Security.AccessControl.FileSecurity]::new()
    $acl.SetSecurityDescriptorSddlForm($Sddl)
    $script:descriptors[$Path] = $acl
}
function Reset-TestDescriptors {
    $script:descriptors.Clear()
    $script:visited.Clear()
    foreach ($path in @($inputPath, $parent, $ancestor, $root)) { Set-TestDescriptor $path $private }
}
function Assert-TestRejected([string]$Name, [string]$ExpectedPath) {
    $failure = $null
    try { Assert-SessionInstallerProtected $inputPath }
    catch { $failure = $_.Exception.Message }
    if (!$failure -or !$failure.Contains($ExpectedPath)) { throw "$Name did not reject the expected path: $failure" }
    Write-Output "PASS $Name"
}

Reset-TestDescriptors
# This-object create-files/create-directories is safe on an ancestor. A
# creator-owner inherited grant does not apply to the existing ancestor itself.
Set-TestDescriptor $ancestor "O:${trustedInstaller}G:SYD:(A;;FA;;;SY)(A;;FA;;;BA)(A;;0x6;;;BU)(A;OICIIO;FA;;;CO)"
Assert-SessionInstallerProtected $inputPath
if ($script:visited.Count -ne 4 -or $script:visited[-1] -ne $root) { throw 'Did not inspect every ancestor through the volume root.' }
Write-Output 'PASS protected input under standard create-only ancestor and TrustedInstaller owner'

foreach ($right in @('0x10000', '0x40', '0x40000', '0x80000', 'GW', 'GA')) {
    Reset-TestDescriptors
    Set-TestDescriptor $ancestor "O:SYG:SYD:(A;;FA;;;SY)(A;;FA;;;BA)(A;;${right};;;BU)"
    Assert-TestRejected "ancestor $right" $ancestor
}
Reset-TestDescriptors
Set-TestDescriptor $root 'O:SYG:SYD:(A;;FA;;;SY)(A;;FA;;;BA)(A;;0x10000;;;BU)'
Assert-TestRejected 'unsafe volume-root ancestor' $root

foreach ($right in @('0x2', '0x4', '0x10', '0x100', 'GW', 'GA')) {
    Reset-TestDescriptors
    Set-TestDescriptor $inputPath "O:SYG:SYD:P(A;;FA;;;SY)(A;;FA;;;BA)(A;;${right};;;BU)"
    Assert-TestRejected "input $right" $inputPath
}
Reset-TestDescriptors
Set-TestDescriptor $ancestor 'O:BUG:SYD:(A;;FA;;;SY)(A;;FA;;;BA)'
Assert-TestRejected 'untrusted ancestor owner' $ancestor
Reset-TestDescriptors
Set-TestDescriptor $inputPath 'O:SYG:SYD:(A;;FA;;;SY)(A;;FA;;;BA)'
Assert-TestRejected 'unprotected input DACL' $inputPath
Reset-TestDescriptors
Set-TestDescriptor $ancestor 'O:SYG:SYD:NO_ACCESS_CONTROL'
Assert-TestRejected 'null ancestor DACL' $ancestor
Reset-TestDescriptors
Set-TestDescriptor $ancestor 'O:SYG:SYD:(D;;GA;;;BU)(A;;GA;;;BU)(A;;FA;;;SY)(A;;FA;;;BA)'
Assert-TestRejected 'deny does not mask unsafe allow' $ancestor
Reset-TestDescriptors
Set-TestDescriptor $ancestor 'O:SYG:SYD:(OA;;GR;11111111-1111-1111-1111-111111111111;;BU)(A;;FA;;;SY)(A;;FA;;;BA)'
Assert-TestRejected 'unsupported object ACE' $ancestor
