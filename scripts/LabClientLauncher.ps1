# Let the user focus the new window. Do not activate or inject host input.
if(-not ('LabClientLauncher' -as [type])){
 Add-Type @'
using System;using System.Text;using System.ComponentModel;using System.Runtime.InteropServices;
public static class LabClientLauncher {
 [StructLayout(LayoutKind.Sequential,CharSet=CharSet.Unicode)]struct Startup{public int size;public string reserved,desktop,title;public uint x,y,w,h,cx,cy,fill,flags;public ushort show,reserved2;public IntPtr reservedPtr,input,output,error;}
 [StructLayout(LayoutKind.Sequential)]struct Info{public IntPtr process,thread;public uint pid,tid;}
 [DllImport("kernel32.dll",CharSet=CharSet.Unicode,SetLastError=true)]static extern bool CreateProcessW(string app,StringBuilder cmd,IntPtr pa,IntPtr ta,bool inherit,uint flags,IntPtr env,string dir,ref Startup s,out Info p);
 [DllImport("kernel32.dll")]static extern bool CloseHandle(IntPtr h);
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
