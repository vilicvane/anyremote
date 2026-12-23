[CmdletBinding()]
param(
    [string]$PackageDirectory,
    [switch]$Uninstall,
    [switch]$CreateDiagnosticsDirectory
)
$ErrorActionPreference = 'Stop'

$principal = New-Object Security.Principal.WindowsPrincipal([Security.Principal.WindowsIdentity]::GetCurrent())
if (!$principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
    throw 'Administrator privileges are required to install or uninstall AnyRemote Console Display.'
}

Add-Type -TypeDefinition @"
using System;
using System.ComponentModel;
using System.Runtime.InteropServices;
using System.Text;

public static class AnyRemoteConsoleDisplayInstaller {
    private static readonly Guid ClassDisplay = new Guid("4D36E968-E325-11CE-BFC1-08002BE10318");
    private const uint DIGCF_PRESENT = 0x00000002;
    private const uint DICD_GENERATE_ID = 0x00000001;
    private const uint DIF_REGISTERDEVICE = 0x00000019;
    private const uint DIF_REMOVE = 0x00000005;
    private const uint SPDRP_HARDWAREID = 0x00000001;
    private const uint INSTALLFLAG_FORCE = 0x00000001;
    private const uint DI_REMOVEDEVICE_GLOBAL = 0x00000001;
    private const uint SUOI_FORCEDELETE = 0x00000001;

    [StructLayout(LayoutKind.Sequential)]
    private struct SP_DEVINFO_DATA {
        public uint cbSize;
        public Guid ClassGuid;
        public uint DevInst;
        public IntPtr Reserved;
    }

    [DllImport("setupapi.dll", SetLastError = true, CharSet = CharSet.Unicode)]
    private static extern IntPtr SetupDiCreateDeviceInfoList(ref Guid ClassGuid, IntPtr hwndParent);

    [DllImport("setupapi.dll", SetLastError = true, CharSet = CharSet.Unicode)]
    private static extern IntPtr SetupDiGetClassDevsW(ref Guid ClassGuid, string Enumerator, IntPtr hwndParent, uint Flags);

    [DllImport("setupapi.dll", SetLastError = true, CharSet = CharSet.Unicode)]
    private static extern bool SetupDiCreateDeviceInfoW(
        IntPtr DeviceInfoSet, string DeviceName, ref Guid ClassGuid,
        string DeviceDescription, IntPtr hwndParent, uint CreationFlags, ref SP_DEVINFO_DATA DeviceInfoData);

    [DllImport("setupapi.dll", SetLastError = true, CharSet = CharSet.Unicode)]
    private static extern bool SetupDiSetDeviceRegistryPropertyW(
        IntPtr DeviceInfoSet, ref SP_DEVINFO_DATA DeviceInfoData, uint Property, byte[] PropertyBuffer, uint PropertyBufferSize);

    [DllImport("setupapi.dll", SetLastError = true, CharSet = CharSet.Unicode)]
    private static extern bool SetupDiGetDeviceRegistryPropertyW(
        IntPtr DeviceInfoSet, ref SP_DEVINFO_DATA DeviceInfoData, uint Property, out uint PropertyRegDataType,
        byte[] PropertyBuffer, uint PropertyBufferSize, out uint RequiredSize);

    [DllImport("setupapi.dll", SetLastError = true)]
    private static extern bool SetupDiCallClassInstaller(uint InstallFunction, IntPtr DeviceInfoSet, ref SP_DEVINFO_DATA DeviceInfoData);

    [DllImport("setupapi.dll", SetLastError = true)]
    private static extern bool SetupDiEnumDeviceInfo(IntPtr DeviceInfoSet, uint MemberIndex, ref SP_DEVINFO_DATA DeviceInfoData);

    [DllImport("setupapi.dll", SetLastError = true)]
    private static extern bool SetupDiDestroyDeviceInfoList(IntPtr DeviceInfoSet);

    [DllImport("setupapi.dll", SetLastError = true, CharSet = CharSet.Unicode)]
    private static extern bool SetupCopyOEMInfW(
        string SourceInfFileName, string OEMSourceMediaLocation, uint OEMSourceMediaType,
        uint CopyStyle, StringBuilder DestinationInfFileName, uint DestinationInfFileNameSize,
        out uint RequiredSize, IntPtr DestinationInfFileNameComponent);

