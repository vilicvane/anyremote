# Runs only inside the dedicated VM, with native mouse input to the VM viewer.
param([int]$ClientPid,[long]$ClientWindow,[long]$SourceWindow,[string]$StatusPath,[switch]$AllowDpiScaling)
$ErrorActionPreference='Stop'
if($env:COMPUTERNAME -cne 'ANYREMOTE-LAB'){throw 'Dedicated VM only'}
. C:\AnyRemoteLab\scripts\thirdparty-window-diagnostics-v2.ps1
Add-Type @'
using System;using System.Diagnostics;using System.Runtime.InteropServices;using System.IO;using System.Threading;
public sealed class NativeDrag:IDisposable {
 [StructLayout(LayoutKind.Sequential)] public struct Point {public int X,Y;}
 [StructLayout(LayoutKind.Sequential)] struct Mouse {public int X,Y;public uint Data,Flags,Time;public UIntPtr Extra;}
 [StructLayout(LayoutKind.Sequential)] struct Input {public uint Type;public Mouse Mouse;}
 [StructLayout(LayoutKind.Sequential)] struct Msg {public IntPtr H;public uint Id;public UIntPtr W;public IntPtr L;public uint Time;public Point Pt;public uint Private;}
 delegate void EventProc(IntPtr hook,uint ev,IntPtr h,int obj,int child,uint tid,uint time);
 readonly EventProc callback;readonly IntPtr hook;readonly FileSystemWatcher files;readonly AutoResetEvent ready=new AutoResetEvent(false);
 public int Starts,Ends;
 public NativeDrag(long hwnd,uint pid,string path){callback=(h,e,w,o,c,t,ms)=>{if(w.ToInt64()==hwnd){if(e==10)Starts++;if(e==11)Ends++;}};hook=SetWinEventHook(10,11,IntPtr.Zero,callback,pid,0,0);if(hook==IntPtr.Zero)throw new Exception("Hook failed");files=new FileSystemWatcher(Path.GetDirectoryName(path),Path.GetFileName(path));files.Changed+=(_,e)=>ready.Set();files.Created+=(_,e)=>ready.Set();files.Renamed+=(_,e)=>ready.Set();files.EnableRaisingEvents=true;}
 public void Wait(int ms){var handles=new[]{ready.SafeWaitHandle.DangerousGetHandle()};var result=MsgWaitForMultipleObjectsEx(1,handles,(uint)ms,0x4ff,4);if(result==0xffffffff)throw new Exception("Wait failed");Msg m;while(PeekMessageW(out m,IntPtr.Zero,0,0,1)){TranslateMessage(ref m);DispatchMessageW(ref m);}}
 public void Dispose(){UnhookWinEvent(hook);files.Dispose();ready.Dispose();GC.KeepAlive(callback);}
 [DllImport("user32.dll")] static extern IntPtr SetWinEventHook(uint min,uint max,IntPtr module,EventProc callback,uint pid,uint tid,uint flags);
 [DllImport("user32.dll")] static extern bool UnhookWinEvent(IntPtr h);
 [DllImport("user32.dll")] static extern uint MsgWaitForMultipleObjectsEx(uint n,IntPtr[] handles,uint timeout,uint mask,uint flags);
 [DllImport("user32.dll")] static extern bool PeekMessageW(out Msg m,IntPtr h,uint min,uint max,uint flags);
 [DllImport("user32.dll")] static extern bool TranslateMessage(ref Msg m);
 [DllImport("user32.dll")] static extern IntPtr DispatchMessageW(ref Msg m);
 [DllImport("user32.dll")] public static extern IntPtr SetThreadDpiAwarenessContext(IntPtr c);
 [DllImport("user32.dll")] public static extern bool GetCursorPos(out Point p);
 [DllImport("user32.dll")] public static extern bool SetCursorPos(int x,int y);
 [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr w);
 [DllImport("user32.dll")] public static extern bool SetWindowPos(IntPtr h,IntPtr order,int x,int y,int w,int z,uint flags);
 [DllImport("user32.dll")] public static extern bool IsZoomed(IntPtr h);
 [DllImport("user32.dll")] public static extern IntPtr WindowFromPoint(Point p);
 [DllImport("user32.dll")] public static extern short GetAsyncKeyState(int key);
 [DllImport("user32.dll")] static extern uint SendInput(uint n,Input[] a,int size);
 [DllImport("user32.dll")] public static extern void keybd_event(byte key,byte scan,uint flags,UIntPtr extra);
 [DllImport("user32.dll")] static extern IntPtr SendMessageTimeoutW(IntPtr h,uint m,UIntPtr w,IntPtr l,uint flags,uint timeout,out UIntPtr r);
 public static void Command(long h,uint cmd){UIntPtr r;if(SendMessageTimeoutW(new IntPtr(h),0x112,new UIntPtr(cmd),IntPtr.Zero,3,2000,out r)==IntPtr.Zero)throw new Exception("Command deadline");}
 public static void Button(bool down){var a=new[]{new Input{Type=0,Mouse=new Mouse{Flags=down?2u:4u}}};if(SendInput(1,a,Marshal.SizeOf<Input>())!=1)throw new Exception("SendInput rejected");}
}
'@
$watch=[NativeDrag]::new($ClientWindow,$ClientPid,$StatusPath)
$oldDpi=[NativeDrag]::SetThreadDpiAwarenessContext([IntPtr](-4))
$cursor=[NativeDrag+Point]::new();$null=[NativeDrag]::GetCursorPos([ref]$cursor)
$held=$false;$steps=[Collections.Generic.List[object]]::new()
function Status {try{Get-Content $StatusPath -Raw|ConvertFrom-Json}catch{$null}}
function Wait-For([scriptblock]$Condition,[string]$Name){
 $clock=[Diagnostics.Stopwatch]::StartNew()
 while($true){if(&$Condition){return};$left=12000-[int]$clock.ElapsedMilliseconds;if($left -le 0){throw "Drag deadline: $Name"};$watch.Wait($left)}
}
function Ready([string]$Mode){
 $s=Status
 $ratio=if($AllowDpiScaling -and $s){$s.geometry.actual_dpi/$s.viewport.client_dpi}else{1}
 $s -and $s.viewport_ready -and $s.window.mode -eq $Mode -and $s.window.applied_layout_generation -eq $s.viewport.request_generation -and $s.width -eq [Math]::Round($s.viewport.physical_width*$ratio) -and $s.height -eq [Math]::Round($s.viewport.physical_height*$ratio)
}
try {
 if(([LabWindows]::Read($ClientWindow)).Pid -ne $ClientPid){throw 'Viewer identity changed'}
 if([NativeDrag]::GetAsyncKeyState(1) -lt 0){throw 'Mouse button already held'}
 $null=[NativeDrag]::SetWindowPos([IntPtr]$ClientWindow,[IntPtr](-1),0,0,0,0,0x43)
 $null=[NativeDrag]::SetForegroundWindow([IntPtr]$ClientWindow)
 Wait-For {Ready normal} 'initial frame'
 foreach($mode in @('normal','maximized')){
  if($mode -eq 'maximized'){[NativeDrag]::Command($ClientWindow,0xF030);Wait-For {Ready maximized} 'maximize'}
  $before=[LabWindows]::Read($ClientWindow)
  $p=[NativeDrag+Point]::new();$p.X=$before.ClientX+300;$p.Y=$before.ClientY-24
  if([NativeDrag]::WindowFromPoint($p).ToInt64() -ne $ClientWindow){throw 'Caption occluded'}
  $null=[NativeDrag]::SetCursorPos($p.X,$p.Y)
  $starts=$watch.Starts;$ends=$watch.Ends
  [NativeDrag]::Button($true);$held=$true
  $null=[NativeDrag]::SetCursorPos(($p.X+120),($p.Y+180))
  Wait-For {$watch.Starts -gt $starts} 'native move entry'
  # The next move is sent only once Windows has entered its native drag loop.
  $null=[NativeDrag]::SetCursorPos(($p.X+180),($p.Y+220))
  Wait-For {-not [NativeDrag]::IsZoomed([IntPtr]$ClientWindow)} 'drag restores normal mode'
  [NativeDrag]::Button($false);$held=$false
  Wait-For {$watch.Ends -gt $ends} 'native move exit'
  Wait-For {Ready normal} 'remote layout after drag'
  $after=[LabWindows]::Read($ClientWindow)
  if([NativeDrag]::IsZoomed([IntPtr]$SourceWindow)){throw 'Source stayed maximized after drag'}
  if($mode -eq 'normal' -and $after.Bounds.Left -eq $before.Bounds.Left -and $after.Bounds.Top -eq $before.Bounds.Top){throw 'Normal drag did not move'}
  $steps.Add(@{mode=$mode;before=$before;after=$after;status=(Status)})
 }
 @{success=$true;steps=$steps.ToArray()}
}catch{@{success=$false;error=$_.Exception.Message;steps=$steps.ToArray();status=(Status)}}
finally {
 if($held){[NativeDrag]::Button($false)}
 $null=[NativeDrag]::SetWindowPos([IntPtr]$ClientWindow,[IntPtr](-2),0,0,0,0,0x13)
 $null=[NativeDrag]::SetCursorPos($cursor.X,$cursor.Y)
 $watch.Dispose();$null=[NativeDrag]::SetThreadDpiAwarenessContext($oldDpi)
}
