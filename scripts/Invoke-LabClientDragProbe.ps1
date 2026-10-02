#Requires -Version 7.0
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$LaunchFile,
    [ValidateSet(0,1,2)][int]$Mode=0,
    [switch]$Cancel
)
$ErrorActionPreference='Stop'
$launch=Get-Content -LiteralPath $LaunchFile -Raw|ConvertFrom-Json
$process=Get-Process -Id $launch.client_pid
if($process.ProcessName -ne 'anyremote-app-client' -or $process.StartTime.ToUniversalTime().Ticks -ne $launch.client_start_ticks){throw 'Client identity changed'}
Add-Type @'
using System;using System.Runtime.InteropServices;using System.IO;using System.Threading;
public static class DragProbe {
 [StructLayout(LayoutKind.Sequential)] public struct Point {public int X,Y;}
 [StructLayout(LayoutKind.Sequential)] public struct Rect {public int Left,Top,Right,Bottom;}
 [StructLayout(LayoutKind.Sequential)] struct Mouse {public int X,Y;public uint Data,Flags,Time;public UIntPtr Extra;}
 [StructLayout(LayoutKind.Sequential)] struct Input {public uint Type;public Mouse Mouse;}
 [DllImport("user32.dll")] public static extern IntPtr SetThreadDpiAwarenessContext(IntPtr c);
 [DllImport("user32.dll")] public static extern uint GetDpiForWindow(IntPtr w);
 [DllImport("user32.dll")] public static extern bool GetClientRect(IntPtr w,out Rect r);
 [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr w,out Rect r);
 [DllImport("user32.dll")] public static extern bool ClientToScreen(IntPtr w,ref Point p);
 [DllImport("user32.dll")] public static extern bool GetCursorPos(out Point p);
 [DllImport("user32.dll")] public static extern bool SetCursorPos(int x,int y);
 [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr w);
 [DllImport("user32.dll")] public static extern IntPtr GetForegroundWindow();
 [DllImport("user32.dll")] public static extern bool SetWindowPos(IntPtr w,IntPtr order,int x,int y,int width,int height,uint flags);
 [DllImport("user32.dll")] public static extern bool ShowWindow(IntPtr w,int command);
 [DllImport("user32.dll")] static extern uint GetWindowThreadProcessId(IntPtr w,IntPtr p);
 [DllImport("kernel32.dll")] static extern uint GetCurrentThreadId();
 [DllImport("user32.dll")] static extern bool AttachThreadInput(uint a,uint b,bool attach);
 public static void Focus(IntPtr w){uint a=GetCurrentThreadId(),b=GetWindowThreadProcessId(GetForegroundWindow(),IntPtr.Zero);bool attached=a!=b&&AttachThreadInput(a,b,true);try{SetForegroundWindow(w);}finally{if(attached)AttachThreadInput(a,b,false);}}
 [DllImport("user32.dll")] public static extern IntPtr WindowFromPoint(Point p);
 [DllImport("user32.dll")] public static extern short GetAsyncKeyState(int k);
 [DllImport("user32.dll")] static extern uint SendInput(uint n,Input[] i,int s);
 [DllImport("user32.dll")] public static extern void keybd_event(byte key,byte scan,uint flags,UIntPtr extra);
 public static void MouseButton(bool down){var a=new[]{new Input{Type=0,Mouse=new Mouse{Flags=down?2u:4u}}};if(SendInput(1,a,Marshal.SizeOf<Input>())!=1)throw new Exception("SendInput rejected");}
 public static Rect Window(IntPtr w){Rect r;if(!GetWindowRect(w,out r))throw new Exception("Missing window");return r;}
 public static Point Cursor(){Point p;GetCursorPos(out p);return p;}
}
public sealed class DragEvidence:IDisposable {
 readonly FileSystemWatcher watcher;readonly AutoResetEvent changed=new AutoResetEvent(false);
 public DragEvidence(string path){watcher=new FileSystemWatcher(path,"*");watcher.Changed+=(s,e)=>changed.Set();watcher.Created+=(s,e)=>changed.Set();watcher.Renamed+=(s,e)=>changed.Set();watcher.EnableRaisingEvents=true;}
 public bool Wait(int ms){return changed.WaitOne(ms);}
 public void Dispose(){watcher.Dispose();changed.Dispose();}
}
'@
$hwnd=[IntPtr]$process.MainWindowHandle
$oldDpi=[DragProbe]::SetThreadDpiAwarenessContext([IntPtr](-4))
$oldCursor=[DragProbe]::Cursor()
$client=Join-Path $launch.out 'client'
$statusFile=Join-Path $client 'client-status.json'
$traceFile=Join-Path $client 'client-trace.jsonl'
$evidence=[DragEvidence]::new($client)
function Status {try{Get-Content -LiteralPath $statusFile -Raw|ConvertFrom-Json}catch{$null}}
function Trace {Get-Content -LiteralPath $traceFile|ForEach-Object {try{$_|ConvertFrom-Json}catch{}}}
function Wait-Evidence([scriptblock]$condition,[string]$label){
 $deadline=[DateTime]::UtcNow.AddSeconds(8)
 do {if(&$condition){return};$left=[int]($deadline-[DateTime]::UtcNow).TotalMilliseconds;if($left -le 0){throw "Evidence deadline: $label"};$null=$evidence.Wait($left)}while($true)
}
function Move-To([double]$xDip,[double]$yDip){
 $s=Status
 $r=[DragProbe+Rect]::new();$null=[DragProbe]::GetClientRect($hwnd,[ref]$r)
 $dpi=[DragProbe]::GetDpiForWindow($hwnd)
 $height=$r.Bottom-[Math]::Round(54*$dpi/96)
 $scale=[Math]::Min($r.Right/$s.width,$height/$s.height)
 $w=[Math]::Floor($s.width*$scale);$h=[Math]::Floor($s.height*$scale)
 $p=[DragProbe+Point]::new();$p.X=[int](($r.Right-$w)/2+$xDip*$s.geometry.actual_dpi/96*$scale);$p.Y=[int](($height-$h)/2+$yDip*$s.geometry.actual_dpi/96*$scale)
 $null=[DragProbe]::ClientToScreen($hwnd,[ref]$p)
 if([DragProbe]::WindowFromPoint($p) -ne $hwnd){throw 'Target point is occluded'}
 $null=[DragProbe]::SetCursorPos($p.X,$p.Y)
 return $p
}
$held=$false
try{
 if([DragProbe]::GetAsyncKeyState(1) -lt 0){throw 'Physical button is already held'}
 $null=[DragProbe]::ShowWindow($hwnd,9)
 $null=[DragProbe]::SetWindowPos($hwnd,[IntPtr](-1),0,0,0,0,0x43)
 [DragProbe]::Focus($hwnd)
 if([DragProbe]::GetForegroundWindow() -ne $hwnd){
    $r=[DragProbe]::Window($hwnd);$p=[DragProbe+Point]::new();$p.X=$r.Left+120;$p.Y=$r.Top+30
    if([DragProbe]::WindowFromPoint($p) -ne $hwnd){throw 'Client title bar is occluded'}
    $null=[DragProbe]::SetCursorPos($p.X,$p.Y)
    [DragProbe]::MouseButton($true);[DragProbe]::MouseButton($false)
    Wait-Evidence { [DragProbe]::GetForegroundWindow() -eq $hwnd } 'client activation'
 }
 Wait-Evidence { $s=Status; $s -and $s.viewport_ready } 'initial frame'
 # The three selectors share the current APP width.
 $s=Status;$modeX=16+($Mode+0.5)*($s.width*96/$s.geometry.actual_dpi-32)/3
 $null=Move-To $modeX 80
 $beforeId=(Status).pointer_state.gesture_id
 [DragProbe]::MouseButton($true);$held=$true
 Wait-Evidence { $s=Status; $s.pointer_state.gesture_id -gt $beforeId -and $s.pointer_state.held } 'mode selector DOWN'
 [DragProbe]::MouseButton($false);$held=$false
 Wait-Evidence { $s=Status; $s -and -not $s.pointer_state.held } 'mode selector UP'
 $origin=[DragProbe]::Window($hwnd)
 $start=Move-To 110 27
 $beforeId=(Status).pointer_state.gesture_id
 $traceStart=@(Trace).Count
 [DragProbe]::MouseButton($true);$held=$true
 Wait-Evidence { $s=Status; $s.pointer_state.gesture_id -gt $beforeId } 'drag DOWN'
 $gesture=(Status).pointer_state.gesture_id
 if($Mode -ne 0){$null=[DragProbe]::SetCursorPos(($start.X+24),($start.Y+16))}
 if($Mode -lt 2){Wait-Evidence { @(Trace|Where-Object {$_.event -eq 'local_native_move_event' -and $_.message -eq 561 -and $_.gesture_id -eq $gesture}).Count -gt 0 } 'native move entered'}
 $null=[DragProbe]::SetCursorPos(($start.X+96),($start.Y+64))
 Wait-Evidence { $r=[DragProbe]::Window($hwnd);[Math]::Abs($r.Left-$origin.Left-96) -le 2 -and [Math]::Abs($r.Top-$origin.Top-64) -le 2 } 'window position updated'
 if($Cancel){[DragProbe]::keybd_event(27,1,0,[UIntPtr]::Zero);[DragProbe]::keybd_event(27,1,2,[UIntPtr]::Zero)}
 [DragProbe]::MouseButton($false);$held=$false
 Wait-Evidence { $s=Status; $s -and -not $s.pointer_state.held } 'drag released'
 if($Mode -lt 2){Wait-Evidence { @(Trace|Where-Object {$_.event -eq 'local_window_drag_ended' -and $_.gesture_id -eq $gesture}).Count -gt 0 } 'native move ended'}
 $after=[DragProbe]::Window($hwnd)
 $dx=$after.Left-$origin.Left;$dy=$after.Top-$origin.Top
 $expected=if($Cancel){@(0,0)}else{@(96,64)}
 if($Mode -eq 2 -and @(Trace|Where-Object {$_.event -eq 'local_window_drag_started' -and $_.gesture_id -eq $gesture}).Count){throw 'APP-managed example unexpectedly entered native move'}
 if($Cancel -and $Mode -lt 2 -and -not @(Trace|Where-Object {$_.event -eq 'local_window_drag_ended' -and $_.gesture_id -eq $gesture -and $_.cancelled}).Count){throw 'Native Escape was not recorded as cancellation'}
 if([Math]::Abs($dx-$expected[0]) -gt 2 -or [Math]::Abs($dy-$expected[1]) -gt 2){throw "Unexpected translation $dx,$dy"}
 @{mode=$Mode;cancel=[bool]$Cancel;gesture=$gesture;translation=@($dx,$dy);pointer=(Status).pointer_state;events=@(Trace|Select-Object -Skip $traceStart|Where-Object {$_.event -match 'drag|translation'});passed=$true}|ConvertTo-Json -Depth 15
}finally{
 if($held){[DragProbe]::MouseButton($false)}
 $null=[DragProbe]::SetWindowPos($hwnd,[IntPtr](-2),0,0,0,0,0x13)
 $null=[DragProbe]::SetCursorPos($oldCursor.X,$oldCursor.Y)
 $evidence.Dispose()
 $null=[DragProbe]::SetThreadDpiAwarenessContext($oldDpi)
}
