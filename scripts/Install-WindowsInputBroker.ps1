#Requires -Version 7.2
<#
.SYNOPSIS
Explicitly install one immutable High input helper in a protected directory.
.DESCRIPTION
Run locally elevated, with the exact intended binary hash. This command only
copies the helper and writes its installation record. It never starts the helper,
requests UAC, changes a service, or installs a remotely accessible endpoint.
Existing installations are not overwritten; use a fresh destination for upgrades.
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$Executable,
    [Parameter(Mandatory)][ValidatePattern('^[0-9a-fA-F]{64}$')][string]$ExpectedSha256,
    [string]$Destination = (Join-Path $env:ProgramFiles 'AnyRemote\InputBroker')
)
$ErrorActionPreference = 'Stop'
. "$PSScriptRoot/WindowsSessionInstallation.ps1"
Assert-SessionInstallerAdministrator
$source = Get-SessionInstallerPath $Executable
$destination = [IO.Path]::GetFullPath($Destination)
$name = 'anyremote-windows-input-broker.exe'
if ([IO.Path]::GetFileName($source) -cne $name) { throw "Expected helper filename: $name" }

function Assert-BrokerInstallationAncestor([string]$Path) {
    $current = Get-SessionInstallerPath $Path
    $trustedInstaller = ([Security.Principal.NTAccount]::new('NT SERVICE\TrustedInstaller')).Translate([Security.Principal.SecurityIdentifier]).Value
    $trusted = @('S-1-5-18', 'S-1-5-32-544', $trustedInstaller)
    while ($current) {
        $acl = Get-Acl -LiteralPath $current -ErrorAction Stop
        $raw = [Security.AccessControl.RawSecurityDescriptor]::new($acl.GetSecurityDescriptorBinaryForm(), 0)
        if ($null -eq $raw.Owner -or $raw.Owner.Value -notin $trusted -or $null -eq $raw.DiscretionaryAcl) {
            throw "Installation ancestor has an untrusted owner or null DACL: $current"
        }
        foreach ($ace in $raw.DiscretionaryAcl) {
            if ($ace.AceType -notin @([Security.AccessControl.AceType]::AccessAllowed, [Security.AccessControl.AceType]::AccessDenied)) {
                throw "Unsupported installation ancestor ACE: $current"
            }
            if ($ace.AceType -ne [Security.AccessControl.AceType]::AccessAllowed -or
                ($ace.AceFlags -band [Security.AccessControl.AceFlags]::InheritOnly)) { continue }
            $mask = [BitConverter]::ToUInt32([BitConverter]::GetBytes([int]$ace.AccessMask), 0)
            # Existing ancestors cannot be renamed, replaced or have children
            # deleted by an untrusted identity. CREATE_NEW below rejects races
            # with creation of a new child; it never adopts an existing one.
            if (($mask -band [uint32]0x500D0040) -and $ace.SecurityIdentifier.Value -notin $trusted) {
                throw "An unprivileged identity can replace an installation ancestor: $current"
            }
        }
        $parent = [IO.Path]::GetDirectoryName($current)
        if ($parent -eq $current) { break }
        $current = $parent
    }
}

function Assert-BrokerInstallationLease($Lease, [bool]$Executable) {
    $trustedInstaller = 'S-1-5-80-956008885-3418522649-1831038044-1853292631-2271478464'
    for ($index = 0; $index -lt $Lease.Descriptors.Count; $index++) {
        $raw = [Security.AccessControl.RawSecurityDescriptor]::new($Lease.Descriptors[$index])
        $trusted = @('S-1-5-18', 'S-1-5-32-544')
        if ($index -ne 0) { $trusted += $trustedInstaller }
        if ($null -eq $raw.Owner -or $raw.Owner.Value -notin $trusted -or $null -eq $raw.DiscretionaryAcl -or
            ($index -eq 0 -and -not ($raw.ControlFlags -band [Security.AccessControl.ControlFlags]::DiscretionaryAclProtected))) {
            throw 'Retained installation object has an unsafe owner or DACL.'
        }
        $strong = $index -eq 0 -or ($Executable -and $index -eq 1)
        $writes = if ($strong) { [uint32]0x500D0156 } else { [uint32]0x500D0040 }
        foreach ($ace in $raw.DiscretionaryAcl) {
            if ($ace.AceType -notin @([Security.AccessControl.AceType]::AccessAllowed, [Security.AccessControl.AceType]::AccessDenied)) {
                throw 'Unsupported retained installation ACE.'
            }
            if ($ace.AceType -ne [Security.AccessControl.AceType]::AccessAllowed -or
                ($ace.AceFlags -band [Security.AccessControl.AceFlags]::InheritOnly)) { continue }
            $mask = [BitConverter]::ToUInt32([BitConverter]::GetBytes([int]$ace.AccessMask), 0)
            if (($mask -band $writes) -and $ace.SecurityIdentifier.Value -notin $trusted) {
                throw 'Untrusted writer or adjacent-file creator in retained helper installation.'
            }
        }
    }
}

