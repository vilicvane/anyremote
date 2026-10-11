#Requires -Version 7.0
[CmdletBinding()]
param([Parameter(Mandatory)][string]$ExpectedDllSha256,[Parameter(Mandatory)][string]$RunName,[switch]$SessionHandoff,[switch]$Authenticate,[switch]$InteractiveDemo,[switch]$ControllerLifetime)
$ErrorActionPreference='Stop'
if($env:COMPUTERNAME -cne 'ANYREMOTE-LAB' -or $RunName -notmatch '^connection-v10-[a-z0-9-]+$'){throw 'Dedicated lab invocation only'}
$identity=[Security.Principal.WindowsIdentity]::GetCurrent()
if(-not [Security.Principal.WindowsPrincipal]::new($identity).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)){throw 'Elevated guest task required'}
if($ControllerLifetime -and -not $InteractiveDemo){throw 'Controller lifetime requires the interactive demo'}
$root='C:\AnyRemoteLab'
$source="$root\scripts\anyremote_rds_provider-v10.dll"
$target="$root\target\debug\anyremote_rds_provider.dll"
$backup="$root\scripts\provider-original-$RunName.dll"
$out="$root\artifacts\$RunName"
if((Get-FileHash $source).Hash -ne $ExpectedDllSha256 -or (Test-Path $backup) -or (Test-Path $out)){throw 'Source hash or unique output precondition failed'}
$originalHash=(Get-FileHash $target).Hash
$appBefore=$null
if($InteractiveDemo){
    # This lab runner owns an exclusive session transition. Save before attaching
    # the remote display, and restore only after the OS returns it to the console.
    Add-Type @'
using System;using System.ComponentModel;using System.Runtime.InteropServices;
public static class LabAppPlacement {
 [StructLayout(LayoutKind.Sequential)] public struct Point {public int X,Y;}
 [StructLayout(LayoutKind.Sequential)] public struct Rect {public int Left,Top,Right,Bottom;}
 [StructLayout(LayoutKind.Sequential)] public struct Placement {public uint Length,Flags,Show;public Point Min,Max;public Rect Normal;}
 public sealed class Snapshot {public long Hwnd;public uint Pid,Dpi;public Placement Placement;public Rect Window,Client;}
 [DllImport("user32.dll")] static extern IntPtr SetThreadDpiAwarenessContext(IntPtr value);
 [DllImport("user32.dll")] static extern uint GetWindowThreadProcessId(IntPtr hwnd,out uint pid);
 [DllImport("user32.dll")] static extern uint GetDpiForWindow(IntPtr hwnd);
 [DllImport("user32.dll",SetLastError=true)] static extern bool GetWindowPlacement(IntPtr hwnd,ref Placement value);
 [DllImport("user32.dll",SetLastError=true)] static extern bool SetWindowPlacement(IntPtr hwnd,ref Placement value);
 [DllImport("user32.dll",SetLastError=true)] static extern bool GetWindowRect(IntPtr hwnd,out Rect value);
 [DllImport("user32.dll",SetLastError=true)] static extern bool GetClientRect(IntPtr hwnd,out Rect value);
 [DllImport("user32.dll",SetLastError=true)] static extern bool SetWindowPos(IntPtr hwnd,IntPtr after,int x,int y,int w,int h,uint flags);
 [DllImport("kernel32.dll")] public static extern uint WTSGetActiveConsoleSessionId();
 public static Snapshot Read(long hwnd,uint expectedPid) {
  var previous=SetThreadDpiAwarenessContext(new IntPtr(-4));if(previous==IntPtr.Zero)throw new Win32Exception();
  try {var h=new IntPtr(hwnd);uint pid;GetWindowThreadProcessId(h,out pid);if(pid!=expectedPid)throw new Exception("APP identity changed");
   var s=new Snapshot{Hwnd=hwnd,Pid=pid,Dpi=GetDpiForWindow(h),Placement=new Placement{Length=(uint)Marshal.SizeOf(typeof(Placement))}};
   if(!GetWindowPlacement(h,ref s.Placement)||!GetWindowRect(h,out s.Window)||!GetClientRect(h,out s.Client))throw new Win32Exception();return s;
  }finally{SetThreadDpiAwarenessContext(previous);}
 }
 public static Snapshot Restore(Snapshot before) {
  // Validate identity before writing. A window hidden during the remote
  // session may keep its old DPI until its original visibility is restored.
  // Let Windows deliver the real DPI transition, then verify the result.
  Read(before.Hwnd,before.Pid);
  var previous=SetThreadDpiAwarenessContext(new IntPtr(-4));if(previous==IntPtr.Zero)throw new Win32Exception();
  try {var p=before.Placement;var h=new IntPtr(before.Hwnd);if(!SetWindowPlacement(h,ref p))throw new Win32Exception();
   // Windows can normalize a partly off-screen normal rectangle during a
   // topology change. Reapply its exact pre-session physical bounds once.
   if(p.Show!=3 && !SetWindowPos(h,IntPtr.Zero,before.Window.Left,before.Window.Top,before.Window.Right-before.Window.Left,before.Window.Bottom-before.Window.Top,0x14))throw new Win32Exception();
   var after=Read(before.Hwnd,before.Pid);if(!after.Window.Equals(before.Window)||!after.Client.Equals(before.Client)||after.Dpi!=before.Dpi||after.Placement.Show!=before.Placement.Show)throw new Exception("Console APP geometry restoration differs from baseline");return after;
  }finally{SetThreadDpiAwarenessContext(previous);}
 }
}
'@
    $fixture=Get-Content "$root\session-demo-v11\fixture.json" -Raw -Encoding UTF8|ConvertFrom-Json
    $app=Get-Process -Id $fixture.pid
    if($app.ProcessName -ne 'anyremote-text-fixture' -or $app.SessionId -ne [LabAppPlacement]::WTSGetActiveConsoleSessionId()){throw 'Fixture must belong to the original console session'}
    $appBefore=[LabAppPlacement]::Read($fixture.main_hwnd,$fixture.pid)
}
Copy-Item $target $backup
$reg=[Microsoft.Win32.RegistryKey]::OpenBaseKey('LocalMachine','Registry64')
$global=$reg.OpenSubKey('SYSTEM\CurrentControlSet\Control\Terminal Server',$true)
$rdp=$reg.OpenSubKey('SYSTEM\CurrentControlSet\Control\Terminal Server\WinStations\RDP-Tcp',$true)
$oldDeny=$global.GetValue('fDenyTSConnections')
$oldEnable=$rdp.GetValue('fEnableWinStation')
if($oldDeny -ne 1 -or $oldEnable -ne 1){throw 'Guest policy baseline changed'}
$result=@{run=$RunName;success=$false;error=$null;cleanup_errors=@();original_dll_sha256=$originalHash}
try {
    Copy-Item $source $target -Force
    $rdp.SetValue('fEnableWinStation',0,[Microsoft.Win32.RegistryValueKind]::DWord)
    $global.SetValue('fDenyTSConnections',0,[Microsoft.Win32.RegistryValueKind]::DWord)
    $rdp.Flush();$global.Flush()
    & "$root\scripts\Invoke-RdsProviderProbe-v11.ps1" -OutDirectory $out -ExpectedDllSha256 $ExpectedDllSha256 -UserConfirmedSequence -AllowTermServiceRestart -LabSuppressUmRdpServiceRestart -LabConnectionSequence -LabSessionHandoff:$SessionHandoff -LabAuthenticate:$Authenticate -LabInteractiveDemo:$InteractiveDemo -LabControllerLifetime:$ControllerLifetime
    $result.success=$true
} catch { $result.error=$_.Exception.ToString() }
finally {
    if($appBefore){
        try {
            if([LabAppPlacement]::WTSGetActiveConsoleSessionId() -ne $app.SessionId){throw 'APP session has not returned to console'}
            $result.app_observed_before_restore=[LabAppPlacement]::Read($appBefore.Hwnd,$appBefore.Pid)
            $appAfter=[LabAppPlacement]::Restore($appBefore)
            $result.app_restoration=@{before=$appBefore;after=$appAfter;verified=$true}
        }catch{$result.cleanup_errors+=$_.Exception.Message;$result.app_restoration=@{before=$appBefore;verified=$false}}
    }
    try {$global.SetValue('fDenyTSConnections',$oldDeny,[Microsoft.Win32.RegistryValueKind]::DWord);$global.Flush();$rdp.SetValue('fEnableWinStation',$oldEnable,[Microsoft.Win32.RegistryValueKind]::DWord);$rdp.Flush()} catch {$result.cleanup_errors+= $_.Exception.Message}
    try {if((Get-FileHash $backup).Hash -ne $originalHash){throw 'Backup hash differs'};Copy-Item $backup $target -Force;$result.dll_restored=((Get-FileHash $target).Hash -eq $originalHash)}catch{$result.cleanup_errors+=$_.Exception.Message}
    $result.global_deny=$global.GetValue('fDenyTSConnections');$result.rdp_listener_enabled=$rdp.GetValue('fEnableWinStation')
    $global.Dispose();$rdp.Dispose();$reg.Dispose()
    $result | ConvertTo-Json -Depth 8 | Set-Content "$root\artifacts\$RunName-wrapper.json"
}
if(-not $result.success -or $result.cleanup_errors.Count){exit 1}
