# Native automation restricted to a never-activated test desktop. No SwitchDesktop or SendInput.
if(-not ('IsolatedViewer' -as [type])){
Add-Type @'
using System;using System.ComponentModel;using System.Text;using System.Runtime.InteropServices;
public sealed class IsolatedViewer:IDisposable {
 [StructLayout(LayoutKind.Sequential,CharSet=CharSet.Unicode)] struct Startup {public int size; public string reserved,desktop,title;public uint x,y,w,h,cx,cy,fill,flags;public ushort show,reserved2;public IntPtr reservedPtr,input,output,error;}
 [StructLayout(LayoutKind.Sequential)] struct Info {public IntPtr process,thread;public uint pid,tid;}
 [StructLayout(LayoutKind.Sequential)] public struct Rect {public int Left,Top,Right,Bottom;}
 delegate bool EnumProc(IntPtr h,IntPtr p);
 [DllImport("user32.dll",CharSet=CharSet.Unicode,SetLastError=true)] static extern IntPtr CreateDesktopW(string n,IntPtr d,IntPtr m,uint f,uint access,IntPtr sa);
 [DllImport("user32.dll")] static extern bool CloseDesktop(IntPtr d);
 [DllImport("user32.dll",SetLastError=true)] static extern bool SetThreadDesktop(IntPtr d);
 [DllImport("user32.dll",CharSet=CharSet.Unicode,SetLastError=true)] static extern IntPtr OpenDesktopW(string n,uint f,bool inherit,uint access);
 [DllImport("user32.dll")] static extern bool EnumDesktopWindows(IntPtr d,EnumProc p,IntPtr arg);
 [DllImport("user32.dll")] static extern uint GetWindowThreadProcessId(IntPtr h,out uint p);
 [DllImport("user32.dll")] static extern IntPtr GetWindow(IntPtr h,uint command);
 [DllImport("user32.dll",CharSet=CharSet.Unicode)] static extern int GetClassNameW(IntPtr h,StringBuilder s,int n);
 [DllImport("user32.dll",CharSet=CharSet.Unicode)] static extern int GetWindowTextW(IntPtr h,StringBuilder s,int n);
 [DllImport("user32.dll")] static extern bool IsWindowVisible(IntPtr h);
 [DllImport("kernel32.dll",CharSet=CharSet.Unicode,SetLastError=true)] static extern bool CreateProcessW(string app,StringBuilder cmd,IntPtr pa,IntPtr ta,bool inherit,uint flags,IntPtr env,string dir,ref Startup s,out Info p);
 [DllImport("kernel32.dll")] static extern bool CloseHandle(IntPtr h);
 [DllImport("user32.dll",SetLastError=true)] static extern IntPtr SendMessageTimeoutW(IntPtr h,uint m,UIntPtr w,IntPtr l,uint flags,uint timeout,out UIntPtr result);
 [DllImport("user32.dll")] public static extern bool IsZoomed(IntPtr h);
 [DllImport("user32.dll")] public static extern bool IsIconic(IntPtr h);
 [DllImport("user32.dll")] public static extern uint GetDpiForWindow(IntPtr h);
 [DllImport("user32.dll")] static extern bool GetClientRect(IntPtr h,out Rect r);
 [DllImport("user32.dll",SetLastError=true)] static extern bool GetWindowRect(IntPtr h,out Rect r);
 [DllImport("user32.dll",SetLastError=true)] static extern bool SetWindowPos(IntPtr h,IntPtr after,int x,int y,int w,int height,uint flags);
 [DllImport("user32.dll")] static extern IntPtr SetThreadDpiAwarenessContext(IntPtr c);
 [DllImport("kernel32.dll")] static extern uint GetCurrentThreadId();
 [DllImport("user32.dll")] static extern bool AttachThreadInput(uint from,uint to,bool attach);
 [DllImport("user32.dll")] static extern IntPtr SetFocus(IntPtr h);
 [DllImport("user32.dll")] static extern IntPtr GetFocus();
 [DllImport("user32.dll")] static extern int GetWindowLongW(IntPtr h,int index);
 public sealed class Frame {public Rect Window,Client;public int ClientX,ClientY;public uint Style,Dpi;}
 IntPtr desktop;public uint Pid;public string Name;
 public IsolatedViewer(string exe,string args,string dir):this(exe,args,dir,null){} public IsolatedViewer(string exe,string args,string dir,string existingDesktop){if(existingDesktop!=null&&!existingDesktop.StartsWith("AnyRemoteValidation-"))throw new ArgumentException("Isolated test desktop required");Name=existingDesktop??("AnyRemoteValidation-"+Guid.NewGuid().ToString("N"));desktop=existingDesktop==null?CreateDesktopW(Name,IntPtr.Zero,IntPtr.Zero,0,0x10000000,IntPtr.Zero):OpenDesktopW(Name,0,false,0x10000000);if(desktop==IntPtr.Zero)throw new Win32Exception();var s=new Startup{size=Marshal.SizeOf<Startup>(),desktop="winsta0\\"+Name};Info p;if(!CreateProcessW(exe,new StringBuilder("\""+exe+"\" "+args),IntPtr.Zero,IntPtr.Zero,false,0x08000000,IntPtr.Zero,dir,ref s,out p)){Dispose();throw new Win32Exception();}Pid=p.pid;CloseHandle(p.thread);CloseHandle(p.process);}
 public static long Find(string name,uint pid){var d=OpenDesktopW(name,0,false,0x0041);if(d==IntPtr.Zero)throw new Win32Exception();long result=0;try{EnumDesktopWindows(d,(h,p)=>{uint actual;GetWindowThreadProcessId(h,out actual);var c=new StringBuilder(128);GetClassNameW(h,c,128);if(actual==pid&&c.ToString()=="AnyRemoteAppClient"&&GetWindow(h,4)==IntPtr.Zero){result=h.ToInt64();return false;}return true;},IntPtr.Zero);}finally{CloseDesktop(d);}return result;}
 static Rect Client(long hwnd){var old=SetThreadDpiAwarenessContext(new IntPtr(-4));try{Rect r;if(!GetClientRect(new IntPtr(hwnd),out r))throw new Win32Exception();return r;}finally{SetThreadDpiAwarenessContext(old);}}
 static long Send(long hwnd,uint message,ulong wp,long lp){UIntPtr r;if(SendMessageTimeoutW(new IntPtr(hwnd),message,new UIntPtr(wp),new IntPtr(lp),3,3000,out r)==IntPtr.Zero)throw new Win32Exception();return (long)r.ToUInt64();}
 static void Click(long hwnd,int x,int y){long pt=(long)((uint)(ushort)x|((uint)(ushort)y<<16));Send(hwnd,0x200,0,pt);Send(hwnd,0x201,1,pt);Send(hwnd,0x202,0,pt);}
 static T On<T>(string name,Func<T> action){if(!name.StartsWith("AnyRemoteValidation-"))throw new ArgumentException("Isolated test desktop required");T result=default(T);Exception error=null;var thread=new System.Threading.Thread(()=>{var d=OpenDesktopW(name,0,false,0x10000000);try{if(d==IntPtr.Zero||!SetThreadDesktop(d))throw new Win32Exception();SetThreadDpiAwarenessContext(new IntPtr(-4));result=action();}catch(Exception e){error=e;}finally{if(d!=IntPtr.Zero)CloseDesktop(d);}});thread.Start();thread.Join();if(error!=null)throw error;return result;}
 public static long SendOn(string name,long h,uint m,ulong w,long l)=>On(name,()=>Send(h,m,w,l));
 [DllImport("dwmapi.dll")] static extern int DwmFlush();
 [StructLayout(LayoutKind.Sequential)] struct Monitor {public int Size;public Rect Bounds,Work;public uint Flags;}
 [DllImport("user32.dll")] static extern IntPtr MonitorFromWindow(IntPtr h,uint flags);
 [DllImport("user32.dll",CharSet=CharSet.Unicode)] static extern bool GetMonitorInfoW(IntPtr m,ref Monitor info);
 public static Rect WorkOn(string name,long h)=>On(name,()=>{var m=new Monitor{Size=Marshal.SizeOf<Monitor>()};if(!GetMonitorInfoW(MonitorFromWindow((IntPtr)h,2),ref m))throw new Win32Exception();return m.Work;});
 public sealed class MotionSample {public double Milliseconds;public Rect Bounds;}
 public static MotionSample[] MotionOn(string name,uint pid,long h,int x,int y,int frames)=>On(name,()=>{
  uint actual;GetWindowThreadProcessId((IntPtr)h,out actual);if(actual!=pid||frames<1||frames>600)throw new ArgumentException("Invalid isolated motion target");
  Rect first;if(!GetWindowRect((IntPtr)h,out first))throw new Win32Exception();
  var samples=new System.Collections.Generic.List<MotionSample>();var time=System.Diagnostics.Stopwatch.StartNew();
  for(int i=1;i<=frames;i++){
   Rect current;GetWindowRect((IntPtr)h,out current);
   int px=first.Left+x+i*2-current.Left,py=first.Top+y+i/2-current.Top;
   Send(h,0x200,1,(long)((uint)(ushort)px|((uint)(ushort)py<<16)));
   if(DwmFlush()<0)throw new Exception("DWM refresh wait failed");
   GetWindowRect((IntPtr)h,out current);samples.Add(new MotionSample{Milliseconds=time.Elapsed.TotalMilliseconds,Bounds=current});
  }
  return samples.ToArray();
 });
 public sealed class VisibleWindow {public long Hwnd,Owner;public string Title;public Rect Bounds,Client;}
 public static VisibleWindow[] WindowsOn(string name,uint pid)=>On(name,()=>{
  var d=OpenDesktopW(name,0,false,0x0041);if(d==IntPtr.Zero)throw new Win32Exception();
  var found=new System.Collections.Generic.List<VisibleWindow>();
  try{EnumDesktopWindows(d,(h,p)=>{uint actual;GetWindowThreadProcessId(h,out actual);
   var cls=new StringBuilder(128);GetClassNameW(h,cls,128);
   if(actual==pid&&IsWindowVisible(h)&&cls.ToString()=="AnyRemoteAppClient"){
    var title=new StringBuilder(1024);GetWindowTextW(h,title,1024);Rect b,c;GetWindowRect(h,out b);GetClientRect(h,out c);
    found.Add(new VisibleWindow{Hwnd=h.ToInt64(),Owner=GetWindow(h,4).ToInt64(),Title=title.ToString(),Bounds=b,Client=c});}
   return true;},IntPtr.Zero);return found.ToArray();}finally{CloseDesktop(d);}
 });
 [StructLayout(LayoutKind.Sequential)] struct CopyData {public UIntPtr Kind;public uint Size;public IntPtr Bytes;}
 public static long ImeOn(string name,uint pid,long hwnd,string json)=>On(name,()=>{
  if(Find(name,pid)!=hwnd)throw new ArgumentException("Isolated client identity changed");
  var bytes=Encoding.UTF8.GetBytes(json);if(bytes.Length>16384)throw new ArgumentException("Diagnostic too large");
  var data=Marshal.AllocHGlobal(bytes.Length);var packet=Marshal.AllocHGlobal(Marshal.SizeOf<CopyData>());
  try{Marshal.Copy(bytes,0,data,bytes.Length);Marshal.StructureToPtr(new CopyData{Kind=new UIntPtr(0x41524337),Size=(uint)bytes.Length,Bytes=data},packet,false);return Send(hwnd,0x4a,0,packet.ToInt64());}
  finally{Marshal.FreeHGlobal(packet);Marshal.FreeHGlobal(data);}
 });
 [DllImport("user32.dll")] static extern bool ClientToScreen(IntPtr h,ref Point p);
 [StructLayout(LayoutKind.Sequential)] struct Point {public int X,Y;}
 public static long PointOn(string name,long h,int x,int y)=>On(name,()=>{var p=new Point{X=x,Y=y};if(!ClientToScreen(new IntPtr(h),ref p))throw new Win32Exception();return (long)((uint)(ushort)p.X|((uint)(ushort)p.Y<<16));});
 public static Rect ClientOn(string name,long h)=>On(name,()=>Client(h));
 public static Frame FrameOn(string name,uint pid,long h)=>On(name,()=>{if(Find(name,pid)!=h)throw new ArgumentException("Isolated client identity changed");Rect r;if(!GetWindowRect(new IntPtr(h),out r))throw new Win32Exception();var p=new Point();if(!ClientToScreen(new IntPtr(h),ref p))throw new Win32Exception();return new Frame{Window=r,Client=Client(h),ClientX=p.X,ClientY=p.Y,Style=(uint)GetWindowLongW(new IntPtr(h),-16),Dpi=GetDpiForWindow(new IntPtr(h))};});
 public static bool ResizeOn(string name,uint pid,long h,int width,int height)=>On(name,()=>{if(Find(name,pid)!=h)throw new ArgumentException("Isolated client identity changed");if(!SetWindowPos(new IntPtr(h),IntPtr.Zero,0,0,width,height,0x16))throw new Win32Exception();return true;});
 public static bool MoveOn(string name,uint pid,long h,int x,int y)=>On(name,()=>{if(Find(name,pid)!=h)throw new ArgumentException("Isolated client identity changed");if(!SetWindowPos(new IntPtr(h),IntPtr.Zero,x,y,0,0,0x15))throw new Win32Exception();return true;});
 public static long DpiOn(string name,uint pid,long h,uint dpi)=>On(name,()=>{if(Find(name,pid)!=h||dpi<96||dpi>480)throw new ArgumentException("Invalid isolated DPI test");Rect r;if(!GetWindowRect(new IntPtr(h),out r))throw new Win32Exception();var p=Marshal.AllocHGlobal(Marshal.SizeOf<Rect>());try{Marshal.StructureToPtr(r,p,false);return Send(h,0x2E0,dpi|((ulong)dpi<<16),p.ToInt64());}finally{Marshal.FreeHGlobal(p);}});
 public static string ModeOn(string name,long h)=>On(name,()=>IsIconic(new IntPtr(h))?"minimized":IsZoomed(new IntPtr(h))?"maximized":"normal");
 public static bool ClickOn(string name,long h,int x,int y)=>On(name,()=>{Click(h,x,y);return true;});
 public static bool FocusOn(string name,uint pid,long h,bool focus=true)=>On(name,()=>{uint actual;uint target=GetWindowThreadProcessId(new IntPtr(h),out actual),current=GetCurrentThreadId();var cls=new StringBuilder(128);GetClassNameW((IntPtr)h,cls,128);if(actual!=pid||cls.ToString()!="AnyRemoteAppClient")throw new ArgumentException("Isolated client identity changed");if(!AttachThreadInput(current,target,true))throw new Win32Exception();try{var desired=focus?new IntPtr(h):IntPtr.Zero;SetFocus(desired);if(GetFocus()!=desired)throw new Exception("Hidden focus failed");return true;}finally{AttachThreadInput(current,target,false);}});
 public void Dispose(){if(desktop!=IntPtr.Zero){CloseDesktop(desktop);desktop=IntPtr.Zero;}}
}
'@
}
