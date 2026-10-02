[CmdletBinding()]
param([string]$FixtureState = 'C:\AnyRemoteLab\session-demo-v11\fixture.json')
$ErrorActionPreference='Stop'
if($env:COMPUTERNAME -cne 'ANYREMOTE-LAB'){throw 'Dedicated lab VM only'}
Add-Type @'
using System;using System.ComponentModel;using System.Runtime.InteropServices;
public static class LabSessionState {
 [DllImport("wtsapi32.dll",CharSet=CharSet.Unicode,SetLastError=true)] static extern bool WTSQuerySessionInformationW(IntPtr server,uint session,int info,out IntPtr buffer,out uint bytes);
 [DllImport("wtsapi32.dll")] static extern void WTSFreeMemory(IntPtr buffer);
 [DllImport("kernel32.dll")] public static extern uint WTSGetActiveConsoleSessionId();
 // WTSINFOEXW level 1 prefix: its union is aligned to 8 bytes on x64.
 [StructLayout(LayoutKind.Explicit)] public struct Info {
  [FieldOffset(0)] public uint Level;
  [FieldOffset(8)] public uint SessionId;
  [FieldOffset(12)] public int State;
  [FieldOffset(16)] public int Flags;
 }
 public static Info Read(uint session) {
  IntPtr p;uint n;if(!WTSQuerySessionInformationW(IntPtr.Zero,session,25,out p,out n))throw new Win32Exception();
  try{if(n<20)throw new Exception("Short WTSINFOEX");var v=(Info)Marshal.PtrToStructure(p,typeof(Info));if(v.Level!=1||v.SessionId!=session)throw new Exception("Unexpected WTSINFOEX");return v;}finally{WTSFreeMemory(p);}
 }
 public static string Name(uint session) {
  IntPtr p;uint n;if(!WTSQuerySessionInformationW(IntPtr.Zero,session,6,out p,out n))throw new Win32Exception();
  try{return Marshal.PtrToStringUni(p);}finally{WTSFreeMemory(p);}
 }
 public static ushort Protocol(uint session) {
  IntPtr p;uint n;if(!WTSQuerySessionInformationW(IntPtr.Zero,session,16,out p,out n))throw new Win32Exception();
  try{if(n<2)throw new Exception("Short protocol");return (ushort)Marshal.ReadInt16(p);}finally{WTSFreeMemory(p);}
 }
}
'@
$fixture=Get-Content $FixtureState -Encoding UTF8 -Raw|ConvertFrom-Json
$p=Get-Process -Id $fixture.pid
if($p.ProcessName -ne 'anyremote-text-fixture'){throw 'Unexpected APP process'}
$info=[LabSessionState]::Read($p.SessionId)
@{
    utc=[DateTime]::UtcNow.ToString('o');app_pid=$p.Id;app_hwnd=$fixture.main_hwnd;session_id=$p.SessionId
    console_session_id=[LabSessionState]::WTSGetActiveConsoleSessionId();session_name=[LabSessionState]::Name($p.SessionId)
    state=$info.State;lock_flag=$info.Flags;locked=($info.Flags -eq 0);protocol=[LabSessionState]::Protocol($p.SessionId)
    text_utf16=$fixture.text_utf16;dpi=$fixture.dpi;client_size=$fixture.client_size
    remote_displays=@(Get-PnpDevice -PresentOnly | Where-Object InstanceId -like 'SWD\REMOTEDISPLAYENUM\ANYREMOTELAB*' | Select-Object Status,InstanceId)
} | ConvertTo-Json -Depth 5 -Compress
