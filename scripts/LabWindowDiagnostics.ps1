# Read-only window discovery for ordinary-user diagnostics inside ANYREMOTE-LAB.
if ($env:COMPUTERNAME -cne 'ANYREMOTE-LAB') { throw 'Dedicated VM only' }
if (-not ('LabWindows' -as [type])) {
Add-Type @'
using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.Runtime.InteropServices;
using System.Text;
public static class LabWindows {
 public delegate bool EnumProc(IntPtr h,IntPtr p);
 delegate void EventProc(IntPtr hook,uint ev,IntPtr h,int obj,int child,uint tid,uint time);
 [StructLayout(LayoutKind.Sequential)] public struct Rect { public int Left,Top,Right,Bottom; }
 [StructLayout(LayoutKind.Sequential)] struct Point { public int X,Y; }
 [StructLayout(LayoutKind.Sequential)] struct Placement { public int Length,Flags,Show; public Point Min,Max; public Rect Normal; }
 [StructLayout(LayoutKind.Sequential)] struct Msg {public IntPtr H;public uint Id;public UIntPtr W;public IntPtr L;public uint Time;public Point Pt;public uint Private;}
 public sealed class Window {
  public long Hwnd,Owner;public uint Pid,Dpi;public string Title,Class;public bool Visible,Enabled,Iconic;public Rect Bounds,Client;public int ClientX,ClientY;
 }
 [DllImport("user32.dll")] static extern bool EnumWindows(EnumProc p,IntPtr arg);
 [DllImport("user32.dll")] static extern bool EnumChildWindows(IntPtr h,EnumProc p,IntPtr arg);
 [DllImport("user32.dll")] static extern uint GetWindowThreadProcessId(IntPtr h,out uint pid);
 [DllImport("user32.dll",CharSet=CharSet.Unicode)] static extern int GetWindowTextW(IntPtr h,StringBuilder s,int n);
 [DllImport("user32.dll",CharSet=CharSet.Unicode)] static extern int GetClassNameW(IntPtr h,StringBuilder s,int n);
 [DllImport("user32.dll")] static extern bool GetWindowRect(IntPtr h,out Rect r);
 [DllImport("user32.dll")] static extern bool GetClientRect(IntPtr h,out Rect r);
 [DllImport("user32.dll")] static extern bool ClientToScreen(IntPtr h,ref Point p);
 [DllImport("user32.dll")] static extern bool IsWindowVisible(IntPtr h);
 [DllImport("user32.dll")] static extern bool IsWindowEnabled(IntPtr h);
 [DllImport("user32.dll")] static extern bool IsIconic(IntPtr h);
 [DllImport("user32.dll")] static extern bool GetWindowPlacement(IntPtr h,ref Placement p);
 [DllImport("user32.dll")] static extern bool SetWindowPlacement(IntPtr h,ref Placement p);
 [DllImport("user32.dll")] static extern IntPtr GetWindow(IntPtr h,uint what);
 [DllImport("user32.dll")] public static extern IntPtr GetForegroundWindow();
 [DllImport("user32.dll")] static extern uint GetDpiForWindow(IntPtr h);
 [DllImport("user32.dll")] public static extern bool PostMessageW(IntPtr h,uint m,IntPtr w,IntPtr l);
 [DllImport("user32.dll")] public static extern short GetAsyncKeyState(int key);
 [DllImport("user32.dll")] static extern IntPtr SetThreadDpiAwarenessContext(IntPtr c);
 [DllImport("user32.dll")] static extern IntPtr SetWinEventHook(uint min,uint max,IntPtr module,EventProc callback,uint pid,uint tid,uint flags);
 [DllImport("user32.dll")] static extern bool UnhookWinEvent(IntPtr h);
 [DllImport("user32.dll")] static extern uint MsgWaitForMultipleObjectsEx(uint n,IntPtr handles,uint timeout,uint mask,uint flags);
 [DllImport("user32.dll")] static extern bool PeekMessageW(out Msg m,IntPtr h,uint min,uint max,uint flags);
 [DllImport("user32.dll")] static extern bool TranslateMessage(ref Msg m);
 [DllImport("user32.dll")] static extern IntPtr DispatchMessageW(ref Msg m);
 public static Window Read(long value) {
  var previous=SetThreadDpiAwarenessContext(new IntPtr(-4));
  try {
   var h=new IntPtr(value);uint pid;GetWindowThreadProcessId(h,out pid);
   var title=new StringBuilder(1024);var cls=new StringBuilder(256);GetWindowTextW(h,title,1024);GetClassNameW(h,cls,256);
   Rect bounds,client;GetWindowRect(h,out bounds);GetClientRect(h,out client);var p=new Point();ClientToScreen(h,ref p);
   return new Window{Hwnd=value,Owner=GetWindow(h,4).ToInt64(),Pid=pid,Dpi=GetDpiForWindow(h),Title=title.ToString(),Class=cls.ToString(),Visible=IsWindowVisible(h),Enabled=IsWindowEnabled(h),Iconic=IsIconic(h),Bounds=bounds,Client=client,ClientX=p.X,ClientY=p.Y};
  }finally{SetThreadDpiAwarenessContext(previous);}
 }
 public static Window[] All(uint pid,bool visibleOnly) {
  var list=new List<Window>();EnumWindows((h,p)=>{var w=Read(h.ToInt64());if((pid==0||w.Pid==pid)&&(!visibleOnly||w.Visible))list.Add(w);return true;},IntPtr.Zero);return list.ToArray();
 }
 public static Window[] Children(long parent) {
  var list=new List<Window>();EnumChildWindows(new IntPtr(parent),(h,p)=>{list.Add(Read(h.ToInt64()));return true;},IntPtr.Zero);return list.ToArray();
 }
 public static string SavePlacement(long hwnd) {
  var p=new Placement{Length=Marshal.SizeOf(typeof(Placement))};
  if(!GetWindowPlacement(new IntPtr(hwnd),ref p))throw new Exception("Read window placement failed");
  var buffer=Marshal.AllocHGlobal(p.Length);
  try{Marshal.StructureToPtr(p,buffer,false);var bytes=new byte[p.Length];Marshal.Copy(buffer,bytes,0,bytes.Length);return Convert.ToBase64String(bytes);}finally{Marshal.FreeHGlobal(buffer);}
 }
 public static Window Restore(long hwnd,uint pid,string saved) {
  if(Read(hwnd).Pid!=pid)throw new Exception("APP identity changed before restoration");
  var bytes=Convert.FromBase64String(saved);if(bytes.Length!=Marshal.SizeOf(typeof(Placement)))throw new Exception("Invalid placement snapshot");
  var buffer=Marshal.AllocHGlobal(bytes.Length);var previous=SetThreadDpiAwarenessContext(new IntPtr(-4));
  try{Marshal.Copy(bytes,0,buffer,bytes.Length);var p=(Placement)Marshal.PtrToStructure(buffer,typeof(Placement));
   if(!SetWindowPlacement(new IntPtr(hwnd),ref p))throw new Exception("Restore placement failed");return Read(hwnd);
  }finally{SetThreadDpiAwarenessContext(previous);Marshal.FreeHGlobal(buffer);}
 }
 public static Window Wait(uint pid,string cls,string titlePart,int timeout) {
  EventProc callback=(h,e,w,o,c,t,ms)=>{};
  var hook=SetWinEventHook(0x8000,0x800c,IntPtr.Zero,callback,pid,0,0);
  if(hook==IntPtr.Zero)throw new Exception("WinEvent hook failed");
  var elapsed=Stopwatch.StartNew();
  try {
   while(true) {
    foreach(var w in All(pid,true))if((cls==null||w.Class==cls)&&(titlePart==null||w.Title.Contains(titlePart)))return w;
    int left=timeout-(int)elapsed.ElapsedMilliseconds;if(left<=0)throw new TimeoutException("Window readiness deadline");
    uint result=MsgWaitForMultipleObjectsEx(0,IntPtr.Zero,(uint)left,0x4ff,4);
    if(result==0xffffffff)throw new Exception("Native message wait failed");
    Msg m;while(PeekMessageW(out m,IntPtr.Zero,0,0,1)){TranslateMessage(ref m);DispatchMessageW(ref m);}
   }
  }finally{UnhookWinEvent(hook);GC.KeepAlive(callback);}
 }
}
'@
}
