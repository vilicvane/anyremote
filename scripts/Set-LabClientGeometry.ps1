#Requires -Version 7.0
[CmdletBinding()]
param(
    [Parameter(Mandatory)][int] $ClientPid,
    [Parameter(Mandatory)][ValidatePattern('^[1-9][0-9]{2,3}x[1-9][0-9]{2,3}$')][string[]] $Sizes,
    [Parameter(Mandatory)][string] $Out
)
$ErrorActionPreference = 'Stop'
if (Test-Path -LiteralPath $Out) { throw 'Use a new result path.' }
$repo = Split-Path $PSScriptRoot -Parent
$expected = Join-Path $repo 'target\iteration8\debug\anyremote-app-client.exe'
$p = Get-Process -Id $ClientPid
if ($p.Path -ne $expected -or $p.MainWindowHandle -eq 0) { throw 'Visible lab client identity mismatch.' }
Add-Type @'
using System;
using System.Runtime.InteropServices;
public static class LabClientGeometry {
    [StructLayout(LayoutKind.Sequential)] public struct Rect { public int Left,Top,Right,Bottom; }
    [DllImport("user32.dll")] public static extern IntPtr SetThreadDpiAwarenessContext(IntPtr value);
    [DllImport("user32.dll")] public static extern uint GetDpiForWindow(IntPtr hwnd);
    [DllImport("user32.dll")] public static extern uint GetWindowThreadProcessId(IntPtr hwnd,out uint pid);
    [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr hwnd,out Rect rect);
    [DllImport("user32.dll")] public static extern bool GetClientRect(IntPtr hwnd,out Rect rect);
    [DllImport("user32.dll",SetLastError=true)] public static extern bool SetWindowPos(IntPtr hwnd,IntPtr insert,int x,int y,int cx,int cy,uint flags);
}
'@
$previous = [LabClientGeometry]::SetThreadDpiAwarenessContext([IntPtr](-4))
if ($previous -eq [IntPtr]::Zero) { throw 'PMv2 context failed.' }
try {
    $hwnd = $p.MainWindowHandle
    [uint32]$actual = 0
    $null = [LabClientGeometry]::GetWindowThreadProcessId($hwnd,[ref]$actual)
    if ($actual -ne $ClientPid) { throw 'Window owner changed.' }
    $rows = @()
    foreach ($size in $Sizes) {
        $dimensions = $size.Split('x') | ForEach-Object { [int]$_ }
        if (-not [LabClientGeometry]::SetWindowPos($hwnd,[IntPtr]::Zero,0,0,$dimensions[0],$dimensions[1],0x16)) { throw 'Resize failed.' }
        $outer = [LabClientGeometry+Rect]::new()
        $client = [LabClientGeometry+Rect]::new()
        if (-not [LabClientGeometry]::GetWindowRect($hwnd,[ref]$outer) -or -not [LabClientGeometry]::GetClientRect($hwnd,[ref]$client)) { throw 'Readback failed.' }
        $rows += @{requested=$size;outer=$outer;client=$client;dpi=[LabClientGeometry]::GetDpiForWindow($hwnd)}
    }
    @{pid=$ClientPid;hwnd=$hwnd.ToInt64();sizes=$rows;utc=[DateTime]::UtcNow.ToString('o')} | ConvertTo-Json -Depth 6 | Set-Content -LiteralPath $Out
} finally { $null = [LabClientGeometry]::SetThreadDpiAwarenessContext($previous) }