    [DllImport("setupapi.dll", SetLastError = true, CharSet = CharSet.Unicode)]
    private static extern bool SetupUninstallOEMInfW(string InfFileName, uint Flags, IntPtr Reserved);

    [DllImport("newdev.dll", SetLastError = true, CharSet = CharSet.Unicode)]
    private static extern bool UpdateDriverForPlugAndPlayDevicesW(
        IntPtr hwndParent, string HardwareId, string FullInfPath, uint InstallFlags, out bool bRebootRequired);

    [DllImport("newdev.dll", SetLastError = true)]
    private static extern bool DiUninstallDevice(
        IntPtr hwndParent, IntPtr DeviceInfoSet, ref SP_DEVINFO_DATA DeviceInfoData, uint Flags, out bool NeedReboot);

    private static bool HasHardwareId(IntPtr set, ref SP_DEVINFO_DATA dev, string expected) {
        uint regType, needed;
        byte[] buf = new byte[1024];
        if (!SetupDiGetDeviceRegistryPropertyW(set, ref dev, SPDRP_HARDWAREID, out regType, buf, (uint)buf.Length, out needed)) {
            return false;
        }
        string multi = Encoding.Unicode.GetString(buf, 0, (int)Math.Min(needed, (uint)buf.Length));
        foreach (string part in multi.Split('\0')) {
            if (part.Equals(expected, StringComparison.OrdinalIgnoreCase)) return true;
        }
        return false;
    }

    public static bool DeviceExists(string hardwareId) {
        Guid cls = ClassDisplay;
        IntPtr set = SetupDiGetClassDevsW(ref cls, "ROOT", IntPtr.Zero, 0);
        if (set == new IntPtr(-1)) return false;
        try {
            for (uint i = 0; ; ++i) {
                var dev = new SP_DEVINFO_DATA { cbSize = (uint)Marshal.SizeOf(typeof(SP_DEVINFO_DATA)) };
                if (!SetupDiEnumDeviceInfo(set, i, ref dev)) break;
                if (HasHardwareId(set, ref dev, hardwareId)) return true;
            }
            return false;
        } finally {
            SetupDiDestroyDeviceInfoList(set);
        }
    }

    public static string Install(string infPath, string hardwareId, out bool rebootRequired) {
        var dest = new StringBuilder(512);
        uint required;
        if (!SetupCopyOEMInfW(infPath, null, 1 /* SPOST_PATH */, 0, dest, (uint)dest.Capacity, out required, IntPtr.Zero)) {
            throw new Win32Exception(Marshal.GetLastWin32Error(), "SetupCopyOEMInfW failed");
        }
        if (!DeviceExists(hardwareId)) {
            Guid cls = ClassDisplay;
            IntPtr set = SetupDiCreateDeviceInfoList(ref cls, IntPtr.Zero);
            if (set == new IntPtr(-1)) {
                throw new Win32Exception(Marshal.GetLastWin32Error(), "SetupDiCreateDeviceInfoList failed");
            }
            try {
                var dev = new SP_DEVINFO_DATA { cbSize = (uint)Marshal.SizeOf(typeof(SP_DEVINFO_DATA)) };
                if (!SetupDiCreateDeviceInfoW(set, "Display", ref cls, "AnyRemote Console Display", IntPtr.Zero, DICD_GENERATE_ID, ref dev)) {
                    throw new Win32Exception(Marshal.GetLastWin32Error(), "SetupDiCreateDeviceInfoW failed");
                }
                byte[] hwidBytes = Encoding.Unicode.GetBytes(hardwareId + "\0\0");
                if (!SetupDiSetDeviceRegistryPropertyW(set, ref dev, SPDRP_HARDWAREID, hwidBytes, (uint)hwidBytes.Length)) {
                    throw new Win32Exception(Marshal.GetLastWin32Error(), "SetupDiSetDeviceRegistryPropertyW failed");
                }
                if (!SetupDiCallClassInstaller(DIF_REGISTERDEVICE, set, ref dev)) {
                    throw new Win32Exception(Marshal.GetLastWin32Error(), "SetupDiCallClassInstaller(DIF_REGISTERDEVICE) failed");
                }
            } finally {
                SetupDiDestroyDeviceInfoList(set);
            }
        }
        if (!UpdateDriverForPlugAndPlayDevicesW(IntPtr.Zero, hardwareId, infPath, INSTALLFLAG_FORCE, out rebootRequired)) {
            throw new Win32Exception(Marshal.GetLastWin32Error(), "UpdateDriverForPlugAndPlayDevicesW failed");
        }
        return dest.ToString();
    }