if (-not ('AnyRemoteInputBrokerInstallation' -as [type])) {
    Add-Type -TypeDefinition @'
using System;
using System.ComponentModel;
using System.Collections.Generic;
using System.IO;
using System.Runtime.InteropServices;
using System.Text;
using System.Text.RegularExpressions;
using Microsoft.Win32.SafeHandles;
public static class AnyRemoteInputBrokerInstallation {
    [StructLayout(LayoutKind.Sequential)] struct SECURITY_ATTRIBUTES { public int Length; public IntPtr Descriptor; public int Inherit; }
    [DllImport("advapi32.dll", CharSet=CharSet.Unicode, SetLastError=true)] static extern bool ConvertStringSecurityDescriptorToSecurityDescriptorW(string text, uint revision, out IntPtr descriptor, out uint bytes);
    [DllImport("kernel32.dll", CharSet=CharSet.Unicode, SetLastError=true)] static extern bool CreateDirectoryW(string path, ref SECURITY_ATTRIBUTES attributes);
    [DllImport("kernel32.dll", CharSet=CharSet.Unicode, SetLastError=true)] static extern SafeFileHandle CreateFileW(string path, uint access, uint share, ref SECURITY_ATTRIBUTES attributes, uint disposition, uint flags, IntPtr template);
    [DllImport("kernel32.dll", CharSet=CharSet.Unicode)] static extern uint GetDriveTypeW(string root);
    [DllImport("kernel32.dll", CharSet=CharSet.Unicode, SetLastError=true)] static extern uint QueryDosDeviceW(string device, StringBuilder target, int length);
    [DllImport("kernel32.dll", CharSet=CharSet.Unicode, SetLastError=true)] static extern uint GetFinalPathNameByHandleW(SafeFileHandle file, StringBuilder path, uint length, uint flags);
    [StructLayout(LayoutKind.Sequential)] struct Attributes { public uint Flags, Tag; }
    [DllImport("kernel32.dll", SetLastError=true)] static extern bool GetFileInformationByHandleEx(SafeFileHandle file, int info, out Attributes attributes, uint length);
    [DllImport("advapi32.dll")] static extern uint GetSecurityInfo(SafeFileHandle file, int kind, uint fields, IntPtr owner, IntPtr group, IntPtr dacl, IntPtr sacl, out IntPtr descriptor);
    [DllImport("advapi32.dll", CharSet=CharSet.Unicode, SetLastError=true)] static extern bool ConvertSecurityDescriptorToStringSecurityDescriptorW(IntPtr descriptor, uint revision, uint fields, out IntPtr text, out uint length);
    [DllImport("kernel32.dll")] static extern IntPtr LocalFree(IntPtr pointer);
    public sealed class RetainedTree : IDisposable {
        readonly List<SafeFileHandle> handles = new List<SafeFileHandle>();
        public List<string> NativePaths { get; private set; } = new List<string>();
        public List<string> Descriptors { get; private set; } = new List<string>();
        public RetainedTree(string path, bool file) {
            try {
                RequireLocalFixedVolume(path);
                for(string current=path; !String.IsNullOrEmpty(current); current=Path.GetDirectoryName(current)) {
                    var attributes = new SECURITY_ATTRIBUTES { Length=Marshal.SizeOf<SECURITY_ATTRIBUTES>() };
                    var handle=CreateFileW(current,0x20080,3,ref attributes,3,0x02200000,IntPtr.Zero);
                    if(handle.IsInvalid){int error=Marshal.GetLastWin32Error();handle.Dispose();throw new Win32Exception(error);}
                    handles.Add(handle);
                    Attributes info;if(!GetFileInformationByHandleEx(handle,9,out info,8))throw new Win32Exception();
                    if((info.Flags&0x400)!=0 || (handles.Count==1 && ((info.Flags&0x10)==0)!=file))throw new InvalidOperationException("Unexpected installation object type or reparse point.");
                    var native=new StringBuilder(32768);uint count=GetFinalPathNameByHandleW(handle,native,(uint)native.Capacity,2);
                    if(count==0||count>=native.Capacity)throw new Win32Exception();
                    NativePaths.Add(native.ToString().TrimEnd('\\'));
                    IntPtr descriptor=IntPtr.Zero,text=IntPtr.Zero;
                    try {
                        uint error=GetSecurityInfo(handle,1,7,IntPtr.Zero,IntPtr.Zero,IntPtr.Zero,IntPtr.Zero,out descriptor);if(error!=0)throw new Win32Exception((int)error);
                        uint length;if(!ConvertSecurityDescriptorToStringSecurityDescriptorW(descriptor,1,7,out text,out length))throw new Win32Exception();
                        Descriptors.Add(Marshal.PtrToStringUni(text));
                    } finally {if(text!=IntPtr.Zero)LocalFree(text);if(descriptor!=IntPtr.Zero)LocalFree(descriptor);}
                }
                ValidateNativeChain(NativePaths.ToArray());
            } catch {Dispose();throw;}
        }
        public void Dispose(){foreach(var handle in handles)handle.Dispose();handles.Clear();}
    }
    public static void ValidateNativeChain(string[] names) {
        if(names.Length==0)throw new InvalidOperationException("Missing retained leaf.");
        string expected=names[0].TrimEnd('\\');var match=Regex.Match(expected,@"^\\Device\\HarddiskVolume[0-9]+(?=\\|$)");
        if(!match.Success)throw new InvalidOperationException("Unsupported native installation volume.");
        string device=match.Value;
        for(int i=0;i<names.Length;i++) {
            if(!String.Equals(names[i].TrimEnd('\\'),expected,StringComparison.OrdinalIgnoreCase))throw new InvalidOperationException("Retained handle is not the original leaf's ancestor.");
            if(expected==device){if(i+1!=names.Length)throw new InvalidOperationException("Unexpected ancestor above volume.");return;}
            int separator=expected.LastIndexOf('\\');if(separator<0)throw new InvalidOperationException("Missing native parent.");expected=expected.Substring(0,separator);
        }
        throw new InvalidOperationException("Retained chain does not reach the original volume.");
    }
    public static void RequireLocalFixedVolume(string path) {
        var match=Regex.Match(path,@"^(?:\\\\\?\\)?([A-Za-z]):\\");
        if(!match.Success) throw new InvalidOperationException("UNC/device/volume-alias installation paths are unsupported.");
        string drive=match.Groups[1].Value+":";
        if(GetDriveTypeW(drive+"\\")!=3) throw new InvalidOperationException("Installation must use a local fixed disk.");
        var target=new StringBuilder(32768);
        if(QueryDosDeviceW(drive,target,target.Capacity)==0) throw new Win32Exception();
        if(!Regex.IsMatch(target.ToString(),@"^\\Device\\HarddiskVolume[0-9]+$")) throw new InvalidOperationException("SUBST/redirected/unknown installation drive is unsupported.");
    }
    public static void CreateProtectedDirectory(string path) {
        IntPtr descriptor; uint bytes;
        if (!ConvertStringSecurityDescriptorToSecurityDescriptorW("O:BAG:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;GRGX;;;BU)", 1, out descriptor, out bytes)) throw new Win32Exception();
        try {
            var attributes = new SECURITY_ATTRIBUTES { Length=Marshal.SizeOf<SECURITY_ATTRIBUTES>(), Descriptor=descriptor };
            if (!CreateDirectoryW(path, ref attributes)) throw new Win32Exception();
        } finally { LocalFree(descriptor); }
    }
    public static FileStream CreateProtectedFile(string path) {
        IntPtr descriptor; uint bytes;
        if (!ConvertStringSecurityDescriptorToSecurityDescriptorW("O:BAG:BAD:P(A;;FA;;;SY)(A;;FA;;;BA)(A;;GRGX;;;BU)", 1, out descriptor, out bytes)) throw new Win32Exception();
        try {
            var attributes = new SECURITY_ATTRIBUTES { Length=Marshal.SizeOf<SECURITY_ATTRIBUTES>(), Descriptor=descriptor };
            var handle = CreateFileW(path, 0x40000000, 1, ref attributes, 1, 0x80, IntPtr.Zero);
            if (handle.IsInvalid) { int error=Marshal.GetLastWin32Error(); handle.Dispose(); throw new Win32Exception(error); }
            try { return new FileStream(handle, FileAccess.Write); } catch { handle.Dispose(); throw; }
        } finally { LocalFree(descriptor); }
    }
}
'@
}

