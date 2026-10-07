# Let the user focus the new window. Do not activate or inject host input.
if(-not ('LabClientLauncher' -as [type])){
 Add-Type @'
using System;using System.Text;using System.ComponentModel;using System.Runtime.InteropServices;
public static class LabClientLauncher {
 [StructLayout(LayoutKind.Sequential,CharSet=CharSet.Unicode)]struct Startup{public int size;public string reserved,desktop,title;public uint x,y,w,h,cx,cy,fill,flags;public ushort show,reserved2;public IntPtr reservedPtr,input,output,error;}
 [StructLayout(LayoutKind.Sequential)]struct Info{public IntPtr process,thread;public uint pid,tid;}
 [DllImport("kernel32.dll",CharSet=CharSet.Unicode,SetLastError=true)]static extern bool CreateProcessW(string app,StringBuilder cmd,IntPtr pa,IntPtr ta,bool inherit,uint flags,IntPtr env,string dir,ref Startup s,out Info p);
 [DllImport("kernel32.dll")]static extern bool CloseHandle(IntPtr h);
 delegate bool EnumProc(IntPtr h,IntPtr p);
 [DllImport("user32.dll")]static extern bool EnumWindows(EnumProc f,IntPtr p);
 [DllImport("user32.dll")]static extern uint GetWindowThreadProcessId(IntPtr h,out uint p);
 [DllImport("user32.dll")]static extern IntPtr GetWindow(IntPtr h,uint relation);
 [DllImport("user32.dll",CharSet=CharSet.Unicode)]static extern int GetClassNameW(IntPtr h,StringBuilder s,int n);
 [StructLayout(LayoutKind.Sequential)]struct Rect{public int Left,Top,Right,Bottom;}
 [StructLayout(LayoutKind.Sequential)]struct Monitor{public int Size;public Rect Bounds,Work;public uint Flags;}
 [DllImport("user32.dll")]static extern IntPtr MonitorFromWindow(IntPtr h,uint flags);
 [DllImport("user32.dll",CharSet=CharSet.Unicode)]static extern bool GetMonitorInfoW(IntPtr h,ref Monitor m);
 [DllImport("user32.dll")]static extern bool GetWindowRect(IntPtr h,out Rect r);
 [DllImport("user32.dll",SetLastError=true)]static extern bool SetWindowPos(IntPtr h,IntPtr after,int x,int y,int w,int height,uint flags);
 [DllImport("user32.dll")]static extern IntPtr SetThreadDpiAwarenessContext(IntPtr c);
 public static void Tile(uint[] pids){
  var windows=new IntPtr[pids.Length];
  EnumWindows((h,p)=>{uint pid;GetWindowThreadProcessId(h,out pid);int i=Array.IndexOf(pids,pid);if(i>=0&&GetWindow(h,4)==IntPtr.Zero){var cls=new StringBuilder(128);GetClassNameW(h,cls,128);if(cls.ToString()=="AnyRemoteAppClient")windows[i]=h;}return true;},IntPtr.Zero);
  foreach(var h in windows)if(h==IntPtr.Zero)throw new Exception("Group client window is missing");
  var old=SetThreadDpiAwarenessContext(new IntPtr(-4));
  try{
   var m=new Monitor{Size=Marshal.SizeOf<Monitor>()};if(!GetMonitorInfoW(MonitorFromWindow(windows[0],2),ref m))throw new Win32Exception();
   int cols=(int)Math.Ceiling(Math.Sqrt(pids.Length)),rows=(pids.Length+cols-1)/cols,cellW=(m.Work.Right-m.Work.Left)/cols,cellH=(m.Work.Bottom-m.Work.Top)/rows;
   for(int i=0;i<windows.Length;i++){Rect r;if(!GetWindowRect(windows[i],out r))throw new Win32Exception();int w=Math.Min(r.Right-r.Left,cellW-24),h=Math.Min(r.Bottom-r.Top,cellH-24);if(w<200||h<200)throw new Exception("Work area too small for group");if(!SetWindowPos(windows[i],IntPtr.Zero,m.Work.Left+(i%cols)*cellW+12,m.Work.Top+(i/cols)*cellH+12,w,h,0x14))throw new Win32Exception();}
  }finally{SetThreadDpiAwarenessContext(old);}
 }
 static string Quote(string s){var b=new StringBuilder("\"");int slashes=0;foreach(char c in s){if(c=='\\'){slashes++;continue;}if(c=='"')b.Append('\\',slashes*2+1).Append('"');else b.Append('\\',slashes).Append(c);slashes=0;}return b.Append('\\',slashes*2).Append('"').ToString();}
 public static uint Start(string exe,string[] args,string dir){
  var cmd=new StringBuilder("\""+exe+"\"");foreach(var arg in args){cmd.Append(' ').Append(Quote(arg));}
  var startup=new Startup{size=Marshal.SizeOf<Startup>(),flags=1,show=4};Info info;
  if(!CreateProcessW(exe,cmd,IntPtr.Zero,IntPtr.Zero,false,0x08000000,IntPtr.Zero,dir,ref startup,out info))throw new Win32Exception();
  CloseHandle(info.thread);CloseHandle(info.process);return info.pid;
 }
}
'@
}