    public static int RemoveDevices(string hardwareId) {
        Guid cls = ClassDisplay;
        IntPtr set = SetupDiGetClassDevsW(ref cls, "ROOT", IntPtr.Zero, 0);
        if (set == new IntPtr(-1)) return 0;
        int removed = 0;
        try {
            for (uint i = 0; ; ++i) {
                var dev = new SP_DEVINFO_DATA { cbSize = (uint)Marshal.SizeOf(typeof(SP_DEVINFO_DATA)) };
                if (!SetupDiEnumDeviceInfo(set, i, ref dev)) break;
                if (HasHardwareId(set, ref dev, hardwareId)) {
                    bool reboot;
                    if (!DiUninstallDevice(IntPtr.Zero, set, ref dev, 0, out reboot)) {
                        SetupDiCallClassInstaller(DIF_REMOVE, set, ref dev);
                    }
                    ++removed;
                }
            }
        } finally {
            SetupDiDestroyDeviceInfoList(set);
        }
        return removed;
    }

    public static void RemoveOemInf(string oemInfName) {
        if (!SetupUninstallOEMInfW(oemInfName, SUOI_FORCEDELETE, IntPtr.Zero)) {
            throw new Win32Exception(Marshal.GetLastWin32Error(), "SetupUninstallOEMInfW failed");
        }
    }
}
"@

$hwid = 'AnyRemote_ConsoleDisplay'

if ($Uninstall) {
    $removed = [AnyRemoteConsoleDisplayInstaller]::RemoveDevices($hwid)
    $oemInfs = @()
    foreach ($infFile in Get-ChildItem (Join-Path $env:windir 'Inf') -Filter 'oem*.inf' -ErrorAction SilentlyContinue) {
        $text = Get-Content -LiteralPath $infFile.FullName -Raw -ErrorAction SilentlyContinue
        if ($text -and $text -match 'AnyRemote_ConsoleDisplay') {
            [AnyRemoteConsoleDisplayInstaller]::RemoveOemInf($infFile.Name)
            $oemInfs += $infFile.Name
        }
    }
    [ordered]@{ action = 'uninstall'; removed_devices = $removed; removed_infs = $oemInfs } | ConvertTo-Json -Depth 4
    return
}

if (!$PackageDirectory) {
    throw 'PackageDirectory is required when installing.'
}
$dir = (Resolve-Path -LiteralPath $PackageDirectory).Path
$manifest = Get-Content -LiteralPath (Join-Path $dir 'package.json') -Raw | ConvertFrom-Json
if ($manifest.hardware_id -cne $hwid) { throw 'Unexpected console display package identity.' }
foreach ($name in @('AnyRemoteConsoleDisplay.dll', 'AnyRemoteConsoleDisplay.inf', 'AnyRemoteConsoleDisplay.cat', 'THIRD-PARTY.txt')) {
    $path = Join-Path $dir $name
    if ((Get-FileHash -LiteralPath $path -Algorithm SHA256).Hash -cne $manifest.files.$name) {
        throw "Package hash mismatch: $name"
    }
}
if ($CreateDiagnosticsDirectory) {
    $diagDir = 'C:\ProgramData\AnyRemoteConsoleDisplay'
    New-Item -ItemType Directory -Path $diagDir -Force | Out-Null
    & icacls.exe $diagDir /grant '*S-1-5-19:(OI)(CI)M' | Out-Null
}
$inf = Join-Path $dir 'AnyRemoteConsoleDisplay.inf'
$reboot = $false
$published = [AnyRemoteConsoleDisplayInstaller]::Install($inf, $hwid, [ref]$reboot)
[ordered]@{
    action = 'install'
    hardware_id = $hwid
    published_inf = [IO.Path]::GetFileName($published)
    reboot_required = $reboot
} | ConvertTo-Json -Depth 4