[AnyRemoteInputBrokerInstallation]::RequireLocalFixedVolume($destination)
$destination = Get-SessionInstallerPath $destination
if (Test-Path -LiteralPath $destination) { throw 'Use a fresh installation directory; existing files are never adopted or overwritten.' }

# Hold the selected source against writes/deletion for the complete hash/copy.
# A user-writable build output is only an installer input, never a launch path.
$inputFile = [IO.File]::Open($source, [IO.FileMode]::Open, [IO.FileAccess]::Read, [IO.FileShare]::Read)
$installationLeases = [Collections.Generic.List[IDisposable]]::new()
try {
    $hash = [Convert]::ToHexString([Security.Cryptography.SHA256]::HashData($inputFile))
    if ($hash -cne $ExpectedSha256.ToUpperInvariant()) { throw 'Selected helper hash differs from the explicit expected binary.' }
    $inputFile.Position = 0
    $missing = [Collections.Generic.List[string]]::new()
    $ancestor = $destination
    while (-not (Test-Path -LiteralPath $ancestor)) {
        $missing.Add($ancestor)
        $parent = [IO.Path]::GetDirectoryName($ancestor)
        if (-not $parent -or $parent -eq $ancestor) { throw 'No existing installation ancestor.' }
        $ancestor = $parent
    }
    Assert-BrokerInstallationAncestor $ancestor
    for ($index = $missing.Count - 1; $index -ge 0; $index--) {
        [AnyRemoteInputBrokerInstallation]::CreateProtectedDirectory($missing[$index])
        $directoryLease = [AnyRemoteInputBrokerInstallation+RetainedTree]::new($missing[$index], $false)
        $installationLeases.Add($directoryLease)
        Assert-BrokerInstallationLease $directoryLease $false
    }
    $installed = Join-Path $destination $name
    $output = [AnyRemoteInputBrokerInstallation]::CreateProtectedFile($installed)
    try { $inputFile.CopyTo($output); $output.Flush($true) } finally { $output.Dispose() }
    $executableLease = [AnyRemoteInputBrokerInstallation+RetainedTree]::new($installed, $true)
    $installationLeases.Add($executableLease)
    Assert-BrokerInstallationLease $executableLease $true
    if ((Get-FileHash -LiteralPath $installed).Hash -cne $hash) { throw 'Installed copy hash mismatch.' }
    $record = [ordered]@{
        component = 'anyremote-windows-input-broker'
        executable = $installed
        sha256 = $hash
        installed_utc = [DateTime]::UtcNow.ToString('O')
        desktop = 'WinSta0\Default'
        deployment = 'linked-token administrator with explicit local authorization'
        started = $false
    }
    New-SessionInstallRecord (Join-Path $destination 'installation.json') $record
    $record | ConvertTo-Json -Depth 4
} finally {
    foreach ($lease in $installationLeases) { $lease.Dispose() }
    $inputFile.Dispose()
}
