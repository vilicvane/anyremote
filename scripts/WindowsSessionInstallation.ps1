# Shared helpers for the explicit component installers. Dot-sourcing has no side effects.
function Assert-SessionInstallerAdministrator {
    $identity = [Security.Principal.WindowsIdentity]::GetCurrent()
    $principal = [Security.Principal.WindowsPrincipal]::new($identity)
    if (!$principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
        throw 'Run this explicit installation command elevated.'
    }
}

function Get-SessionInstallerPath([string]$Path) {
    $full = [IO.Path]::GetFullPath($Path)
    $current = $full
    while ($current) {
        if (Test-Path -LiteralPath $current) {
            $item = Get-Item -LiteralPath $current -Force
            if ($item.Attributes -band [IO.FileAttributes]::ReparsePoint) { throw "Reparse point is not an installation path: $current" }
        }
        $parent = [IO.Path]::GetDirectoryName($current)
        if ($parent -eq $current) { break }
        $current = $parent
    }
    return $full
}

function Assert-SessionInstallerProtected([string]$Path) {
    $current = Get-SessionInstallerPath $Path
    $trustedInstaller = ([Security.Principal.NTAccount]::new('NT SERVICE\TrustedInstaller')).Translate([Security.Principal.SecurityIdentifier]).Value
    $leaf = $true
    while ($current) {
        $acl = Get-Acl -LiteralPath $current -ErrorAction Stop
        $raw = [Security.AccessControl.RawSecurityDescriptor]::new($acl.GetSecurityDescriptorBinaryForm(), 0)
        $trusted = @('S-1-5-18', 'S-1-5-32-544')
        if (!$leaf) { $trusted += $trustedInstaller }
        if ($null -eq $raw.Owner -or $raw.Owner.Value -notin $trusted) {
            throw "Installation path has an untrusted owner: $current"
        }
        if ($null -eq $raw.DiscretionaryAcl) { throw "Installation path must have a non-null DACL: $current" }
        if ($leaf -and !($raw.ControlFlags -band [Security.AccessControl.ControlFlags]::DiscretionaryAclProtected)) {
            throw "Installation input must have a protected DACL: $current"
        }
        # The input itself must not be writable. Ancestors may allow creating
        # new files/directories (the standard ProgramData policy), but nobody
        # untrusted may delete/rename an ancestor, replace its children or alter
        # its security. Include GENERIC_ALL as well as GENERIC_WRITE.
        $write = if ($leaf) { [uint32]0x500D0156 } else { [uint32]0x500D0040 }
        foreach ($ace in $raw.DiscretionaryAcl) {
            if ($ace.AceType -notin @([Security.AccessControl.AceType]::AccessAllowed, [Security.AccessControl.AceType]::AccessDenied)) {
                throw "Unsupported ACE in installation path DACL: $current"
            }
            # Inherit-only ACEs do not authorize changing this existing object.
            # Do not subtract deny ACEs from grants: conservatively reject any
            # unsafe allow, without relying on group expansion or ACE ordering.
            if ($ace.AceType -ne [Security.AccessControl.AceType]::AccessAllowed -or
                ($ace.AceFlags -band [Security.AccessControl.AceFlags]::InheritOnly)) { continue }
            $mask = [BitConverter]::ToUInt32([BitConverter]::GetBytes([int]$ace.AccessMask), 0)
            if (($mask -band $write) -and $ace.SecurityIdentifier.Value -notin $trusted) {
                throw "An unprivileged identity can replace or change the installation path: $current"
            }
        }
        $parent = [IO.Path]::GetDirectoryName($current)
        if ($parent -eq $current) { break }
        $current = $parent
        $leaf = $false
    }
}

function New-SessionInstallRecord([string]$Path, $Value) {
    $path = Get-SessionInstallerPath $Path
    Assert-SessionInstallerProtected (Split-Path $path -Parent)
    $bytes = [Text.UTF8Encoding]::new($false).GetBytes(($Value | ConvertTo-Json -Depth 8))
    $file = [IO.File]::Open($path, [IO.FileMode]::CreateNew, [IO.FileAccess]::Write, [IO.FileShare]::Read)
    try { $file.Write($bytes); $file.Flush($true) } finally { $file.Dispose() }
    $acl = [Security.AccessControl.FileSecurity]::new()
    $acl.SetSecurityDescriptorSddlForm('O:BAG:BAD:P(A;;FA;;;SY)(A;;FA;;;BA)')
    Set-Acl -LiteralPath $path -AclObject $acl
}

function Save-SessionInstallRecord([string]$Path, $Value) {
    [IO.File]::WriteAllText($Path, ($Value | ConvertTo-Json -Depth 8), [Text.UTF8Encoding]::new($false))
}

function Initialize-SessionInstallerNative {
    if ('AnyRemoteSessionInstallation' -as [type]) { return }
    Add-Type -TypeDefinition @'
using System;
using System.ComponentModel;
using System.Runtime.InteropServices;
using System.Text;
public static class AnyRemoteSessionInstallation {
    [StructLayout(LayoutKind.Sequential)] struct SECURITY_ATTRIBUTES { public int Length; public IntPtr Descriptor; public int Inherit; }
    [DllImport("advapi32.dll", CharSet=CharSet.Unicode, SetLastError=true)] static extern bool ConvertStringSecurityDescriptorToSecurityDescriptorW(string s, uint rev, out IntPtr descriptor, out uint bytes);
    [DllImport("advapi32.dll", CharSet=CharSet.Unicode)] static extern int RegCreateKeyExW(IntPtr root, string subkey, int reserved, string cls, uint options, uint access, ref SECURITY_ATTRIBUTES security, out IntPtr key, out uint disposition);
    [DllImport("advapi32.dll")] static extern int RegCloseKey(IntPtr key);
    [DllImport("kernel32.dll")] static extern IntPtr LocalFree(IntPtr pointer);
    [DllImport("setupapi.dll", CharSet=CharSet.Unicode, SetLastError=true)] static extern bool SetupCopyOEMInfW(string source, string location, uint media, uint flags, StringBuilder destination, uint capacity, out uint required, IntPtr component);
    [DllImport("setupapi.dll", CharSet=CharSet.Unicode, SetLastError=true)] static extern bool SetupUninstallOEMInfW(string inf, uint flags, IntPtr reserved);
    public static void CreateKey(string path, string sddl) {
        IntPtr descriptor; uint bytes;
        if (!ConvertStringSecurityDescriptorToSecurityDescriptorW(sddl,1,out descriptor,out bytes)) throw new Win32Exception();
        try {
            var security=new SECURITY_ATTRIBUTES { Length=Marshal.SizeOf<SECURITY_ATTRIBUTES>(), Descriptor=descriptor };
            IntPtr key; uint disposition;
            int error=RegCreateKeyExW(new IntPtr(unchecked((int)0x80000002)),path,0,null,0,0xF003F|0x100,ref security,out key,out disposition);
            if(error!=0) throw new Win32Exception(error);
            RegCloseKey(key);
            if(disposition!=1) throw new InvalidOperationException("Registry key already exists: "+path);
        } finally { LocalFree(descriptor); }
    }
    public static string StageDriver(string inf) {
        var path=new StringBuilder(32768); uint required;
        // NOOVERWRITE refuses to adopt an already installed driver package.
        if(!SetupCopyOEMInfW(inf,System.IO.Path.GetDirectoryName(inf),1,8,path,(uint)path.Capacity,out required,IntPtr.Zero)) throw new Win32Exception();
        return path.ToString();
    }
    public static void RemoveDriver(string publishedInf) {
        // No force: an existing device using this package blocks removal.
        if(!SetupUninstallOEMInfW(publishedInf,0,IntPtr.Zero)) throw new Win32Exception();
    }
}
'@
}
